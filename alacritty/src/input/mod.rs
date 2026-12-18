//! Handle input from winit.
//!
//! Certain key combinations should send some escape sequence back to the PTY.
//! In order to figure that out, state about which modifier keys are pressed
//! needs to be tracked. Additionally, we need a bit of a state machine to
//! determine what to do when a non-modifier key is pressed.

use std::borrow::Cow;
use std::cmp::{Ordering, max, min};
use std::collections::HashSet;
use std::ffi::OsStr;
use std::fmt::Debug;
use std::marker::PhantomData;
use std::mem;
use std::time::{Duration, Instant};

use log::debug;
use winit::dpi::PhysicalPosition;
use winit::event::{
    ElementState, Modifiers, MouseButton, MouseScrollDelta, Touch as TouchEvent, TouchPhase,
};
#[cfg(target_os = "macos")]
use winit::event_loop::ActiveEventLoop;
use winit::keyboard::ModifiersState;
#[cfg(target_os = "macos")]
use winit::platform::macos::ActiveEventLoopExtMacOS;
use winit::window::CursorIcon;

use alacritty_terminal::event::EventListener;
use alacritty_terminal::grid::{Dimensions, Scroll};
use alacritty_terminal::index::{Boundary, Column, Direction, Point, Side};
use alacritty_terminal::selection::SelectionType;
use alacritty_terminal::term::search::Match;
use alacritty_terminal::term::{ClipboardType, Term, TermMode};
use alacritty_terminal::vi_mode::ViMotion;
use alacritty_terminal::vte::ansi::{ClearMode, Handler};

use crate::clipboard::Clipboard;
#[cfg(target_os = "macos")]
use crate::config::window::Decorations;
use crate::config::{
    Action, BindingMode, MouseAction, MouseEvent, SearchAction, UiConfig, ViAction,
};
use crate::display::hint::HintMatch;
use crate::display::window::{ImeInhibitor, Window};
use crate::display::{Display, PaneView, SizeInfo};
use crate::event::{
    ClickState, CycleDirection, Event, EventType, InlineSearchState, Mouse, TouchPurpose, TouchZoom,
};
use crate::layout::{PaneHit, Rect, SplitDirection};
use crate::message_bar::{self, Message};
use crate::pane::{PaneId, PaneOp};
use crate::scheduler::{Scheduler, TimerId, Topic};

pub mod keyboard;

/// Font size change interval in px.
pub const FONT_SIZE_STEP: f32 = 1.;

/// Interval for mouse scrolling during selection outside of the boundaries.
const SELECTION_SCROLLING_INTERVAL: Duration = Duration::from_millis(15);

/// Minimum number of pixels at the bottom/top where selection scrolling is performed.
const MIN_SELECTION_SCROLLING_HEIGHT: f64 = 5.;

/// Number of pixels for increasing the selection scrolling speed factor by one.
const SELECTION_SCROLLING_STEP: f64 = 20.;

/// Distance before a touch input is considered a drag.
const MAX_TAP_DISTANCE: f64 = 20.;

/// Threshold used for double_click/triple_click.
const CLICK_THRESHOLD: Duration = Duration::from_millis(400);

/// Escape sequence reporting a focus change to a terminal, if it has requested these reports.
pub fn focus_report(mode: TermMode, is_focused: bool) -> Option<&'static [u8]> {
    if !mode.contains(TermMode::FOCUS_IN_OUT) {
        return None;
    }

    Some(if is_focused { b"\x1b[I" } else { b"\x1b[O" })
}

/// Convert a position in the pixels of a window to the ones of a pane.
///
/// The position is relative to the top-left corner of `pane`, which is the pane's rectangle
/// inside of the window, so it is negative to the left of the pane and above it.
fn window_to_pane(x: i32, y: i32, pane: Rect) -> (i32, i32) {
    let to_pane = |position: i32, origin: u32| {
        position.saturating_sub(i32::try_from(origin).unwrap_or(i32::MAX))
    };

    (to_pane(x, pane.x), to_pane(y, pane.y))
}

/// Convert a position in the pixels of a pane to the ones of its window.
fn pane_to_window(x: usize, y: usize, pane: Rect) -> (usize, usize) {
    (x.saturating_add(pane.x as usize), y.saturating_add(pane.y as usize))
}

/// Check if a position in the pixels of a window is inside of a pane.
fn pane_contains(pane: Rect, x: i32, y: i32) -> bool {
    match (u32::try_from(x), u32::try_from(y)) {
        (Ok(x), Ok(y)) => pane.contains(x, y),
        // Positions to the left of the window or above it are outside of every pane.
        _ => false,
    }
}

/// Processes input from winit.
///
/// An escape sequence may be emitted in case specific keys or key combinations
/// are activated.
pub struct Processor<T: EventListener, A: ActionContext<T>> {
    pub ctx: A,
    _phantom: PhantomData<T>,
}

pub trait ActionContext<T: EventListener> {
    fn write_to_pty<B: Into<Cow<'static, [u8]>>>(&self, _data: B) {}
    fn mark_dirty(&mut self) {}
    fn size_info(&self) -> SizeInfo;
    fn pane_id(&self) -> PaneId;
    fn queue_pane_op(&mut self, _op: PaneOp) {}
    fn close_window(&mut self) {}
    fn copy_selection(&mut self, _ty: ClipboardType) {}
    fn start_selection(&mut self, _ty: SelectionType, _point: Point, _side: Side) {}
    fn toggle_selection(&mut self, _ty: SelectionType, _point: Point, _side: Side) {}
    fn update_selection(&mut self, _point: Point, _side: Side) {}
    fn clear_selection(&mut self) {}
    fn selection_is_empty(&self) -> bool;
    fn mouse_mut(&mut self) -> &mut Mouse;
    fn mouse(&self) -> &Mouse;
    fn touch_purpose(&mut self) -> &mut TouchPurpose;
    fn modifiers(&mut self) -> &mut Modifiers;
    fn scroll(&mut self, _scroll: Scroll) {}
    fn window(&mut self) -> &mut Window;
    fn display(&mut self) -> &mut Display;
    fn view(&mut self) -> &mut PaneView;

    /// Rectangle of the pane inside of its window.
    fn pane_rect(&self) -> Rect;

    /// Check if the window is split into more than one pane.
    fn is_split(&self) -> bool;

    /// Pane of the window and its part which contain a pixel of the window.
    fn pane_hit(&self, x: u32, y: u32) -> Option<PaneHit>;

    /// Change the mouse cursor of the window.
    fn set_mouse_cursor(&mut self, _cursor: CursorIcon) {}

    /// Hint highlighted by the mouse.
    fn highlighted_hint(&self) -> Option<&HintMatch> {
        None
    }

    /// Trigger the hint highlighted by the mouse.
    fn trigger_highlighted_hint(&mut self) {
        let hint = self.display().highlighted_hint.take();
        if let Some(hint) = &hint {
            self.trigger_hint(hint);
        }
        self.display().highlighted_hint = hint;
    }

    /// Change an IME inhibitor of the window.
    fn set_ime_inhibitor(&mut self, inhibitor: ImeInhibitor, inhibit: bool) {
        self.window().set_ime_inhibitor(inhibitor, inhibit);
    }

    /// Stop scrolling the viewport for a selection which is dragged beyond it.
    fn stop_selection_scrolling(&mut self);
    fn terminal(&self) -> &Term<T>;
    fn terminal_mut(&mut self) -> &mut Term<T>;
    fn spawn_new_instance(&mut self) {}
    #[cfg(target_os = "macos")]
    fn create_new_window(&mut self, _tabbing_id: Option<String>) {}
    #[cfg(not(target_os = "macos"))]
    fn create_new_window(&mut self) {}
    fn focus_window(&mut self, _direction: CycleDirection) {}
    fn change_font_size(&mut self, _delta: f32) {}
    fn reset_font_size(&mut self) {}
    fn pop_message(&mut self) {}
    fn message(&self) -> Option<&Message>;
    fn config(&self) -> &UiConfig;
    #[cfg(target_os = "macos")]
    fn event_loop(&self) -> &ActiveEventLoop;
    fn mouse_mode(&self) -> bool;
    fn clipboard_mut(&mut self) -> &mut Clipboard;
    fn scheduler_mut(&mut self) -> &mut Scheduler;
    fn start_search(&mut self, _direction: Direction) {}
    fn start_seeded_search(&mut self, _direction: Direction, _text: String) {}
    fn confirm_search(&mut self) {}
    fn cancel_search(&mut self) {}
    fn search_input(&mut self, _c: char) {}
    fn search_pop_word(&mut self) {}
    fn search_history_previous(&mut self) {}
    fn search_history_next(&mut self) {}
    fn search_next(&mut self, origin: Point, direction: Direction, side: Side) -> Option<Match>;
    fn advance_search_origin(&mut self, _direction: Direction) {}
    fn search_direction(&self) -> Direction;
    fn search_active(&self) -> bool;
    fn on_typing_start(&mut self) {}
    fn toggle_vi_mode(&mut self) {}
    fn inline_search_state(&mut self) -> &mut InlineSearchState;
    fn start_inline_search(&mut self, _direction: Direction, _stop_short: bool) {}
    fn inline_search_next(&mut self) {}
    fn inline_search_input(&mut self, _text: &str) {}
    fn inline_search_previous(&mut self) {}
    fn hint_input(&mut self, _character: char) {}
    fn trigger_hint(&mut self, _hint: &HintMatch) {}
    fn expand_selection(&mut self) {}
    fn semantic_word(&self, point: Point) -> String;
    fn on_terminal_input_start(&mut self) {}
    fn paste(&mut self, _text: &str, _bracketed: bool) {}
    fn spawn_daemon<I, S>(&self, _program: &str, _args: I)
    where
        I: IntoIterator<Item = S> + Debug + Copy,
        S: AsRef<OsStr>,
    {
    }
}

impl Action {
    fn toggle_selection<T, A>(ctx: &mut A, ty: SelectionType)
    where
        A: ActionContext<T>,
        T: EventListener,
    {
        ctx.toggle_selection(ty, ctx.terminal().vi_mode_cursor.point, Side::Left);

        // Make sure initial selection is not empty.
        if let Some(selection) = &mut ctx.terminal_mut().selection {
            selection.include_all();
        }
    }
}

trait Execute<T: EventListener> {
    fn execute<A: ActionContext<T>>(&self, ctx: &mut A);
}

impl<T: EventListener> Execute<T> for Action {
    #[inline]
    fn execute<A: ActionContext<T>>(&self, ctx: &mut A) {
        match self {
            Action::Esc(s) => ctx.paste(s, false),
            Action::Command(program) => ctx.spawn_daemon(program.program(), program.args()),
            Action::Hint(hint) => {
                ctx.display().hint_state.start(hint.clone());
                ctx.mark_dirty();
            },
            Action::ToggleViMode => {
                ctx.on_typing_start();
                ctx.toggle_vi_mode()
            },
            action @ (Action::ViMotion(_) | Action::Vi(_))
                if !ctx.terminal().mode().contains(TermMode::VI) =>
            {
                debug!("Ignoring {action:?}: Vi mode inactive");
            },
            Action::ViMotion(motion) => {
                ctx.on_typing_start();
                ctx.terminal_mut().vi_motion(*motion);
                ctx.mark_dirty();
            },
            Action::Vi(ViAction::ToggleNormalSelection) => {
                Self::toggle_selection(ctx, SelectionType::Simple);
            },
            Action::Vi(ViAction::ToggleLineSelection) => {
                Self::toggle_selection(ctx, SelectionType::Lines);
            },
            Action::Vi(ViAction::ToggleBlockSelection) => {
                Self::toggle_selection(ctx, SelectionType::Block);
            },
            Action::Vi(ViAction::ToggleSemanticSelection) => {
                Self::toggle_selection(ctx, SelectionType::Semantic);
            },
            Action::Vi(ViAction::Open) => {
                let hint = ctx.view().vi_highlighted_hint.take();
                if let Some(hint) = &hint {
                    ctx.mouse_mut().block_hint_launcher = false;
                    ctx.trigger_hint(hint);
                }
                ctx.view().vi_highlighted_hint = hint;
            },
            Action::Vi(ViAction::SearchNext) => {
                ctx.on_typing_start();

                let terminal = ctx.terminal();
                let direction = ctx.search_direction();
                let vi_point = terminal.vi_mode_cursor.point;
                let origin = match direction {
                    Direction::Right => vi_point.add(terminal, Boundary::None, 1),
                    Direction::Left => vi_point.sub(terminal, Boundary::None, 1),
                };

                if let Some(regex_match) = ctx.search_next(origin, direction, Side::Left) {
                    ctx.terminal_mut().vi_goto_point(*regex_match.start());
                    ctx.mark_dirty();
                }
            },
            Action::Vi(ViAction::SearchPrevious) => {
                ctx.on_typing_start();

                let terminal = ctx.terminal();
                let direction = ctx.search_direction().opposite();
                let vi_point = terminal.vi_mode_cursor.point;
                let origin = match direction {
                    Direction::Right => vi_point.add(terminal, Boundary::None, 1),
                    Direction::Left => vi_point.sub(terminal, Boundary::None, 1),
                };

                if let Some(regex_match) = ctx.search_next(origin, direction, Side::Left) {
                    ctx.terminal_mut().vi_goto_point(*regex_match.start());
                    ctx.mark_dirty();
                }
            },
            Action::Vi(ViAction::SearchStart) => {
                let terminal = ctx.terminal();
                let origin = terminal.vi_mode_cursor.point.sub(terminal, Boundary::None, 1);

                if let Some(regex_match) = ctx.search_next(origin, Direction::Left, Side::Left) {
                    ctx.terminal_mut().vi_goto_point(*regex_match.start());
                    ctx.mark_dirty();
                }
            },
            Action::Vi(ViAction::SearchEnd) => {
                let terminal = ctx.terminal();
                let origin = terminal.vi_mode_cursor.point.add(terminal, Boundary::None, 1);

                if let Some(regex_match) = ctx.search_next(origin, Direction::Right, Side::Right) {
                    ctx.terminal_mut().vi_goto_point(*regex_match.end());
                    ctx.mark_dirty();
                }
            },
            Action::Vi(ViAction::CenterAroundViCursor) => {
                let term = ctx.terminal();
                let display_offset = term.grid().display_offset() as i32;
                let target = -display_offset + term.screen_lines() as i32 / 2 - 1;
                let line = term.vi_mode_cursor.point.line;
                let scroll_lines = target - line.0;

                ctx.scroll(Scroll::Delta(scroll_lines));
            },
            Action::Vi(ViAction::InlineSearchForward) => {
                ctx.start_inline_search(Direction::Right, false)
            },
            Action::Vi(ViAction::InlineSearchBackward) => {
                ctx.start_inline_search(Direction::Left, false)
            },
            Action::Vi(ViAction::InlineSearchForwardShort) => {
                ctx.start_inline_search(Direction::Right, true)
            },
            Action::Vi(ViAction::InlineSearchBackwardShort) => {
                ctx.start_inline_search(Direction::Left, true)
            },
            Action::Vi(ViAction::InlineSearchNext) => ctx.inline_search_next(),
            Action::Vi(ViAction::InlineSearchPrevious) => ctx.inline_search_previous(),
            Action::Vi(ViAction::SemanticSearchForward | ViAction::SemanticSearchBackward) => {
                let seed_text = match ctx.terminal().selection_to_string() {
                    Some(selection) if !selection.is_empty() => selection,
                    // Get semantic word at the vi cursor position.
                    _ => ctx.semantic_word(ctx.terminal().vi_mode_cursor.point),
                };

                if !seed_text.is_empty() {
                    let direction = match self {
                        Action::Vi(ViAction::SemanticSearchForward) => Direction::Right,
                        _ => Direction::Left,
                    };
                    ctx.start_seeded_search(direction, seed_text);
                }
            },
            action @ Action::Search(_) if !ctx.search_active() => {
                debug!("Ignoring {action:?}: Search mode inactive");
            },
            Action::Search(SearchAction::SearchFocusNext) => {
                ctx.advance_search_origin(ctx.search_direction());
            },
            Action::Search(SearchAction::SearchFocusPrevious) => {
                let direction = ctx.search_direction().opposite();
                ctx.advance_search_origin(direction);
            },
            Action::Search(SearchAction::SearchConfirm) => ctx.confirm_search(),
            Action::Search(SearchAction::SearchCancel) => ctx.cancel_search(),
            Action::Search(SearchAction::SearchClear) => {
                let direction = ctx.search_direction();
                ctx.cancel_search();
                ctx.start_search(direction);
            },
            Action::Search(SearchAction::SearchDeleteWord) => ctx.search_pop_word(),
            Action::Search(SearchAction::SearchHistoryPrevious) => ctx.search_history_previous(),
            Action::Search(SearchAction::SearchHistoryNext) => ctx.search_history_next(),
            Action::Mouse(MouseAction::ExpandSelection) => ctx.expand_selection(),
            Action::SearchForward => ctx.start_search(Direction::Right),
            Action::SearchBackward => ctx.start_search(Direction::Left),
            Action::Copy => ctx.copy_selection(ClipboardType::Clipboard),
            #[cfg(not(any(target_os = "macos", windows)))]
            Action::CopySelection => ctx.copy_selection(ClipboardType::Selection),
            Action::ClearSelection => ctx.clear_selection(),
            Action::Paste => {
                let text = ctx.clipboard_mut().load(ClipboardType::Clipboard);
                ctx.paste(&text, true);
            },
            Action::PasteSelection => {
                let text = ctx.clipboard_mut().load(ClipboardType::Selection);
                ctx.paste(&text, true);
            },
            Action::ToggleFullscreen => ctx.window().toggle_fullscreen(),
            Action::ToggleMaximized => ctx.window().toggle_maximized(),
            #[cfg(target_os = "macos")]
            Action::ToggleSimpleFullscreen => ctx.window().toggle_simple_fullscreen(),
            #[cfg(target_os = "macos")]
            Action::Hide => ctx.event_loop().hide_application(),
            #[cfg(target_os = "macos")]
            Action::HideOtherApplications => ctx.event_loop().hide_other_applications(),
            #[cfg(not(target_os = "macos"))]
            Action::Hide => ctx.window().set_visible(false),
            Action::Minimize => ctx.window().set_minimized(true),
            Action::Quit => ctx.close_window(),
            Action::IncreaseFontSize => ctx.change_font_size(FONT_SIZE_STEP),
            Action::DecreaseFontSize => ctx.change_font_size(-FONT_SIZE_STEP),
            Action::ResetFontSize => ctx.reset_font_size(),
            Action::ScrollPageUp
            | Action::ScrollPageDown
            | Action::ScrollHalfPageUp
            | Action::ScrollHalfPageDown => {
                // Move vi mode cursor.
                let term = ctx.terminal_mut();
                let (scroll, amount) = match self {
                    Action::ScrollPageUp => (Scroll::PageUp, term.screen_lines() as i32),
                    Action::ScrollPageDown => (Scroll::PageDown, -(term.screen_lines() as i32)),
                    Action::ScrollHalfPageUp => {
                        let amount = term.screen_lines() as i32 / 2;
                        (Scroll::Delta(amount), amount)
                    },
                    Action::ScrollHalfPageDown => {
                        let amount = -(term.screen_lines() as i32 / 2);
                        (Scroll::Delta(amount), amount)
                    },
                    _ => unreachable!(),
                };

                let old_vi_cursor = term.vi_mode_cursor;
                term.vi_mode_cursor = term.vi_mode_cursor.scroll(term, amount);
                if old_vi_cursor != term.vi_mode_cursor {
                    ctx.mark_dirty();
                }

                ctx.scroll(scroll);
            },
            Action::ScrollLineUp => ctx.scroll(Scroll::Delta(1)),
            Action::ScrollLineDown => ctx.scroll(Scroll::Delta(-1)),
            Action::ScrollToTop => {
                ctx.scroll(Scroll::Top);

                // Move vi mode cursor.
                let topmost_line = ctx.terminal().topmost_line();
                ctx.terminal_mut().vi_mode_cursor.point.line = topmost_line;
                ctx.terminal_mut().vi_motion(ViMotion::FirstOccupied);
                ctx.mark_dirty();
            },
            Action::ScrollToBottom => {
                ctx.scroll(Scroll::Bottom);

                // Move vi mode cursor.
                let term = ctx.terminal_mut();
                term.vi_mode_cursor.point.line = term.bottommost_line();

                // Move to beginning twice, to always jump across linewraps.
                term.vi_motion(ViMotion::FirstOccupied);
                term.vi_motion(ViMotion::FirstOccupied);
                ctx.mark_dirty();
            },
            Action::ClearHistory => ctx.terminal_mut().clear_screen(ClearMode::Saved),
            Action::ClearLogNotice => ctx.pop_message(),
            #[cfg(not(target_os = "macos"))]
            Action::CreateNewWindow => ctx.create_new_window(),
            Action::SpawnNewInstance => ctx.spawn_new_instance(),
            Action::FocusNextWindow => ctx.focus_window(CycleDirection::Next),
            Action::FocusPreviousWindow => ctx.focus_window(CycleDirection::Previous),
            Action::CreateNewPane => ctx.queue_pane_op(PaneOp::Create),
            Action::SplitRight => ctx.queue_pane_op(PaneOp::Split(SplitDirection::Right)),
            Action::SplitDown => ctx.queue_pane_op(PaneOp::Split(SplitDirection::Down)),
            Action::FocusNextPane => ctx.queue_pane_op(PaneOp::FocusNext),
            Action::FocusPreviousPane => ctx.queue_pane_op(PaneOp::FocusPrevious),
            Action::ClosePane => {
                let pane_id = ctx.pane_id();
                ctx.queue_pane_op(PaneOp::Close(pane_id));
            },
            #[cfg(target_os = "macos")]
            Action::CreateNewWindow => ctx.create_new_window(None),
            #[cfg(target_os = "macos")]
            Action::CreateNewTab => {
                // Tabs on macOS are not possible without decorations.
                if ctx.config().window.decorations != Decorations::None {
                    let tabbing_id = Some(ctx.window().tabbing_id());
                    ctx.create_new_window(tabbing_id);
                }
            },
            #[cfg(target_os = "macos")]
            Action::SelectNextTab => ctx.window().select_next_tab(),
            #[cfg(target_os = "macos")]
            Action::SelectPreviousTab => ctx.window().select_previous_tab(),
            #[cfg(target_os = "macos")]
            Action::SelectTab1 => ctx.window().select_tab_at_index(0),
            #[cfg(target_os = "macos")]
            Action::SelectTab2 => ctx.window().select_tab_at_index(1),
            #[cfg(target_os = "macos")]
            Action::SelectTab3 => ctx.window().select_tab_at_index(2),
            #[cfg(target_os = "macos")]
            Action::SelectTab4 => ctx.window().select_tab_at_index(3),
            #[cfg(target_os = "macos")]
            Action::SelectTab5 => ctx.window().select_tab_at_index(4),
            #[cfg(target_os = "macos")]
            Action::SelectTab6 => ctx.window().select_tab_at_index(5),
            #[cfg(target_os = "macos")]
            Action::SelectTab7 => ctx.window().select_tab_at_index(6),
            #[cfg(target_os = "macos")]
            Action::SelectTab8 => ctx.window().select_tab_at_index(7),
            #[cfg(target_os = "macos")]
            Action::SelectTab9 => ctx.window().select_tab_at_index(8),
            #[cfg(target_os = "macos")]
            Action::SelectLastTab => ctx.window().select_last_tab(),
            _ => (),
        }
    }
}

impl<T: EventListener, A: ActionContext<T>> Processor<T, A> {
    pub fn new(ctx: A) -> Self {
        Self { ctx, _phantom: Default::default() }
    }

    /// Check if the pointer is above the pane.
    ///
    /// The frames around the panes of a split window and all of its other panes don't belong to
    /// the pane, so its terminal must not see any input of the pointer there. The pane of a
    /// window which isn't split receives all input of the pointer, like a window without panes.
    fn pointer_inside_pane(&self) -> bool {
        if !self.ctx.is_split() {
            return true;
        }

        let pane = self.ctx.pane_rect();
        self.ctx.mouse().pointer.is_some_and(|(x, y)| pane_contains(pane, x, y))
    }

    /// Check if any of the mouse buttons with a known state is held.
    fn mouse_button_pressed(&self) -> bool {
        let mouse = self.ctx.mouse();
        mouse.left_button_state == ElementState::Pressed
            || mouse.middle_button_state == ElementState::Pressed
            || mouse.right_button_state == ElementState::Pressed
    }

    /// Update the position of the mouse inside of the pane.
    ///
    /// The position is the one of the pointer in the pixels of the window, which is clamped to
    /// the pane.
    ///
    /// Returns `None` if nothing has changed for the terminal, or whether the mouse is above a
    /// different cell otherwise.
    fn update_mouse_position(&mut self, x: i32, y: i32) -> Option<bool> {
        let size_info = self.ctx.size_info();
        let pane = self.ctx.pane_rect();

        // The terminal only knows about positions inside of its pane.
        let (x, y) = window_to_pane(x, y, pane);

        let display_offset = self.ctx.terminal().grid().display_offset();
        let old_point = self.ctx.mouse().point(&size_info, pane, display_offset);

        let x = x.clamp(0, size_info.width() as i32 - 1) as usize;
        let y = y.clamp(0, size_info.height() as i32 - 1) as usize;
        let (window_x, window_y) = pane_to_window(x, y, pane);
        self.ctx.mouse_mut().x = window_x;
        self.ctx.mouse_mut().y = window_y;

        let inside_text_area = size_info.contains_point(x, y);
        let cell_side = self.cell_side(x);

        let point = self.ctx.mouse().point(&size_info, pane, display_offset);
        let cell_changed = old_point != point;

        // If the mouse hasn't changed cells, do nothing.
        if !cell_changed
            && self.ctx.mouse().cell_side == cell_side
            && self.ctx.mouse().inside_text_area == inside_text_area
        {
            return None;
        }

        self.ctx.mouse_mut().inside_text_area = inside_text_area;
        self.ctx.mouse_mut().cell_side = cell_side;

        Some(cell_changed)
    }

    /// Update the position of the mouse to the last known position of the pointer.
    ///
    /// The pointer doesn't have to move for being above a different pane or cell, since panes
    /// are moved, resized and activated with the keyboard.
    fn sync_mouse_position(&mut self) {
        if let Some((x, y)) = self.ctx.mouse().pointer {
            self.update_mouse_position(x, y);
        }
    }

    /// Update the mouse of a pane which has just become the active one, or was moved or resized.
    ///
    /// The pointer hasn't moved, but it is above a different cell or terminal now.
    pub fn sync_pointer(&mut self) {
        if self.pointer_inside_pane() {
            self.sync_mouse_position();
        }

        self.reset_mouse_cursor();
    }

    /// Handle the press of the left button which has made the pane the active one.
    ///
    /// The pane which was the active one has never seen the press, so it is handled like
    /// every other press above the pane. Only its release never launches a hint, since the
    /// user had no way of telling what is below the pointer before the pane was focused.
    ///
    /// Returns `false` if the press wasn't handled, since the pointer isn't above the pane.
    pub fn focus_press(&mut self) -> bool {
        if !self.pointer_inside_pane() {
            return false;
        }

        self.mouse_input(ElementState::Pressed, MouseButton::Left);
        self.ctx.mouse_mut().left_press_focused_pane = true;

        true
    }

    /// Request the focus for the pane below the pointer, for a press of the left button.
    ///
    /// Returns `true` if the pane handles the press itself once it is the active one.
    fn focus_pane_at_pointer(&mut self) -> bool {
        // Positions outside of the window belong to no pane.
        let hit =
            self.ctx.mouse().pointer.and_then(|(x, y)| {
                self.ctx.pane_hit(u32::try_from(x).ok()?, u32::try_from(y).ok()?)
            });

        let (pane_id, deliver_press) = match hit {
            Some(PaneHit::Content(pane_id)) => (pane_id, true),
            // The terminal of a pane has nothing below its frame, so the press only focuses it.
            Some(PaneHit::Frame(pane_id)) => (pane_id, false),
            None => return false,
        };

        // The pane is the active one already.
        if pane_id == self.ctx.pane_id() {
            return false;
        }

        self.ctx.queue_pane_op(PaneOp::Focus { pane_id, deliver_press });

        deliver_press
    }

    /// Release all buttons held above the pane.
    ///
    /// This must be called before the pane stops receiving the input of the mouse or its cells
    /// are moved. The terminal is told about the releases, so no button stays held for its
    /// application. The releases of the user are ignored once they arrive, whichever pane is
    /// the active one by then.
    ///
    /// Other than the release of a button by the user, this never launches a hint. The
    /// selection of a drag is only copied if `copy_selection` is set.
    pub fn release_mouse_buttons(&mut self, copy_selection: bool) {
        let mouse = self.ctx.mouse_mut();
        let release = |state: &mut ElementState| {
            mem::replace(state, ElementState::Released) == ElementState::Pressed
        };
        let buttons = [
            (MouseButton::Left, 0, release(&mut mouse.left_button_state)),
            (MouseButton::Middle, 1, release(&mut mouse.middle_button_state)),
            (MouseButton::Right, 2, release(&mut mouse.right_button_state)),
        ];

        if buttons.iter().all(|(.., held)| !held) {
            return;
        }

        // The buttons are still held by the user, whose releases have been handled with this.
        for (button, ..) in buttons.iter().filter(|(.., held)| *held) {
            self.ctx.mouse_mut().ignore_next_release(*button);
        }

        // A release the user didn't make must never launch a hint.
        self.ctx.mouse_mut().block_hint_launcher = true;

        // The viewport isn't scrolled for a drag which has ended.
        self.ctx.stop_selection_scrolling();

        let mouse_mode = self.ctx.mouse_mode();
        let mut selection_released = false;

        for (button, code, _) in buttons.into_iter().filter(|(.., held)| *held) {
            // Report the release to an application tracking the mouse, but only for a press
            // which was reported to it.
            //
            // The modifiers are the ones of the key binding the buttons are released for, so
            // Shift isn't a request for selecting text like it is for the buttons of the user.
            let reported = self.ctx.mouse_mut().take_press_reported(button);
            if reported && mouse_mode {
                self.mouse_report(code, ElementState::Released);
            } else if let MouseButton::Left | MouseButton::Right = button {
                selection_released = true;
            }
        }

        // Copy the selection like the release of the button which was dragging it.
        if selection_released && copy_selection {
            self.ctx.copy_selection(ClipboardType::Selection);
        }
    }

    /// Stop tracking the pointer once it has left the pane without any button being held.
    fn pointer_left_pane(&mut self) {
        self.ctx.mouse_mut().inside_text_area = false;

        // Remove the highlight of the hint below the pointer.
        self.ctx.mouse_mut().hint_highlight_dirty = true;

        let mouse_state = self.cursor_state();
        self.ctx.set_mouse_cursor(mouse_state);
    }

    #[inline]
    pub fn mouse_moved(&mut self, position: PhysicalPosition<f64>) {
        let pane = self.ctx.pane_rect();
        let (x, y) = position.into();

        let was_inside_pane = self.pointer_inside_pane();
        let moved = self.ctx.mouse().pointer.is_some_and(|pointer| pointer != (x, y));
        self.ctx.mouse_mut().pointer = Some((x, y));

        // The user aims at whatever is below the pointer again. The position of a pointer
        // which hasn't moved is reported as well, like with every press on some platforms,
        // which is the first time it is known for a pointer the window has never seen.
        if moved {
            self.ctx.mouse_mut().block_hint_launcher_until_motion = false;
        }

        // Outside of the pane, only the motion of drags which were started inside of it is
        // handled.
        if !self.pointer_inside_pane() && !self.mouse_button_pressed() {
            if was_inside_pane {
                self.pointer_left_pane();
            }
            return;
        }

        let lmb_pressed = self.ctx.mouse().left_button_state == ElementState::Pressed;
        let rmb_pressed = self.ctx.mouse().right_button_state == ElementState::Pressed;
        if !self.ctx.selection_is_empty() && (lmb_pressed || rmb_pressed) {
            // The scrolling depends on the position relative to the top of the pane.
            let (_, pane_y) = window_to_pane(x, y, pane);
            self.update_selection_scrolling(pane_y);
        }

        let cell_changed = match self.update_mouse_position(x, y) {
            Some(cell_changed) => cell_changed,
            // Always handle the motion of a pointer returning to the pane.
            None if !was_inside_pane => false,
            None => return,
        };

        let size_info = self.ctx.size_info();
        let display_offset = self.ctx.terminal().grid().display_offset();
        let point = self.ctx.mouse().point(&size_info, pane, display_offset);
        let cell_side = self.ctx.mouse().cell_side;

        // Update mouse state and check for URL change.
        let mouse_state = self.cursor_state();
        self.ctx.set_mouse_cursor(mouse_state);

        // Prompt hint highlight update.
        self.ctx.mouse_mut().hint_highlight_dirty = true;

        // Don't launch URLs if mouse has moved.
        self.ctx.mouse_mut().block_hint_launcher = true;

        if (lmb_pressed || rmb_pressed)
            && (self.ctx.modifiers().state().shift_key() || !self.ctx.mouse_mode())
        {
            self.ctx.update_selection(point, cell_side);
        } else if cell_changed
            && self.ctx.terminal().mode().intersects(TermMode::MOUSE_MOTION | TermMode::MOUSE_DRAG)
        {
            if lmb_pressed {
                self.mouse_report(32, ElementState::Pressed);
            } else if self.ctx.mouse().middle_button_state == ElementState::Pressed {
                self.mouse_report(33, ElementState::Pressed);
            } else if self.ctx.mouse().right_button_state == ElementState::Pressed {
                self.mouse_report(34, ElementState::Pressed);
            } else if self.ctx.terminal().mode().contains(TermMode::MOUSE_MOTION) {
                self.mouse_report(35, ElementState::Pressed);
            }
        }
    }

    /// Check which side of a cell an X coordinate of the pane lies on.
    fn cell_side(&self, x: usize) -> Side {
        let size_info = self.ctx.size_info();

        let cell_x =
            x.saturating_sub(size_info.padding_x() as usize) % size_info.cell_width() as usize;
        let half_cell_width = (size_info.cell_width() / 2.0) as usize;

        let additional_padding =
            (size_info.width() - size_info.padding_x() * 2.) % size_info.cell_width();
        let end_of_grid = size_info.width() - size_info.padding_x() - additional_padding;

        if cell_x > half_cell_width
            // Edge case when mouse leaves the window.
            || x as f32 >= end_of_grid
        {
            Side::Right
        } else {
            Side::Left
        }
    }

    fn mouse_report(&mut self, button: u8, state: ElementState) {
        let display_offset = self.ctx.terminal().grid().display_offset();
        let pane = self.ctx.pane_rect();
        let point = self.ctx.mouse().point(&self.ctx.size_info(), pane, display_offset);

        // Assure the mouse point is not in the scrollback.
        if point.line < 0 {
            return;
        }

        // Calculate modifiers value.
        let mut mods = 0;
        let modifiers = self.ctx.modifiers().state();
        if modifiers.shift_key() {
            mods += 4;
        }
        if modifiers.alt_key() {
            mods += 8;
        }
        if modifiers.control_key() {
            mods += 16;
        }

        // Report mouse events.
        if self.ctx.terminal().mode().contains(TermMode::SGR_MOUSE) {
            self.sgr_mouse_report(point, button + mods, state);
        } else if let ElementState::Released = state {
            self.normal_mouse_report(point, 3 + mods);
        } else {
            self.normal_mouse_report(point, button + mods);
        }
    }

    fn normal_mouse_report(&mut self, point: Point, button: u8) {
        let Point { line, column } = point;
        let utf8 = self.ctx.terminal().mode().contains(TermMode::UTF8_MOUSE);

        let max_point = if utf8 { 2015 } else { 223 };

        if line >= max_point || column >= max_point {
            return;
        }

        let mut msg = vec![b'\x1b', b'[', b'M', 32 + button];

        let mouse_pos_encode = |pos: usize| -> Vec<u8> {
            let pos = 32 + 1 + pos;
            let first = 0xC0 + pos / 64;
            let second = 0x80 + (pos & 63);
            vec![first as u8, second as u8]
        };

        if utf8 && column >= Column(95) {
            msg.append(&mut mouse_pos_encode(column.0));
        } else {
            msg.push(32 + 1 + column.0 as u8);
        }

        if utf8 && line >= 95 {
            msg.append(&mut mouse_pos_encode(line.0 as usize));
        } else {
            msg.push(32 + 1 + line.0 as u8);
        }

        self.ctx.write_to_pty(msg);
    }

    fn sgr_mouse_report(&mut self, point: Point, button: u8, state: ElementState) {
        let c = match state {
            ElementState::Pressed => 'M',
            ElementState::Released => 'm',
        };

        let msg = format!("\x1b[<{};{};{}{}", button, point.column + 1, point.line + 1, c);
        self.ctx.write_to_pty(msg.into_bytes());
    }

    fn on_mouse_press(&mut self, button: MouseButton) {
        // Handle mouse mode.
        if !self.ctx.modifiers().state().shift_key() && self.ctx.mouse_mode() {
            self.ctx.mouse_mut().click_state = ClickState::None;

            let code = match button {
                MouseButton::Left => 0,
                MouseButton::Middle => 1,
                MouseButton::Right => 2,
                // Can't properly report more than three buttons..
                MouseButton::Back | MouseButton::Forward | MouseButton::Other(_) => return,
            };

            self.ctx.mouse_mut().set_press_reported(button, true);
            self.mouse_report(code, ElementState::Pressed);
        } else {
            // Calculate time since the last click to handle double/triple clicks.
            let now = Instant::now();
            let elapsed = now - self.ctx.mouse().last_click_timestamp;
            self.ctx.mouse_mut().last_click_timestamp = now;

            // Update multi-click state.
            self.ctx.mouse_mut().click_state = match self.ctx.mouse().click_state {
                // Reset click state if button has changed.
                _ if button != self.ctx.mouse().last_click_button => {
                    self.ctx.mouse_mut().last_click_button = button;
                    ClickState::Click
                },
                ClickState::Click if elapsed < CLICK_THRESHOLD => ClickState::DoubleClick,
                ClickState::DoubleClick if elapsed < CLICK_THRESHOLD => ClickState::TripleClick,
                _ => ClickState::Click,
            };

            // Load mouse point, treating message bar and padding as the closest cell.
            let display_offset = self.ctx.terminal().grid().display_offset();
            let pane = self.ctx.pane_rect();
            let point = self.ctx.mouse().point(&self.ctx.size_info(), pane, display_offset);

            if let MouseButton::Left = button {
                self.on_left_click(point)
            }
        }
    }

    /// Handle left click selection and vi mode cursor movement.
    fn on_left_click(&mut self, point: Point) {
        let side = self.ctx.mouse().cell_side;
        let control = self.ctx.modifiers().state().control_key();

        match self.ctx.mouse().click_state {
            ClickState::Click => {
                // Don't launch URLs if this click cleared the selection, or if they are below
                // the mouse without the user having moved the pointer there or having had the
                // time to see them.
                self.ctx.mouse_mut().block_hint_launcher = !self.ctx.selection_is_empty()
                    || self.ctx.mouse().block_hint_launcher_until_motion
                    || self.ctx.mouse().hint_launcher_held_back(CLICK_THRESHOLD);

                self.ctx.clear_selection();

                // Start new empty selection.
                if control {
                    self.ctx.start_selection(SelectionType::Block, point, side);
                } else {
                    self.ctx.start_selection(SelectionType::Simple, point, side);
                }
            },
            ClickState::DoubleClick if !control => {
                self.ctx.mouse_mut().block_hint_launcher = true;
                self.ctx.start_selection(SelectionType::Semantic, point, side);
            },
            ClickState::TripleClick if !control => {
                self.ctx.mouse_mut().block_hint_launcher = true;
                self.ctx.start_selection(SelectionType::Lines, point, side);
            },
            _ => (),
        };

        // Move vi mode cursor to mouse click position.
        if self.ctx.terminal().mode().contains(TermMode::VI) && !self.ctx.search_active() {
            self.ctx.terminal_mut().vi_mode_cursor.point = point;
            self.ctx.mark_dirty();
        }
    }

    fn on_mouse_release(&mut self, button: MouseButton) {
        if !self.ctx.modifiers().state().shift_key() && self.ctx.mouse_mode() {
            let code = match button {
                MouseButton::Left => 0,
                MouseButton::Middle => 1,
                MouseButton::Right => 2,
                // Can't properly report more than three buttons.
                MouseButton::Back | MouseButton::Forward | MouseButton::Other(_) => return,
            };
            self.mouse_report(code, ElementState::Released);
            return;
        }

        // Trigger hints highlighted by the mouse.
        if button == MouseButton::Left {
            self.ctx.trigger_highlighted_hint();
        }

        self.ctx.stop_selection_scrolling();

        if let MouseButton::Left | MouseButton::Right = button {
            // Copy selection on release, to prevent flooding the display server.
            self.ctx.copy_selection(ClipboardType::Selection);
        }
    }

    pub fn mouse_wheel_input(&mut self, delta: MouseScrollDelta, phase: TouchPhase) {
        // The wheel only scrolls the terminal below the pointer. While the position of the
        // pointer is unknown, it scrolls the terminal of the active pane like it does in a
        // window which isn't split.
        let pointer_known = self.ctx.mouse().pointer.is_some();
        if pointer_known && !self.pointer_inside_pane() {
            return;
        }

        // Scroll at the position of the pointer, which might have been moved while it wasn't
        // above the pane. This is never the case for a window which isn't split.
        if self.ctx.is_split() {
            self.sync_mouse_position();
        }

        let multiplier = self.ctx.config().scrolling.multiplier;
        match delta {
            MouseScrollDelta::LineDelta(columns, lines) => {
                let new_scroll_px_x = columns * self.ctx.size_info().cell_width();
                let new_scroll_px_y = lines * self.ctx.size_info().cell_height();
                self.scroll_terminal(
                    new_scroll_px_x as f64,
                    new_scroll_px_y as f64,
                    multiplier as f64,
                );
            },
            MouseScrollDelta::PixelDelta(mut lpos) => {
                match phase {
                    TouchPhase::Started => {
                        // Reset offset to zero.
                        self.ctx.mouse_mut().accumulated_scroll = Default::default();
                    },
                    TouchPhase::Moved => {
                        // When the angle between (x, 0) and (x, y) is lower than ~25 degrees
                        // (cosine is larger that 0.9) we consider this scrolling as horizontal.
                        if lpos.x.abs() / lpos.x.hypot(lpos.y) > 0.9 {
                            lpos.y = 0.;
                        } else {
                            lpos.x = 0.;
                        }

                        self.scroll_terminal(lpos.x, lpos.y, multiplier as f64);
                    },
                    _ => (),
                }
            },
        }
    }

    fn scroll_terminal(&mut self, new_scroll_x_px: f64, new_scroll_y_px: f64, multiplier: f64) {
        const MOUSE_WHEEL_UP: u8 = 64;
        const MOUSE_WHEEL_DOWN: u8 = 65;
        const MOUSE_WHEEL_LEFT: u8 = 66;
        const MOUSE_WHEEL_RIGHT: u8 = 67;

        let width = f64::from(self.ctx.size_info().cell_width());
        let height = f64::from(self.ctx.size_info().cell_height());

        let multiplier = if self.ctx.mouse_mode() { 1. } else { multiplier };

        self.ctx.mouse_mut().accumulated_scroll.x += new_scroll_x_px * multiplier;
        self.ctx.mouse_mut().accumulated_scroll.y += new_scroll_y_px * multiplier;

        let lines = (self.ctx.mouse().accumulated_scroll.y / height).abs() as usize;
        let columns = (self.ctx.mouse().accumulated_scroll.x / width).abs() as usize;

        let is_scroll_up = new_scroll_y_px > 0.;
        let event = if is_scroll_up { MouseEvent::WheelUp } else { MouseEvent::WheelDown };

        if lines != 0 && self.process_mouse_bindings(event) {
            // Repeat for remaining number of lines.
            for _ in 1..lines {
                self.process_mouse_bindings(event);
            }
        } else if self.ctx.mouse_mode() {
            let code = if is_scroll_up { MOUSE_WHEEL_UP } else { MOUSE_WHEEL_DOWN };
            for _ in 0..lines {
                self.mouse_report(code, ElementState::Pressed);
            }

            let code = if new_scroll_x_px > 0. { MOUSE_WHEEL_LEFT } else { MOUSE_WHEEL_RIGHT };
            for _ in 0..columns {
                self.mouse_report(code, ElementState::Pressed);
            }
        } else if self
            .ctx
            .terminal()
            .mode()
            .contains(TermMode::ALT_SCREEN | TermMode::ALTERNATE_SCROLL)
            && !self.ctx.modifiers().state().shift_key()
        {
            // The chars here are the same as for the respective arrow keys.
            let line_cmd = if is_scroll_up { b'A' } else { b'B' };
            let column_cmd = if new_scroll_x_px > 0. { b'D' } else { b'C' };

            let mut content = Vec::with_capacity(3 * (lines + columns));

            for _ in 0..lines {
                content.push(0x1b);
                content.push(b'O');
                content.push(line_cmd);
            }

            for _ in 0..columns {
                content.push(0x1b);
                content.push(b'O');
                content.push(column_cmd);
            }

            self.ctx.write_to_pty(content);
        } else if lines != 0 {
            let lines = if is_scroll_up { lines as i32 } else { -(lines as i32) };
            self.ctx.scroll(Scroll::Delta(lines));
        }

        self.ctx.mouse_mut().accumulated_scroll.x %= width;
        self.ctx.mouse_mut().accumulated_scroll.y %= height;
    }

    pub fn on_focus_change(&mut self, is_focused: bool) {
        if let Some(report) = focus_report(*self.ctx.terminal().mode(), is_focused) {
            self.ctx.write_to_pty(report);
        }
    }

    /// Handle touch input.
    pub fn touch(&mut self, touch: TouchEvent) {
        match touch.phase {
            TouchPhase::Started => self.on_touch_start(touch),
            TouchPhase::Moved => self.on_touch_motion(touch),
            TouchPhase::Ended | TouchPhase::Cancelled => self.on_touch_end(touch),
        }
    }

    /// Handle beginning of touch input.
    pub fn on_touch_start(&mut self, touch: TouchEvent) {
        // Touches outside of the pane aren't meant for its terminal, so they invalidate the
        // entire gesture instead of becoming a part of it.
        let (x, y) = touch.location.into();
        if self.ctx.is_split() && !pane_contains(self.ctx.pane_rect(), x, y) {
            self.ctx.touch_purpose().invalidate(Some(touch.id));
            return;
        }

        // Inhibit IME on touch while not focused, forcing a touch tap while focused to enable IME.
        if !self.ctx.terminal().is_focused {
            self.ctx.set_ime_inhibitor(ImeInhibitor::TOUCH, true);
        }

        let touch_purpose = self.ctx.touch_purpose();
        *touch_purpose = match mem::take(touch_purpose) {
            TouchPurpose::None => TouchPurpose::Tap(touch),
            TouchPurpose::Tap(start) => TouchPurpose::Zoom(TouchZoom::new((start, touch))),
            TouchPurpose::ZoomPendingSlot(slot) => {
                TouchPurpose::Zoom(TouchZoom::new((slot, touch)))
            },
            TouchPurpose::Zoom(zoom) => {
                let slots = zoom.slots();
                let mut set = HashSet::default();
                set.insert(slots.0.id);
                set.insert(slots.1.id);
                TouchPurpose::Invalid(set)
            },
            TouchPurpose::Scroll(event) | TouchPurpose::Select(event) => {
                let mut set = HashSet::default();
                set.insert(event.id);
                TouchPurpose::Invalid(set)
            },
            TouchPurpose::Invalid(mut slots) => {
                slots.insert(touch.id);
                TouchPurpose::Invalid(slots)
            },
        };
    }

    /// Handle touch input movement.
    pub fn on_touch_motion(&mut self, touch: TouchEvent) {
        let touch_purpose = self.ctx.touch_purpose();
        match touch_purpose {
            TouchPurpose::None => (),
            // Handle transition from tap to scroll/select.
            TouchPurpose::Tap(start) => {
                let delta_x = touch.location.x - start.location.x;
                let delta_y = touch.location.y - start.location.y;
                if delta_x.abs() > MAX_TAP_DISTANCE {
                    // Update gesture state.
                    let start_location = start.location;
                    *touch_purpose = TouchPurpose::Select(*start);

                    // Start simulated mouse input.
                    self.mouse_moved(start_location);

                    // Touches never change the focus, so nothing is selected by a touch whose
                    // pane has moved away since it has started.
                    if !self.pointer_inside_pane() {
                        self.ctx.touch_purpose().invalidate(None);
                        return;
                    }

                    self.mouse_input(ElementState::Pressed, MouseButton::Left);

                    // Apply motion since touch start.
                    self.on_touch_motion(touch);
                } else if delta_y.abs() > MAX_TAP_DISTANCE {
                    // Update gesture state.
                    *touch_purpose = TouchPurpose::Scroll(*start);

                    // Apply motion since touch start.
                    self.on_touch_motion(touch);
                }
            },
            TouchPurpose::Zoom(zoom) => {
                let font_delta = zoom.font_delta(touch);
                self.ctx.change_font_size(font_delta);
            },
            TouchPurpose::Scroll(last_touch) => {
                // Calculate delta and update last touch position.
                let delta_y = touch.location.y - last_touch.location.y;
                *touch_purpose = TouchPurpose::Scroll(touch);

                // Use a fixed scroll factor for touchscreens, to accurately track finger motion.
                self.scroll_terminal(0., delta_y, 1.0);
            },
            TouchPurpose::Select(_) => self.mouse_moved(touch.location),
            TouchPurpose::ZoomPendingSlot(_) | TouchPurpose::Invalid(_) => (),
        }
    }

    /// Handle end of touch input.
    pub fn on_touch_end(&mut self, touch: TouchEvent) {
        // Finalize the touch motion up to the release point.
        self.on_touch_motion(touch);

        let touch_purpose = self.ctx.touch_purpose();
        match touch_purpose {
            // Simulate LMB clicks.
            TouchPurpose::Tap(start) => {
                let start_location = start.location;
                *touch_purpose = Default::default();

                self.mouse_moved(start_location);

                // Touches never change the focus, so a tap whose pane has moved away since it
                // has started is dropped.
                if self.pointer_inside_pane() {
                    self.mouse_input(ElementState::Pressed, MouseButton::Left);
                    self.mouse_input(ElementState::Released, MouseButton::Left);
                }

                self.ctx.set_ime_inhibitor(ImeInhibitor::TOUCH, false);
            },
            // Transition zoom to pending state once a finger was released.
            TouchPurpose::Zoom(zoom) => {
                let slots = zoom.slots();
                let remaining = if slots.0.id == touch.id { slots.1 } else { slots.0 };
                *touch_purpose = TouchPurpose::ZoomPendingSlot(remaining);
            },
            TouchPurpose::ZoomPendingSlot(_) => *touch_purpose = Default::default(),
            // Reset touch state once all slots were released.
            TouchPurpose::Invalid(slots) => {
                slots.remove(&touch.id);
                if slots.is_empty() {
                    *touch_purpose = Default::default();
                }
            },
            // Release simulated LMB.
            TouchPurpose::Select(_) => {
                *touch_purpose = Default::default();
                self.mouse_input(ElementState::Released, MouseButton::Left);
            },
            // Reset touch state on scroll finish.
            TouchPurpose::Scroll(_) => *touch_purpose = Default::default(),
            TouchPurpose::None => (),
        }
    }

    /// Reset mouse cursor based on modifier and terminal state.
    #[inline]
    pub fn reset_mouse_cursor(&mut self) {
        let mouse_state = self.cursor_state();
        self.ctx.set_mouse_cursor(mouse_state);
    }

    /// Modifier state change.
    pub fn modifiers_input(&mut self, modifiers: Modifiers) {
        *self.ctx.modifiers() = modifiers;

        // Prompt hint highlight update.
        self.ctx.mouse_mut().hint_highlight_dirty = true;

        // Update mouse state and check for URL change.
        let mouse_state = self.cursor_state();
        self.ctx.set_mouse_cursor(mouse_state);
    }

    /// Check if the press or release of a mouse button is meant for the pane.
    fn accepts_mouse_button(&mut self, state: ElementState, button: MouseButton) -> bool {
        // The release of a button which was released for a pane already or whose press wasn't
        // handled by any pane is ignored as well, whichever pane is the active one by now and
        // even if the window isn't split anymore. Every press starts over, so a release which
        // has never arrived is forgotten.
        let release_ignored = self.ctx.mouse_mut().take_ignored_release(button);
        if release_ignored && state == ElementState::Released {
            // The button isn't held anymore, even if the pane has never seen the release of
            // an earlier press. An application which has seen that press still never sees a
            // release for it.
            self.ctx.mouse_mut().forget_press(button);

            return false;
        }

        // The pane of a window which isn't split receives all buttons, like a window without
        // panes.
        if !self.ctx.is_split() {
            return true;
        }

        let mouse = self.ctx.mouse();
        let button_state = match button {
            MouseButton::Left => mouse.left_button_state,
            MouseButton::Middle => mouse.middle_button_state,
            MouseButton::Right => mouse.right_button_state,
            // The state of all other buttons isn't tracked.
            _ => return self.pointer_inside_pane(),
        };

        match state {
            ElementState::Pressed => {
                let inside_pane = self.pointer_inside_pane();

                // The left button focuses the pane below the pointer, which handles the press
                // itself once it is the active one if the pointer is above its content.
                let handled =
                    inside_pane || (button == MouseButton::Left && self.focus_pane_at_pointer());

                // The release of a press which no pane handles isn't meant for any pane
                // either, even if the window isn't split anymore once it arrives.
                if !handled {
                    self.ctx.mouse_mut().ignore_next_release(button);
                }

                inside_pane
            },
            // A button is released wherever the pointer is, but only for the pane which has
            // seen its press. This ignores every release without a press, which the records
            // of ignored releases can't know about, like the one of a press the window has
            // never received.
            ElementState::Released => button_state == ElementState::Pressed,
        }
    }

    pub fn mouse_input(&mut self, state: ElementState, button: MouseButton) {
        // Ignore buttons which are pressed above the frame of the pane or a different pane,
        // with the left button requesting the focus for the pane below the pointer instead.
        if !self.accepts_mouse_button(state, button) {
            return;
        }

        // Press the button at the position of the pointer, which might have been moved while
        // it wasn't above the pane. This is never the case for a window which isn't split.
        if state == ElementState::Pressed && self.ctx.is_split() {
            self.sync_mouse_position();
        }

        match button {
            MouseButton::Left => self.ctx.mouse_mut().left_button_state = state,
            MouseButton::Middle => self.ctx.mouse_mut().middle_button_state = state,
            MouseButton::Right => self.ctx.mouse_mut().right_button_state = state,
            _ => (),
        }

        // The application only knows about the press once it was reported, which the message
        // bar and Shift prevent.
        self.ctx.mouse_mut().set_press_reported(button, false);

        // The release of the press which has made the pane the active one never launches a
        // hint, whatever has unblocked the launcher since the press. Every other press starts
        // over.
        if button == MouseButton::Left {
            let focus_press = mem::take(&mut self.ctx.mouse_mut().left_press_focused_pane);
            if focus_press && state == ElementState::Released {
                self.ctx.mouse_mut().block_hint_launcher = true;
            }
        }

        // Skip normal mouse events if the message bar has been clicked.
        if self.message_bar_cursor_state() == Some(CursorIcon::Pointer)
            && state == ElementState::Pressed
        {
            let size = self.ctx.size_info();

            let current_lines = self.ctx.message().map_or(0, |m| m.text(&size).len());

            self.ctx.clear_selection();
            self.ctx.pop_message();

            // Reset cursor when message bar height changed or all messages are gone.
            let new_lines = self.ctx.message().map_or(0, |m| m.text(&size).len());

            let new_icon = match current_lines.cmp(&new_lines) {
                Ordering::Less => CursorIcon::Default,
                Ordering::Equal => CursorIcon::Pointer,
                Ordering::Greater => {
                    if self.ctx.mouse_mode() {
                        CursorIcon::Default
                    } else {
                        CursorIcon::Text
                    }
                },
            };

            self.ctx.set_mouse_cursor(new_icon);
        } else {
            match state {
                ElementState::Pressed => {
                    // Process mouse press before bindings to update the `click_state`.
                    self.on_mouse_press(button);
                    self.process_mouse_bindings(MouseEvent::Button(button));
                },
                ElementState::Released => self.on_mouse_release(button),
            }
        }

        // A drag which has ended above the frame of the pane or a different pane leaves the
        // pointer outside of the pane.
        if state == ElementState::Released
            && !self.pointer_inside_pane()
            && !self.mouse_button_pressed()
        {
            self.pointer_left_pane();
        }
    }

    /// Attempt to find a binding and execute its action.
    ///
    /// The provided mode, mods, and key must match what is allowed by a binding
    /// for its action to be executed.
    fn process_mouse_bindings(&mut self, event: MouseEvent) -> bool {
        let mode = BindingMode::new(self.ctx.terminal().mode(), self.ctx.search_active());
        let mouse_mode = self.ctx.mouse_mode();
        let mods = self.ctx.modifiers().state();
        let mouse_bindings = self.ctx.config().mouse_bindings().to_owned();

        // If mouse mode is active, also look for bindings without shift.
        let fallback_allowed = mouse_mode && mods.contains(ModifiersState::SHIFT);
        let mut match_found: bool = false;

        for binding in &mouse_bindings {
            // Don't trigger normal bindings in mouse mode unless Shift is pressed.
            if binding.is_triggered_by(mode, mods, &event) && (fallback_allowed || !mouse_mode) {
                binding.action.execute(&mut self.ctx);
                match_found = true;
            }
        }

        if fallback_allowed && !match_found {
            let fallback_mods = mods & !ModifiersState::SHIFT;
            for binding in &mouse_bindings {
                if binding.is_triggered_by(mode, fallback_mods, &event) {
                    binding.action.execute(&mut self.ctx);
                    match_found = true;
                }
            }
        }

        match_found
    }

    /// Check mouse icon state in relation to the message bar.
    fn message_bar_cursor_state(&self) -> Option<CursorIcon> {
        // Since search is above the message bar, the button is offset by search's height.
        let search_height = usize::from(self.ctx.search_active());

        // Calculate Y position of the end of the last terminal line.
        let size = self.ctx.size_info();
        let terminal_end = size.padding_y() as usize
            + size.cell_height() as usize * (size.screen_lines() + search_height);

        let pane = self.ctx.pane_rect();
        let (_, mouse_y) = self.ctx.mouse().position(pane);
        let display_offset = self.ctx.terminal().grid().display_offset();
        let point = self.ctx.mouse().point(&self.ctx.size_info(), pane, display_offset);

        if self.ctx.message().is_none() || (mouse_y <= terminal_end) {
            None
        } else if mouse_y <= terminal_end + size.cell_height() as usize
            && point.column + message_bar::CLOSE_BUTTON_TEXT.len() >= size.columns()
        {
            Some(CursorIcon::Pointer)
        } else {
            Some(CursorIcon::Default)
        }
    }

    /// Icon state of the cursor.
    fn cursor_state(&mut self) -> CursorIcon {
        // The mouse cursor of the terminal is only shown above its pane.
        if !self.pointer_inside_pane() {
            return CursorIcon::Default;
        }

        let display_offset = self.ctx.terminal().grid().display_offset();
        let pane = self.ctx.pane_rect();
        let point = self.ctx.mouse().point(&self.ctx.size_info(), pane, display_offset);
        let hyperlink = self.ctx.terminal().grid()[point].hyperlink();

        // Function to check if mouse is on top of a hint.
        let hint_highlighted = |hint: &HintMatch| hint.should_highlight(point, hyperlink.as_ref());

        if let Some(mouse_state) = self.message_bar_cursor_state() {
            mouse_state
        } else if self.ctx.highlighted_hint().is_some_and(hint_highlighted) {
            CursorIcon::Pointer
        } else if !self.ctx.modifiers().state().shift_key() && self.ctx.mouse_mode() {
            CursorIcon::Default
        } else {
            CursorIcon::Text
        }
    }

    /// Handle automatic scrolling when selecting above/below the pane.
    ///
    /// The position of the mouse is relative to the top of the pane.
    fn update_selection_scrolling(&mut self, mouse_y: i32) {
        let scale_factor = self.ctx.window().scale_factor;
        let size = self.ctx.size_info();
        let window_id = self.ctx.window().id();
        let pane_id = self.ctx.pane_id();
        let scheduler = self.ctx.scheduler_mut();

        // Scale constants by DPI.
        let min_height = (MIN_SELECTION_SCROLLING_HEIGHT * scale_factor) as i32;
        let step = (SELECTION_SCROLLING_STEP * scale_factor) as i32;

        // Compute the height of the scrolling areas.
        let end_top = max(min_height, size.padding_y() as i32);
        let text_area_bottom = size.padding_y() + size.screen_lines() as f32 * size.cell_height();
        let start_bottom = min(size.height() as i32 - min_height, text_area_bottom as i32);

        // Get distance from closest window boundary.
        let delta = if mouse_y < end_top {
            end_top - mouse_y + step
        } else if mouse_y >= start_bottom {
            start_bottom - mouse_y - step
        } else {
            scheduler.unschedule(TimerId::for_pane(Topic::SelectionScrolling, window_id, pane_id));
            return;
        };

        // Scale number of lines scrolled based on distance to boundary.
        let event =
            Event::for_pane(EventType::Scroll(Scroll::Delta(delta / step)), window_id, pane_id);

        // Schedule event.
        let timer_id = TimerId::for_pane(Topic::SelectionScrolling, window_id, pane_id);
        scheduler.unschedule(timer_id);
        scheduler.schedule(event, SELECTION_SCROLLING_INTERVAL, true, timer_id);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    use std::cell::{Cell, RefCell};

    use winit::event::{DeviceId, Event as WinitEvent, WindowEvent};
    use winit::keyboard::Key;
    use winit::window::WindowId;

    use alacritty_terminal::event::Event as TerminalEvent;
    use alacritty_terminal::index::Line;

    use crate::config::Binding;
    use crate::display::hint;
    use crate::layout::Layout;
    use crate::message_bar::{MessageBuffer, MessageType};

    const KEY: Key<&'static str> = Key::Character("0");

    struct MockEventProxy;
    impl EventListener for MockEventProxy {}

    struct ActionContext<'a, T> {
        pub terminal: &'a mut Term<T>,
        pub size_info: &'a SizeInfo,
        pub mouse: &'a mut Mouse,
        pub clipboard: &'a mut Clipboard,
        pub message_buffer: &'a mut MessageBuffer,
        pub modifiers: Modifiers,
        config: &'a UiConfig,
        inline_search_state: &'a mut InlineSearchState,
        pane_id: PaneId,
        pane_ops: Vec<PaneOp>,
        close_window_requests: usize,

        /// Rectangle of the pane inside of its window.
        pane_rect: Rect,

        /// Whether the window has more than one pane.
        is_split: bool,

        /// Layout of the window's panes, if it has more panes than this one.
        layout: Option<Layout>,

        /// Other panes of the layout, which are the ones in the top-left, top-right and
        /// bottom-left corner of the window.
        other_panes: Vec<PaneId>,

        /// Number of times the pane below a pixel was looked up.
        pane_lookups: Cell<usize>,

        /// Hint highlighted by the mouse.
        highlighted_hint: Option<HintMatch>,

        /// Number of hints which were launched.
        launched_hints: usize,

        /// Whether text is selected.
        has_selection: bool,

        /// Number of IME inhibitors which were added.
        ime_inhibitor_sets: usize,

        /// Number of IME inhibitors which were removed.
        ime_inhibitor_resets: usize,

        /// View of the pane, for the tests which require it.
        view: Option<PaneView>,

        /// Mouse cursor set last.
        mouse_cursor: Option<CursorIcon>,

        /// Everything written to the PTY.
        pty_writes: RefCell<Vec<u8>>,

        /// Purpose of the current touch input.
        touch: TouchPurpose,

        /// Clipboards the selection was copied to.
        copied_selections: Vec<ClipboardType>,

        /// Number of requests for stopping the scrolling of a selection.
        selection_scrolling_stops: usize,
    }

    impl<T: EventListener> super::ActionContext<T> for ActionContext<'_, T> {
        fn search_next(
            &mut self,
            _origin: Point,
            _direction: Direction,
            _side: Side,
        ) -> Option<Match> {
            None
        }

        fn search_direction(&self) -> Direction {
            Direction::Right
        }

        fn inline_search_state(&mut self) -> &mut InlineSearchState {
            self.inline_search_state
        }

        fn search_active(&self) -> bool {
            false
        }

        fn terminal(&self) -> &Term<T> {
            self.terminal
        }

        fn terminal_mut(&mut self) -> &mut Term<T> {
            self.terminal
        }

        fn write_to_pty<B: Into<Cow<'static, [u8]>>>(&self, data: B) {
            self.pty_writes.borrow_mut().extend_from_slice(&data.into());
        }

        fn size_info(&self) -> SizeInfo {
            *self.size_info
        }

        fn pane_id(&self) -> PaneId {
            self.pane_id
        }

        fn queue_pane_op(&mut self, op: PaneOp) {
            self.pane_ops.push(op);
        }

        fn close_window(&mut self) {
            self.close_window_requests += 1;
        }

        fn selection_is_empty(&self) -> bool {
            !self.has_selection
        }

        fn clear_selection(&mut self) {
            self.has_selection = false;
        }

        fn highlighted_hint(&self) -> Option<&HintMatch> {
            self.highlighted_hint.as_ref()
        }

        fn trigger_highlighted_hint(&mut self) {
            let hint = self.highlighted_hint.take();
            if let Some(hint) = &hint {
                self.trigger_hint(hint);
            }
            self.highlighted_hint = hint;
        }

        fn trigger_hint(&mut self, _hint: &HintMatch) {
            // Like for the context of a window, nothing is launched while the launcher is
            // blocked.
            if !self.mouse.block_hint_launcher {
                self.launched_hints += 1;
            }
        }

        fn set_ime_inhibitor(&mut self, _inhibitor: ImeInhibitor, inhibit: bool) {
            match inhibit {
                true => self.ime_inhibitor_sets += 1,
                false => self.ime_inhibitor_resets += 1,
            }
        }

        fn scroll(&mut self, scroll: Scroll) {
            self.terminal.scroll_display(scroll);
        }

        fn mouse_mode(&self) -> bool {
            self.terminal.mode().intersects(TermMode::MOUSE_MODE)
        }

        #[inline]
        fn mouse_mut(&mut self) -> &mut Mouse {
            self.mouse
        }

        #[inline]
        fn mouse(&self) -> &Mouse {
            self.mouse
        }

        #[inline]
        fn touch_purpose(&mut self) -> &mut TouchPurpose {
            &mut self.touch
        }

        fn modifiers(&mut self) -> &mut Modifiers {
            &mut self.modifiers
        }

        fn window(&mut self) -> &mut Window {
            unimplemented!();
        }

        fn display(&mut self) -> &mut Display {
            unimplemented!();
        }

        fn view(&mut self) -> &mut PaneView {
            self.view.as_mut().unwrap_or_else(|| unimplemented!())
        }

        fn pane_rect(&self) -> Rect {
            self.pane_rect
        }

        fn is_split(&self) -> bool {
            self.is_split
        }

        fn pane_hit(&self, x: u32, y: u32) -> Option<PaneHit> {
            self.pane_lookups.set(self.pane_lookups.get() + 1);
            self.layout.as_ref()?.hit_test(WINDOW, FRAME, x, y)
        }

        fn set_mouse_cursor(&mut self, cursor: CursorIcon) {
            self.mouse_cursor = Some(cursor);
        }

        fn stop_selection_scrolling(&mut self) {
            self.selection_scrolling_stops += 1;
        }

        fn copy_selection(&mut self, ty: ClipboardType) {
            self.copied_selections.push(ty);
        }

        fn pop_message(&mut self) {
            self.message_buffer.pop();
        }

        fn message(&self) -> Option<&Message> {
            self.message_buffer.message()
        }

        fn config(&self) -> &UiConfig {
            self.config
        }

        fn clipboard_mut(&mut self) -> &mut Clipboard {
            self.clipboard
        }

        #[cfg(target_os = "macos")]
        fn event_loop(&self) -> &ActiveEventLoop {
            unimplemented!();
        }

        fn scheduler_mut(&mut self) -> &mut Scheduler {
            unimplemented!();
        }

        fn semantic_word(&self, _point: Point) -> String {
            unimplemented!();
        }
    }

    macro_rules! test_clickstate {
        {
            name: $name:ident,
            initial_state: $initial_state:expr,
            initial_button: $initial_button:expr,
            input: $input:expr,
            end_state: $end_state:expr,
            input_delay: $input_delay:expr,
        } => {
            #[test]
            fn $name() {
                let mut clipboard = Clipboard::new_nop();
                let cfg = UiConfig::default();
                let size = SizeInfo::new(
                    21.0,
                    51.0,
                    3.0,
                    3.0,
                    0.,
                    0.,
                    false,
                );

                let mut terminal = Term::new(cfg.term_options(), &size, MockEventProxy);

                let mut mouse = Mouse {
                    click_state: $initial_state,
                    last_click_button: $initial_button,
                    last_click_timestamp: Instant::now() - $input_delay,
                    ..Mouse::default()
                };

                let mut inline_search_state = InlineSearchState::default();
                let mut message_buffer = MessageBuffer::default();

                let context = ActionContext {
                    terminal: &mut terminal,
                    mouse: &mut mouse,
                    size_info: &size,
                    clipboard: &mut clipboard,
                    modifiers: Default::default(),
                    message_buffer: &mut message_buffer,
                    inline_search_state: &mut inline_search_state,
                    config: &cfg,
                    pane_id: PaneId::next(),
                    pane_ops: Vec::new(),
                    close_window_requests: 0,
                    pane_rect: Rect::default(),
                    is_split: false,
                    layout: None,
                    other_panes: Vec::new(),
                    pane_lookups: Default::default(),
                    highlighted_hint: None,
                    launched_hints: 0,
                    has_selection: false,
                    ime_inhibitor_sets: 0,
                    ime_inhibitor_resets: 0,
                    view: None,
                    mouse_cursor: None,
                    pty_writes: Default::default(),
                    touch: Default::default(),
                    copied_selections: Vec::new(),
                    selection_scrolling_stops: 0,
                };

                let mut processor = Processor::new(context);

                let event: WinitEvent::<TerminalEvent> = $input;
                if let WinitEvent::WindowEvent {
                    event: WindowEvent::MouseInput {
                        state,
                        button,
                        ..
                    },
                    ..
                } = event
                {
                    processor.mouse_input(state, button);
                };

                assert_eq!(processor.ctx.mouse.click_state, $end_state);
            }
        }
    }

    #[test]
    fn positions_of_pane_filling_window_are_unchanged() {
        let pane = Rect::new(0, 0, 800, 600);

        for (x, y) in [(0, 0), (57, 123), (799, 599), (-10, -20), (900, 700)] {
            assert_eq!(window_to_pane(x, y, pane), (x, y));
        }

        for (x, y) in [(0, 0), (57, 123), (799, 599)] {
            assert_eq!(pane_to_window(x, y, pane), (x, y));
        }
    }

    #[test]
    fn window_positions_are_relative_to_pane() {
        let pane = Rect::new(400, 300, 400, 300);

        assert_eq!(window_to_pane(400, 300, pane), (0, 0));
        assert_eq!(window_to_pane(457, 423, pane), (57, 123));
        assert_eq!(window_to_pane(799, 599, pane), (399, 299));

        // Positions outside of the pane are kept, for scrolling while selecting beyond it.
        assert_eq!(window_to_pane(0, 0, pane), (-400, -300));
        assert_eq!(window_to_pane(390, 280, pane), (-10, -20));
        assert_eq!(window_to_pane(-5, -7, pane), (-405, -307));
        assert_eq!(window_to_pane(900, 700, pane), (500, 400));
    }

    #[test]
    fn pane_positions_are_moved_to_window() {
        let pane = Rect::new(400, 300, 400, 300);

        assert_eq!(pane_to_window(0, 0, pane), (400, 300));
        assert_eq!(pane_to_window(57, 123, pane), (457, 423));
        assert_eq!(pane_to_window(399, 299, pane), (799, 599));
    }

    #[test]
    fn mouse_position_survives_conversion_to_window() {
        let pane = Rect::new(402, 302, 396, 296);

        for (x, y) in [(0, 0), (57, 123), (395, 295)] {
            let (window_x, window_y) = pane_to_window(x, y, pane);
            let mouse = Mouse { x: window_x, y: window_y, ..Mouse::default() };

            assert_eq!(mouse.position(pane), (x, y));
            assert_eq!(
                window_to_pane(window_x as i32, window_y as i32, pane),
                (x as i32, y as i32)
            );
        }
    }

    #[test]
    fn positions_never_overflow() {
        let pane = Rect::new(u32::MAX, u32::MAX, 10, 10);

        assert_eq!(window_to_pane(i32::MIN, i32::MIN, pane), (i32::MIN, i32::MIN));
        assert_eq!(window_to_pane(0, 0, pane), (-i32::MAX, -i32::MAX));
        assert_eq!(pane_to_window(usize::MAX, usize::MAX, pane), (usize::MAX, usize::MAX));
    }

    /// Area covered by the panes of the window.
    const WINDOW: Rect = Rect { x: 0, y: 0, width: 800, height: 600 };

    /// Thickness of the frame around the panes of the window.
    const FRAME: u32 = 2;

    /// Pane in the bottom-right corner of [`WINDOW`], which is split into four panes of the
    /// same size.
    const PANE: Rect = Rect { x: 402, y: 302, width: 396, height: 296 };

    /// Pane in the top-left corner of [`WINDOW`].
    const TOP_LEFT_PANE: Rect = Rect { x: 2, y: 2, width: 396, height: 296 };

    /// Layout of [`WINDOW`] with the supplied pane in its bottom-right corner, and the panes in
    /// its top-left, top-right and bottom-left corner.
    fn window_layout(pane_id: PaneId) -> (Layout, Vec<PaneId>) {
        let [top_left, top_right, bottom_left] = [(); 3].map(|_| PaneId::next());

        let mut layout = Layout::new(top_left);
        layout.split(top_left, top_right, SplitDirection::Right).unwrap();
        layout.split(top_left, bottom_left, SplitDirection::Down).unwrap();
        layout.split(top_right, pane_id, SplitDirection::Down).unwrap();
        assert_eq!(layout.rect(WINDOW, FRAME, pane_id), Some(PANE));
        assert_eq!(layout.rect(WINDOW, FRAME, top_left), Some(TOP_LEFT_PANE));

        (layout, vec![top_left, top_right, bottom_left])
    }

    /// Handle pointer input for the terminal of [`PANE`], which has 39 columns and 14 lines.
    ///
    /// The escape sequences enable modes of the terminal before the input is handled. Returns
    /// the state of the mouse and the mouse cursor afterwards, with everything which was
    /// written to the PTY.
    fn pointer_input(
        is_split: bool,
        modes: &str,
        mut mouse: Mouse,
        input: impl FnOnce(&mut Processor<MockEventProxy, ActionContext<'_, MockEventProxy>>),
    ) -> (Mouse, Option<CursorIcon>, String) {
        let mut clipboard = Clipboard::new_nop();
        let cfg = UiConfig::default();
        let size = SizeInfo::new(PANE.width as f32, PANE.height as f32, 10., 20., 3., 8., false);

        let mut terminal = Term::new(cfg.term_options(), &size, MockEventProxy);
        let mut parser: alacritty_terminal::vte::ansi::Processor =
            alacritty_terminal::vte::ansi::Processor::new();
        parser.advance(&mut terminal, modes.as_bytes());
        terminal.is_focused = true;

        let mut inline_search_state = InlineSearchState::default();
        let mut message_buffer = MessageBuffer::default();

        let pane_id = PaneId::next();
        let (layout, other_panes) = window_layout(pane_id);

        let context = ActionContext {
            terminal: &mut terminal,
            mouse: &mut mouse,
            size_info: &size,
            clipboard: &mut clipboard,
            modifiers: Default::default(),
            message_buffer: &mut message_buffer,
            inline_search_state: &mut inline_search_state,
            config: &cfg,
            pane_id,
            pane_ops: Vec::new(),
            close_window_requests: 0,
            pane_rect: PANE,
            is_split,
            layout: Some(layout),
            other_panes,
            pane_lookups: Default::default(),
            highlighted_hint: None,
            launched_hints: 0,
            has_selection: false,
            ime_inhibitor_sets: 0,
            ime_inhibitor_resets: 0,
            view: None,
            mouse_cursor: None,
            pty_writes: Default::default(),
            touch: Default::default(),
            copied_selections: Vec::new(),
            selection_scrolling_stops: 0,
        };

        let mut processor = Processor::new(context);
        input(&mut processor);

        let mouse_cursor = processor.ctx.mouse_cursor;
        let pty_writes = String::from_utf8(processor.ctx.pty_writes.take()).unwrap();

        (mouse, mouse_cursor, pty_writes)
    }

    /// Escape sequences for reporting all mouse events with their position in decimals.
    const REPORT_MOUSE: &str = "\x1b[?1003h\x1b[?1006h";

    fn position(x: f64, y: f64) -> PhysicalPosition<f64> {
        PhysicalPosition::new(x, y)
    }

    /// Change the modes of a terminal with escape sequences.
    fn set_modes(terminal: &mut Term<MockEventProxy>, modes: &str) {
        let mut parser: alacritty_terminal::vte::ansi::Processor =
            alacritty_terminal::vte::ansi::Processor::new();
        parser.advance(terminal, modes.as_bytes());
    }

    /// Buttons whose next release is ignored, in the order left, middle, right.
    fn ignored_releases(mouse: &Mouse) -> [bool; 3] {
        [mouse.left_release_ignored, mouse.middle_release_ignored, mouse.right_release_ignored]
    }

    #[test]
    fn position_is_only_inside_of_pane_with_its_pixel() {
        assert!(pane_contains(PANE, 402, 302));
        assert!(pane_contains(PANE, 797, 597));
        assert!(pane_contains(PANE, 600, 450));

        // The frame around the pane and all other panes are outside of it.
        assert!(!pane_contains(PANE, 401, 302));
        assert!(!pane_contains(PANE, 402, 301));
        assert!(!pane_contains(PANE, 798, 597));
        assert!(!pane_contains(PANE, 797, 598));
        assert!(!pane_contains(PANE, 100, 100));

        // Positions outside of the window never wrap around.
        assert!(!pane_contains(PANE, -1, 302));
        assert!(!pane_contains(PANE, 402, -1));
        assert!(!pane_contains(Rect::new(0, 0, 800, 600), -1, -1));
        assert!(!pane_contains(Rect::new(0, 0, u32::MAX, u32::MAX), i32::MIN, i32::MIN));
        assert!(pane_contains(Rect::new(0, 0, u32::MAX, u32::MAX), i32::MAX, i32::MAX));
    }

    #[test]
    fn motion_is_relative_to_pane() {
        let (mouse, mouse_cursor, _) = pointer_input(false, "", Mouse::default(), |processor| {
            processor.mouse_moved(position(457., 423.));
        });

        // The position is kept in the pixels of the window.
        assert_eq!((mouse.x, mouse.y), (457, 423));
        assert_eq!(mouse.position(PANE), (55, 121));
        assert!(mouse.inside_text_area);
        assert_eq!(mouse_cursor, Some(CursorIcon::Text));

        // The cell is the one below the pointer inside of the pane, not inside of the window.
        let size = SizeInfo::new(396., 296., 10., 20., 3., 8., false);
        assert_eq!(mouse.point(&size, PANE, 0), Point::new(Line(5), Column(5)));
    }

    #[test]
    fn motion_is_reported_with_cell_of_pane() {
        let (_, _, pty_writes) = pointer_input(true, REPORT_MOUSE, Mouse::default(), |processor| {
            processor.mouse_moved(position(457., 423.));
        });

        assert_eq!(pty_writes, "\x1b[<35;6;6M");
    }

    #[test]
    fn motion_outside_of_pane_is_ignored_in_split_window() {
        let (mouse, mouse_cursor, pty_writes) =
            pointer_input(true, REPORT_MOUSE, Mouse::default(), |processor| {
                processor.mouse_moved(position(457., 423.));
                processor.ctx.pty_writes.borrow_mut().clear();

                // Another pane, the frame around the pane and the outside of the window.
                processor.mouse_moved(position(100., 100.));
                processor.mouse_moved(position(401., 423.));
                processor.mouse_moved(position(457., 598.));
                processor.mouse_moved(position(-20., 900.));
            });

        // The terminal neither sees the motion, nor does it keep the pointer.
        assert_eq!(pty_writes, "");
        assert_eq!((mouse.x, mouse.y), (457, 423));
        assert!(!mouse.inside_text_area);
        assert!(mouse.hint_highlight_dirty);
        assert_eq!(mouse_cursor, Some(CursorIcon::Default));
        assert_eq!(mouse.pointer, Some((-20, 900)));
    }

    #[test]
    fn motion_returning_to_pane_is_handled_again() {
        let (mouse, mouse_cursor, pty_writes) =
            pointer_input(true, REPORT_MOUSE, Mouse::default(), |processor| {
                processor.mouse_moved(position(457., 423.));
                processor.mouse_moved(position(100., 100.));
                processor.ctx.pty_writes.borrow_mut().clear();

                // The pointer returns to the cell it has left the pane from.
                processor.mouse_moved(position(457., 423.));
            });

        assert!(mouse.inside_text_area);
        assert_eq!(mouse_cursor, Some(CursorIcon::Default));
        assert_eq!(pty_writes, "");

        // Without mouse reporting, the mouse cursor of the terminal is restored.
        let (_, mouse_cursor, _) = pointer_input(true, "", Mouse::default(), |processor| {
            processor.mouse_moved(position(457., 423.));
            processor.mouse_moved(position(100., 100.));
            assert_eq!(processor.ctx.mouse_cursor, Some(CursorIcon::Default));

            processor.mouse_moved(position(457., 423.));
        });
        assert_eq!(mouse_cursor, Some(CursorIcon::Text));

        // This is also the case for the padding of the pane, which is outside of its text area.
        let (mouse, mouse_cursor, _) = pointer_input(true, "", Mouse::default(), |processor| {
            processor.mouse_moved(position(403., 423.));
            processor.mouse_moved(position(100., 100.));
            assert_eq!(processor.ctx.mouse_cursor, Some(CursorIcon::Default));

            processor.mouse_moved(position(403., 423.));
        });
        assert!(!mouse.inside_text_area);
        assert_eq!(mouse_cursor, Some(CursorIcon::Text));
    }

    #[test]
    fn motion_outside_of_pane_is_clamped_in_window_without_splits() {
        let (mouse, _, pty_writes) =
            pointer_input(false, REPORT_MOUSE, Mouse::default(), |processor| {
                processor.mouse_moved(position(457., 423.));
                processor.ctx.pty_writes.borrow_mut().clear();

                processor.mouse_moved(position(100., 100.));
            });

        // This is the behavior of a window without panes, which must not change.
        assert_eq!((mouse.x, mouse.y), (402, 302));
        assert_eq!(pty_writes, "\x1b[<35;1;1M");
    }

    #[test]
    fn drag_outside_of_pane_is_clamped_to_its_grid() {
        let (mouse, _, pty_writes) =
            pointer_input(true, REPORT_MOUSE, Mouse::default(), |processor| {
                processor.mouse_moved(position(457., 423.));
                processor.mouse_input(ElementState::Pressed, MouseButton::Left);
                processor.ctx.pty_writes.borrow_mut().clear();

                // Drag across another pane and beyond the window.
                processor.mouse_moved(position(100., 100.));
                processor.mouse_moved(position(5000., 5000.));
                processor.mouse_moved(position(-5000., -5000.));
            });

        // No position outside of the grid is ever reported.
        assert_eq!(pty_writes, "\x1b[<32;1;1M\x1b[<32;39;14M\x1b[<32;1;1M");
        assert_eq!((mouse.x, mouse.y), (402, 302));
        assert_eq!(mouse.left_button_state, ElementState::Pressed);
    }

    #[test]
    fn drag_ends_outside_of_pane() {
        let (mouse, mouse_cursor, pty_writes) =
            pointer_input(true, REPORT_MOUSE, Mouse::default(), |processor| {
                processor.mouse_moved(position(457., 423.));
                processor.mouse_input(ElementState::Pressed, MouseButton::Left);
                processor.mouse_input(ElementState::Pressed, MouseButton::Right);
                processor.mouse_moved(position(100., 100.));
                processor.ctx.pty_writes.borrow_mut().clear();

                // The position a drag is clamped to is inside of the text area of panes without
                // padding, which have no room left next to their last column.
                processor.ctx.mouse.inside_text_area = true;
                processor.ctx.mouse.hint_highlight_dirty = false;

                // The pane keeps the pointer for as long as any button is held.
                processor.mouse_input(ElementState::Released, MouseButton::Right);
                assert!(processor.ctx.mouse.inside_text_area);
                assert!(!processor.ctx.mouse.hint_highlight_dirty);
                processor.ctx.pty_writes.borrow_mut().clear();

                processor.mouse_input(ElementState::Released, MouseButton::Left);

                // The pointer is above another pane, so no hint of this one stays highlighted.
                assert!(!processor.ctx.mouse.inside_text_area);
                assert!(processor.ctx.mouse.hint_highlight_dirty);

                // Motion without a button is ignored again.
                processor.mouse_moved(position(120., 120.));
                processor.mouse_moved(position(5000., 5000.));
            });

        assert_eq!(pty_writes, "\x1b[<0;1;1m");
        assert_eq!(mouse.left_button_state, ElementState::Released);
        assert_eq!((mouse.x, mouse.y), (402, 302));
        assert!(!mouse.inside_text_area);
        assert_eq!(mouse_cursor, Some(CursorIcon::Default));
    }

    #[test]
    fn buttons_outside_of_pane_are_ignored_in_split_window() {
        for modes in ["", REPORT_MOUSE] {
            let (mouse, _, pty_writes) =
                pointer_input(true, modes, Mouse::default(), |processor| {
                    processor.mouse_moved(position(100., 100.));

                    for button in [MouseButton::Left, MouseButton::Middle, MouseButton::Right] {
                        processor.mouse_input(ElementState::Pressed, button);
                        processor.mouse_input(ElementState::Released, button);
                    }
                });

            // Neither is anything reported, nor a click or selection started, even for the
            // left button which requests the focus for the other pane.
            assert_eq!(pty_writes, "");
            assert_eq!(mouse.left_button_state, ElementState::Released);
            assert_eq!(mouse.middle_button_state, ElementState::Released);
            assert_eq!(mouse.right_button_state, ElementState::Released);
            assert_eq!(mouse.click_state, ClickState::None);
        }

        // The position of the pointer is unknown until it has moved.
        let (mouse, _, pty_writes) =
            pointer_input(true, REPORT_MOUSE, Mouse::default(), |processor| {
                processor.mouse_input(ElementState::Pressed, MouseButton::Left);
            });
        assert_eq!(pty_writes, "");
        assert_eq!(mouse.left_button_state, ElementState::Released);
    }

    #[test]
    fn release_of_ignored_press_is_ignored_inside_of_pane() {
        // The left button is pressed above the frame of the pane, while all other buttons are
        // ignored above another pane as well.
        let presses = [
            (MouseButton::Left, 400., 450.),
            (MouseButton::Middle, 100., 100.),
            (MouseButton::Right, 100., 100.),
        ];

        // A release in selection mode would finish the selection and launch hints.
        for modes in [REPORT_MOUSE, ""] {
            for (button, x, y) in presses {
                let (mouse, _, pty_writes) =
                    pointer_input(true, modes, Mouse::default(), |processor| {
                        processor.mouse_moved(position(x, y));
                        processor.mouse_input(ElementState::Pressed, button);
                        assert_eq!(processor.ctx.pane_ops, []);

                        processor.mouse_moved(position(457., 423.));
                        processor.ctx.pty_writes.borrow_mut().clear();
                        processor.mouse_input(ElementState::Released, button);

                        assert_eq!(processor.ctx.copied_selections, []);
                        assert_eq!(processor.ctx.selection_scrolling_stops, 0);
                    });

                // The application has never seen the press, so it must not see its release.
                assert_eq!(pty_writes, "", "{button:?}");
                assert_eq!(mouse.left_button_state, ElementState::Released);
                assert_eq!(mouse.middle_button_state, ElementState::Released);
                assert_eq!(mouse.right_button_state, ElementState::Released);
            }
        }

        // All buttons are handled by the pane of a window which isn't split, like in a window
        // without panes.
        let (_, _, pty_writes) =
            pointer_input(false, REPORT_MOUSE, Mouse::default(), |processor| {
                processor.mouse_input(ElementState::Released, MouseButton::Left);
            });
        assert_eq!(pty_writes, "\x1b[<0;1;1m");
    }

    #[test]
    fn buttons_without_tracked_state_are_handled_inside_of_pane() {
        let (_, _, pty_writes) = pointer_input(true, REPORT_MOUSE, Mouse::default(), |processor| {
            processor.mouse_moved(position(457., 423.));
            processor.ctx.pty_writes.borrow_mut().clear();

            // Neither is reported, but both reach the terminal for its mouse bindings.
            processor.mouse_input(ElementState::Pressed, MouseButton::Back);
            processor.mouse_input(ElementState::Released, MouseButton::Back);
        });
        assert_eq!(pty_writes, "");

        let (mouse, ..) = pointer_input(true, "", Mouse::default(), |processor| {
            processor.mouse_moved(position(457., 423.));
            processor.mouse_input(ElementState::Pressed, MouseButton::Back);
        });
        assert_eq!(mouse.click_state, ClickState::Click);

        let (mouse, ..) = pointer_input(true, "", Mouse::default(), |processor| {
            processor.mouse_moved(position(100., 100.));
            processor.mouse_input(ElementState::Pressed, MouseButton::Back);
        });
        assert_eq!(mouse.click_state, ClickState::None);
    }

    #[test]
    fn held_buttons_are_released_for_application_exactly_once() {
        let (mouse, _, pty_writes) =
            pointer_input(true, REPORT_MOUSE, Mouse::default(), |processor| {
                processor.mouse_moved(position(457., 423.));
                processor.mouse_input(ElementState::Pressed, MouseButton::Left);
                processor.mouse_input(ElementState::Pressed, MouseButton::Right);
                processor.ctx.pty_writes.borrow_mut().clear();

                processor.release_mouse_buttons(true);
                processor.release_mouse_buttons(true);

                // The releases of the user arrive later, with the pointer above the pane or
                // anywhere else.
                processor.mouse_input(ElementState::Released, MouseButton::Left);
                processor.mouse_moved(position(100., 100.));
                processor.mouse_input(ElementState::Released, MouseButton::Right);

                // Nothing is selected while the application handles the mouse.
                assert_eq!(processor.ctx.copied_selections, []);
            });

        // Every button is released at the cell it was pressed at.
        assert_eq!(pty_writes, "\x1b[<0;6;6m\x1b[<2;6;6m");
        assert_eq!(mouse.left_button_state, ElementState::Released);
        assert_eq!(mouse.right_button_state, ElementState::Released);

        // A release the user didn't make must never launch a hint.
        assert!(mouse.block_hint_launcher);
    }

    #[test]
    fn held_buttons_are_released_for_application_with_shift_of_key_binding() {
        let (mouse, _, pty_writes) =
            pointer_input(true, REPORT_MOUSE, Mouse::default(), |processor| {
                processor.mouse_moved(position(457., 423.));
                processor.mouse_input(ElementState::Pressed, MouseButton::Middle);
                processor.ctx.pty_writes.borrow_mut().clear();

                // The buttons are released by key bindings, most of which require Shift.
                processor.ctx.modifiers = ModifiersState::SHIFT.into();
                processor.release_mouse_buttons(false);
            });

        assert_eq!(pty_writes, "\x1b[<5;6;6m");
        assert_eq!(mouse.middle_button_state, ElementState::Released);
    }

    #[test]
    fn held_buttons_are_released_for_selection() {
        // The selection is only copied by releases the user has asked for.
        for copy_selection in [true, false] {
            let (mouse, _, pty_writes) = pointer_input(true, "", Mouse::default(), |processor| {
                processor.mouse_moved(position(457., 423.));
                processor.mouse_input(ElementState::Pressed, MouseButton::Left);
                processor.mouse_input(ElementState::Pressed, MouseButton::Right);

                processor.release_mouse_buttons(copy_selection);

                // The viewport isn't scrolled for a drag which has ended.
                assert_eq!(processor.ctx.selection_scrolling_stops, 1);

                let copied: &[ClipboardType] =
                    if copy_selection { &[ClipboardType::Selection] } else { &[] };
                assert_eq!(processor.ctx.copied_selections, copied);
            });

            assert_eq!(pty_writes, "");
            assert_eq!(mouse.left_button_state, ElementState::Released);
            assert_eq!(mouse.right_button_state, ElementState::Released);
            assert!(mouse.block_hint_launcher);
        }

        // The middle button never selects anything.
        pointer_input(true, "", Mouse::default(), |processor| {
            processor.mouse_moved(position(457., 423.));
            processor.mouse_input(ElementState::Pressed, MouseButton::Middle);

            processor.release_mouse_buttons(true);

            assert_eq!(processor.ctx.mouse.middle_button_state, ElementState::Released);
            assert_eq!(processor.ctx.copied_selections, []);
        });
    }

    #[test]
    fn held_buttons_of_unreported_press_are_released_without_report() {
        // The selection is only copied by releases the user has asked for.
        for copy_selection in [true, false] {
            let (mouse, _, pty_writes) =
                pointer_input(true, REPORT_MOUSE, Mouse::default(), |processor| {
                    processor.mouse_moved(position(457., 423.));
                    processor.ctx.pty_writes.borrow_mut().clear();

                    // Shift selects text instead of reporting the button to the application.
                    processor.ctx.modifiers = ModifiersState::SHIFT.into();
                    processor.mouse_input(ElementState::Pressed, MouseButton::Left);

                    processor.release_mouse_buttons(copy_selection);

                    let copied: &[ClipboardType] =
                        if copy_selection { &[ClipboardType::Selection] } else { &[] };
                    assert_eq!(processor.ctx.copied_selections, copied);
                });

            // The application has never seen the press, so it must not see its release.
            assert_eq!(pty_writes, "");
            assert_eq!(mouse.left_button_state, ElementState::Released);
        }
    }

    #[test]
    fn held_buttons_are_released_like_their_press_after_change_of_mouse_mode() {
        // The application starts tracking the mouse while text is selected with a drag.
        let (_, _, pty_writes) = pointer_input(true, "", Mouse::default(), |processor| {
            processor.mouse_moved(position(457., 423.));
            processor.mouse_input(ElementState::Pressed, MouseButton::Left);
            set_modes(processor.ctx.terminal, REPORT_MOUSE);

            processor.release_mouse_buttons(true);

            assert_eq!(processor.ctx.copied_selections, [ClipboardType::Selection]);
        });
        assert_eq!(pty_writes, "");

        // The application stops tracking the mouse after the press was reported to it, which
        // is handled like the release of the user.
        let (_, _, pty_writes) = pointer_input(true, REPORT_MOUSE, Mouse::default(), |processor| {
            processor.mouse_moved(position(457., 423.));
            processor.mouse_input(ElementState::Pressed, MouseButton::Left);
            processor.ctx.pty_writes.borrow_mut().clear();
            set_modes(processor.ctx.terminal, "\x1b[?1003l");

            processor.release_mouse_buttons(true);

            assert_eq!(processor.ctx.copied_selections, [ClipboardType::Selection]);
        });
        assert_eq!(pty_writes, "");
    }

    #[test]
    fn release_of_user_is_ignored_once_released_for_application() {
        // The window isn't split anymore once the release of the user arrives, like after the
        // exit of the only other pane.
        for is_split in [false, true] {
            let (mouse, _, pty_writes) =
                pointer_input(is_split, REPORT_MOUSE, Mouse::default(), |processor| {
                    processor.mouse_moved(position(457., 423.));
                    processor.ctx.pty_writes.borrow_mut().clear();
                    processor.mouse_input(ElementState::Pressed, MouseButton::Left);

                    processor.release_mouse_buttons(false);
                    assert_eq!(ignored_releases(processor.ctx.mouse), [true, false, false]);

                    processor.mouse_input(ElementState::Released, MouseButton::Left);
                });

            // The application sees exactly one release of the button it has seen the press of.
            assert_eq!(pty_writes, "\x1b[<0;6;6M\x1b[<0;6;6m", "split: {is_split}");
            assert_eq!(mouse.left_button_state, ElementState::Released);
            assert_eq!(ignored_releases(&mouse), [false; 3]);
        }
    }

    #[test]
    fn release_of_user_is_ignored_once_released_for_selection() {
        for button in [MouseButton::Left, MouseButton::Right] {
            pointer_input(false, "", Mouse::default(), |processor| {
                processor.mouse_moved(position(457., 423.));
                processor.mouse_input(ElementState::Pressed, button);

                // The drag is ended without the user asking for it, like by the exit of the
                // only other pane.
                processor.release_mouse_buttons(false);

                // Handling the release of the user would copy the selection and launch the
                // hint below the mouse, neither of which the test's context has an
                // implementation for.
                processor.mouse_input(ElementState::Released, button);

                assert_eq!(processor.ctx.copied_selections, []);
                assert_eq!(processor.ctx.selection_scrolling_stops, 1);
                assert_eq!(ignored_releases(processor.ctx.mouse), [false; 3]);
            });
        }
    }

    #[test]
    fn release_of_user_is_ignored_by_pane_filling_window_afterwards() {
        for modes in [REPORT_MOUSE, ""] {
            // The button is held above a pane which is closed, or whose shell exits.
            let (mut mouse, ..) =
                pointer_input(true, REPORT_MOUSE, Mouse::default(), |processor| {
                    processor.mouse_moved(position(457., 423.));
                    processor.mouse_input(ElementState::Pressed, MouseButton::Left);

                    processor.release_mouse_buttons(false);
                });

            // The only other pane of the window becomes the active one.
            mouse.reset_grid_state();

            let (mouse, _, pty_writes) = pointer_input(false, modes, mouse, |processor| {
                processor.sync_pointer();

                processor.mouse_input(ElementState::Released, MouseButton::Left);

                assert_eq!(processor.ctx.copied_selections, []);
            });

            // Neither does its application see the release of a press it has never seen, nor
            // is its selection copied.
            assert_eq!(pty_writes, "");
            assert_eq!(ignored_releases(&mouse), [false; 3]);
        }
    }

    #[test]
    fn press_after_ignored_release_is_handled_again() {
        // The button was let go outside of the window, so its release has never arrived.
        for is_split in [false, true] {
            let mouse = Mouse { left_release_ignored: true, ..Mouse::default() };

            let (mouse, _, pty_writes) =
                pointer_input(is_split, REPORT_MOUSE, mouse, |processor| {
                    processor.mouse_moved(position(457., 423.));
                    processor.ctx.pty_writes.borrow_mut().clear();

                    processor.mouse_input(ElementState::Pressed, MouseButton::Left);
                    assert_eq!(ignored_releases(processor.ctx.mouse), [false; 3]);

                    processor.mouse_input(ElementState::Released, MouseButton::Left);
                });

            assert_eq!(pty_writes, "\x1b[<0;6;6M\x1b[<0;6;6m", "split: {is_split}");
            assert_eq!(mouse.left_button_state, ElementState::Released);
            assert_eq!(ignored_releases(&mouse), [false; 3]);
        }

        // A press which isn't meant for any pane starts over as well, with the release which
        // is ignored being its own.
        let mouse = Mouse { left_release_ignored: true, ..Mouse::default() };
        let (mouse, _, pty_writes) = pointer_input(true, REPORT_MOUSE, mouse, |processor| {
            processor.mouse_moved(position(400., 450.));
            processor.mouse_input(ElementState::Pressed, MouseButton::Left);
            assert_eq!(ignored_releases(processor.ctx.mouse), [true, false, false]);

            processor.mouse_input(ElementState::Released, MouseButton::Left);
        });
        assert_eq!(pty_writes, "");
        assert_eq!(mouse.left_button_state, ElementState::Released);
        assert_eq!(ignored_releases(&mouse), [false; 3]);
    }

    #[test]
    fn release_of_ignored_press_is_ignored_once_window_is_not_split() {
        // The left button is pressed above the frame of the pane, while all other buttons are
        // ignored above another pane as well.
        let presses = [
            (MouseButton::Left, 400., 450.),
            (MouseButton::Middle, 100., 100.),
            (MouseButton::Right, 100., 100.),
        ];

        for modes in [REPORT_MOUSE, ""] {
            for (button, x, y) in presses {
                let (mut mouse, _, pty_writes) =
                    pointer_input(true, modes, Mouse::default(), |processor| {
                        processor.mouse_moved(position(x, y));
                        processor.mouse_input(ElementState::Pressed, button);
                        assert_eq!(processor.ctx.pane_ops, []);
                    });
                assert_eq!(pty_writes, "");

                // The only other pane of the window is closed or its shell exits, so the pane
                // fills the window again.
                mouse.reset_grid_state();

                let (mouse, _, pty_writes) = pointer_input(false, modes, mouse, |processor| {
                    processor.sync_pointer();

                    // Handling the release would copy the selection and launch the hint below
                    // the mouse, neither of which the test's context has an implementation
                    // for.
                    processor.mouse_input(ElementState::Released, button);

                    assert_eq!(processor.ctx.copied_selections, []);
                });

                // The application has never seen the press, so it must not see its release.
                assert_eq!(pty_writes, "", "{button:?}");
                assert_eq!(ignored_releases(&mouse), [false; 3], "{button:?}");
            }
        }
    }

    #[test]
    fn release_without_press_is_ignored_in_split_window() {
        // The press was never received by the window, so no pane has seen it.
        for modes in [REPORT_MOUSE, ""] {
            let (mouse, _, pty_writes) =
                pointer_input(true, modes, Mouse::default(), |processor| {
                    processor.mouse_moved(position(457., 423.));
                    processor.ctx.pty_writes.borrow_mut().clear();

                    processor.mouse_input(ElementState::Released, MouseButton::Left);

                    assert_eq!(processor.ctx.copied_selections, []);
                });

            assert_eq!(pty_writes, "");
            assert_eq!(mouse.left_button_state, ElementState::Released);
            assert_eq!(ignored_releases(&mouse), [false; 3]);
        }
    }

    #[test]
    fn buttons_inside_of_pane_are_handled_after_ignored_press() {
        let (mouse, _, pty_writes) =
            pointer_input(true, REPORT_MOUSE, Mouse::default(), |processor| {
                // The window is still split once the button is released, which was pressed
                // above the frame of the pane.
                processor.mouse_moved(position(400., 450.));
                processor.mouse_input(ElementState::Pressed, MouseButton::Left);
                assert_eq!(ignored_releases(processor.ctx.mouse), [true, false, false]);
                processor.mouse_input(ElementState::Released, MouseButton::Left);
                assert_eq!(ignored_releases(processor.ctx.mouse), [false; 3]);

                processor.mouse_moved(position(457., 423.));
                processor.ctx.pty_writes.borrow_mut().clear();

                // The next click inside of the pane is handled right away.
                processor.mouse_input(ElementState::Pressed, MouseButton::Left);
                assert_eq!(ignored_releases(processor.ctx.mouse), [false; 3]);
                processor.mouse_input(ElementState::Released, MouseButton::Left);
            });

        assert_eq!(pty_writes, "\x1b[<0;6;6M\x1b[<0;6;6m");
        assert_eq!(mouse.left_button_state, ElementState::Released);
        assert_eq!(ignored_releases(&mouse), [false; 3]);
    }

    #[test]
    fn ignored_presses_of_buttons_are_independent() {
        let (mouse, _, pty_writes) =
            pointer_input(true, REPORT_MOUSE, Mouse::default(), |processor| {
                processor.mouse_moved(position(400., 450.));
                processor.mouse_input(ElementState::Pressed, MouseButton::Left);

                // Another button is pressed and released inside of the pane, while the first
                // one is still held.
                processor.mouse_moved(position(457., 423.));
                processor.ctx.pty_writes.borrow_mut().clear();
                processor.mouse_input(ElementState::Pressed, MouseButton::Right);
                processor.mouse_input(ElementState::Released, MouseButton::Right);
                assert_eq!(ignored_releases(processor.ctx.mouse), [true, false, false]);

                processor.mouse_input(ElementState::Released, MouseButton::Left);
            });
        assert_eq!(pty_writes, "\x1b[<2;6;6M\x1b[<2;6;6m");
        assert_eq!(ignored_releases(&mouse), [false; 3]);

        // Only the release of the button with the ignored press is ignored.
        let (mouse, ..) = pointer_input(true, REPORT_MOUSE, Mouse::default(), |processor| {
            processor.mouse_moved(position(457., 423.));
            processor.mouse_input(ElementState::Pressed, MouseButton::Left);

            processor.mouse_moved(position(100., 100.));
            processor.mouse_input(ElementState::Pressed, MouseButton::Right);
            processor.mouse_input(ElementState::Pressed, MouseButton::Back);
        });
        assert_eq!(ignored_releases(&mouse), [false, false, true]);
        assert_eq!(mouse.left_button_state, ElementState::Pressed);
    }

    #[test]
    fn ignored_releases_of_buttons_are_independent() {
        let (mouse, _, pty_writes) =
            pointer_input(false, REPORT_MOUSE, Mouse::default(), |processor| {
                processor.mouse_moved(position(457., 423.));
                processor.mouse_input(ElementState::Pressed, MouseButton::Left);
                processor.release_mouse_buttons(false);
                processor.ctx.pty_writes.borrow_mut().clear();

                // Another button is pressed and released while the first one is still held.
                processor.mouse_input(ElementState::Pressed, MouseButton::Right);
                processor.mouse_input(ElementState::Released, MouseButton::Right);
                assert_eq!(ignored_releases(processor.ctx.mouse), [true, false, false]);

                processor.mouse_input(ElementState::Released, MouseButton::Left);
            });
        assert_eq!(pty_writes, "\x1b[<2;6;6M\x1b[<2;6;6m");
        assert_eq!(ignored_releases(&mouse), [false; 3]);

        // Only the releases of the buttons which were held are ignored.
        let (mouse, ..) = pointer_input(true, REPORT_MOUSE, Mouse::default(), |processor| {
            processor.mouse_moved(position(457., 423.));
            processor.mouse_input(ElementState::Pressed, MouseButton::Middle);
            processor.mouse_input(ElementState::Pressed, MouseButton::Right);

            processor.release_mouse_buttons(false);
        });
        assert_eq!(ignored_releases(&mouse), [false, true, true]);
    }

    #[test]
    fn buttons_of_window_without_splits_are_never_ignored() {
        let (mouse, _, pty_writes) =
            pointer_input(false, REPORT_MOUSE, Mouse::default(), |processor| {
                for button in [MouseButton::Left, MouseButton::Middle, MouseButton::Right] {
                    processor.mouse_input(ElementState::Pressed, button);
                    processor.mouse_input(ElementState::Released, button);

                    // Even the release of a button without a press is handled.
                    processor.mouse_input(ElementState::Released, button);
                }
            });

        // This is the behavior of a window without panes, which must not change.
        let expected = "\x1b[<0;1;1M\x1b[<0;1;1m\x1b[<0;1;1m\x1b[<1;1;1M\x1b[<1;1;1m\x1b[<1;1;1m\
                        \x1b[<2;1;1M\x1b[<2;1;1m\x1b[<2;1;1m";
        assert_eq!(pty_writes, expected);
        assert_eq!(ignored_releases(&mouse), [false; 3]);
    }

    /// Handle the input of the pane in the top-left corner of the window instead.
    fn use_top_left_pane(
        processor: &mut Processor<MockEventProxy, ActionContext<'_, MockEventProxy>>,
    ) -> PaneId {
        let bottom_right = processor.ctx.pane_id;
        processor.ctx.pane_id = mem::replace(&mut processor.ctx.other_panes[0], bottom_right);
        processor.ctx.pane_rect = TOP_LEFT_PANE;

        bottom_right
    }

    #[test]
    fn left_press_above_other_pane_requests_focus_with_press() {
        // Positions above the content of the panes in the top-left, top-right and bottom-left
        // corner of the window.
        let positions = [(100., 100.), (2., 2.), (397., 297.), (600., 100.), (100., 450.)];
        let owners = [0, 0, 0, 1, 2];

        // An application tracking the mouse can't keep the focus.
        for modes in ["", REPORT_MOUSE] {
            for ((x, y), owner) in positions.into_iter().zip(owners) {
                let (mouse, mouse_cursor, pty_writes) =
                    pointer_input(true, modes, Mouse::default(), |processor| {
                        processor.mouse_moved(position(x, y));
                        processor.mouse_input(ElementState::Pressed, MouseButton::Left);

                        let pane_id = processor.ctx.other_panes[owner];
                        let focus = PaneOp::Focus { pane_id, deliver_press: true };
                        assert_eq!(processor.ctx.pane_ops, [focus], "{x}x{y}");
                        assert_eq!(processor.ctx.pane_lookups.get(), 1);

                        assert_eq!(processor.ctx.copied_selections, []);
                        assert_eq!(processor.ctx.selection_scrolling_stops, 0);
                    });

                // The pane sees nothing of the press, which is handled by the other pane.
                assert_eq!(pty_writes, "");
                assert_eq!(mouse.left_button_state, ElementState::Released);
                assert_eq!(mouse.click_state, ClickState::None);
                assert_eq!(mouse_cursor, None);

                // The release is handled by the other pane as well.
                assert_eq!(ignored_releases(&mouse), [false; 3]);
            }
        }
    }

    #[test]
    fn left_press_above_frame_of_other_pane_requests_focus_without_press() {
        // Positions above the frames of the panes in the top-left, top-right and bottom-left
        // corner of the window.
        let positions = [(0., 0.), (398., 100.), (100., 299.), (400., 100.), (100., 300.)];
        let owners = [0, 0, 0, 1, 2];

        for modes in ["", REPORT_MOUSE] {
            for ((x, y), owner) in positions.into_iter().zip(owners) {
                let (mouse, _, pty_writes) =
                    pointer_input(true, modes, Mouse::default(), |processor| {
                        processor.mouse_moved(position(x, y));
                        processor.mouse_input(ElementState::Pressed, MouseButton::Left);

                        let pane_id = processor.ctx.other_panes[owner];
                        let focus = PaneOp::Focus { pane_id, deliver_press: false };
                        assert_eq!(processor.ctx.pane_ops, [focus], "{x}x{y}");

                        // No pane handles the press, so none handles its release either.
                        assert_eq!(ignored_releases(processor.ctx.mouse), [true, false, false]);

                        processor.mouse_moved(position(457., 423.));
                        processor.ctx.pty_writes.borrow_mut().clear();
                        processor.mouse_input(ElementState::Released, MouseButton::Left);

                        assert_eq!(processor.ctx.pane_ops.len(), 1);
                        assert_eq!(processor.ctx.copied_selections, []);
                    });

                assert_eq!(pty_writes, "");
                assert_eq!(mouse.left_button_state, ElementState::Released);
                assert_eq!(mouse.click_state, ClickState::None);
                assert_eq!(ignored_releases(&mouse), [false; 3]);
            }
        }
    }

    #[test]
    fn left_press_above_frame_of_pane_requests_nothing() {
        for (x, y) in [(400., 450.), (401., 301.), (600., 300.), (798., 450.), (799., 599.)] {
            let (mouse, _, pty_writes) =
                pointer_input(true, REPORT_MOUSE, Mouse::default(), |processor| {
                    processor.mouse_moved(position(x, y));
                    processor.mouse_input(ElementState::Pressed, MouseButton::Left);

                    // The pane is the active one already.
                    assert_eq!(processor.ctx.pane_ops, [], "{x}x{y}");
                    assert_eq!(ignored_releases(processor.ctx.mouse), [true, false, false]);

                    processor.mouse_input(ElementState::Released, MouseButton::Left);
                });

            assert_eq!(pty_writes, "");
            assert_eq!(mouse.left_button_state, ElementState::Released);
            assert_eq!(ignored_releases(&mouse), [false; 3]);
        }
    }

    #[test]
    fn left_press_without_pane_below_pointer_requests_nothing() {
        // The position of the pointer is unknown until it has moved.
        let (mouse, _, pty_writes) =
            pointer_input(true, REPORT_MOUSE, Mouse::default(), |processor| {
                processor.mouse_input(ElementState::Pressed, MouseButton::Left);

                assert_eq!(processor.ctx.pane_ops, []);
                assert_eq!(processor.ctx.pane_lookups.get(), 0);
            });
        assert_eq!(pty_writes, "");
        assert_eq!(ignored_releases(&mouse), [true, false, false]);

        // The pointer is outside of the window, which only happens while a button is held.
        for (x, y) in [(-5., 100.), (100., -5.), (800., 100.), (100., 600.), (-1., -1.)] {
            let (mouse, _, pty_writes) =
                pointer_input(true, REPORT_MOUSE, Mouse::default(), |processor| {
                    processor.mouse_moved(position(x, y));
                    processor.mouse_input(ElementState::Pressed, MouseButton::Left);

                    assert_eq!(processor.ctx.pane_ops, [], "{x}x{y}");
                });
            assert_eq!(pty_writes, "");
            assert_eq!(ignored_releases(&mouse), [true, false, false]);
        }
    }

    #[test]
    fn only_left_button_requests_focus() {
        let buttons = [
            MouseButton::Middle,
            MouseButton::Right,
            MouseButton::Back,
            MouseButton::Forward,
            MouseButton::Other(7),
        ];

        // Positions above the content and the frame of another pane.
        for (x, y) in [(100., 100.), (398., 100.)] {
            for button in buttons {
                let (mouse, _, pty_writes) =
                    pointer_input(true, REPORT_MOUSE, Mouse::default(), |processor| {
                        processor.mouse_moved(position(x, y));
                        processor.mouse_input(ElementState::Pressed, button);

                        assert_eq!(processor.ctx.pane_ops, [], "{button:?}");
                        assert_eq!(processor.ctx.pane_lookups.get(), 0, "{button:?}");

                        // The release of the tracked buttons is ignored like their press.
                        let ignored =
                            [false, button == MouseButton::Middle, button == MouseButton::Right];
                        assert_eq!(ignored_releases(processor.ctx.mouse), ignored);

                        processor.mouse_input(ElementState::Released, button);
                        assert_eq!(processor.ctx.pane_ops, [], "{button:?}");
                    });

                assert_eq!(pty_writes, "", "{button:?}");
                assert_eq!(ignored_releases(&mouse), [false; 3]);
            }
        }
    }

    #[test]
    fn press_above_pane_requests_nothing() {
        let (_, _, pty_writes) = pointer_input(true, REPORT_MOUSE, Mouse::default(), |processor| {
            processor.mouse_moved(position(457., 423.));
            processor.ctx.pty_writes.borrow_mut().clear();

            processor.mouse_input(ElementState::Pressed, MouseButton::Left);
            processor.mouse_input(ElementState::Released, MouseButton::Left);

            assert_eq!(processor.ctx.pane_ops, []);
            assert_eq!(processor.ctx.pane_lookups.get(), 0);
        });
        assert_eq!(pty_writes, "\x1b[<0;6;6M\x1b[<0;6;6m");
    }

    #[test]
    fn window_without_splits_never_looks_for_pane_below_pointer() {
        // The layout of the test's window is never asked, even though it has other panes.
        for (x, y) in [(100., 100.), (398., 100.), (400., 450.), (457., 423.)] {
            let (mouse, _, pty_writes) =
                pointer_input(false, REPORT_MOUSE, Mouse::default(), |processor| {
                    processor.mouse_moved(position(x, y));
                    processor.ctx.pty_writes.borrow_mut().clear();

                    for button in [MouseButton::Left, MouseButton::Middle, MouseButton::Back] {
                        processor.mouse_input(ElementState::Pressed, button);
                        processor.mouse_input(ElementState::Released, button);
                    }

                    let delta = MouseScrollDelta::LineDelta(0., 1.);
                    processor.mouse_wheel_input(delta, TouchPhase::Moved);
                    processor.mouse_moved(position(x + 20., y + 20.));

                    assert_eq!(processor.ctx.pane_ops, [], "{x}x{y}");
                    assert_eq!(processor.ctx.pane_lookups.get(), 0, "{x}x{y}");
                });

            // The buttons and the wheel are handled by the only pane of the window.
            for (code, reports) in [(0, 2), (1, 2), (64, 1)] {
                let report = format!("\x1b[<{code};");
                assert_eq!(pty_writes.matches(&report).count(), reports, "{pty_writes:?}");
            }
            assert_eq!(ignored_releases(&mouse), [false; 3]);
        }
    }

    #[test]
    fn press_is_handled_by_pane_it_has_focused() {
        for (modes, shift) in [(REPORT_MOUSE, false), (REPORT_MOUSE, true), ("", false)] {
            let modifiers: Modifiers = match shift {
                true => ModifiersState::SHIFT.into(),
                false => Default::default(),
            };

            // The pane in the top-left corner is the active one, with the pointer being above
            // the pane in the bottom-right corner.
            let (mut mouse, _, pty_writes) =
                pointer_input(true, modes, Mouse::default(), |processor| {
                    let bottom_right = use_top_left_pane(processor);
                    processor.ctx.modifiers = modifiers;

                    processor.mouse_moved(position(457., 423.));
                    processor.mouse_input(ElementState::Pressed, MouseButton::Left);

                    let focus = PaneOp::Focus { pane_id: bottom_right, deliver_press: true };
                    assert_eq!(processor.ctx.pane_ops, [focus]);
                });
            assert_eq!(pty_writes, "");

            // The pane in the bottom-right corner becomes the active one.
            mouse.reset_grid_state();

            let (mouse, mouse_cursor, pty_writes) =
                pointer_input(true, modes, mouse, |processor| {
                    processor.ctx.modifiers = modifiers;
                    processor.sync_pointer();

                    assert!(processor.focus_press());

                    // The press is the one of the pane, so it requests nothing.
                    assert_eq!(processor.ctx.pane_ops, []);
                    assert_eq!(processor.ctx.pane_lookups.get(), 0);
                    assert_eq!(processor.ctx.mouse.left_button_state, ElementState::Pressed);
                    assert_eq!(ignored_releases(processor.ctx.mouse), [false; 3]);

                    // Text is selected instead of reporting the button to the application.
                    let reports = modes == REPORT_MOUSE && !shift;
                    assert_eq!(processor.ctx.mouse.left_press_reported, reports);
                    let click_state = if reports { ClickState::None } else { ClickState::Click };
                    assert_eq!(processor.ctx.mouse.click_state, click_state);

                    // Releasing the button in selection mode would launch the hint below the
                    // mouse, which the test's context has no implementation for.
                    if reports {
                        processor.mouse_input(ElementState::Released, MouseButton::Left);
                    }
                });

            // The position is the one inside of the pane, which isn't the one of the window.
            let expected =
                if modes == REPORT_MOUSE && !shift { "\x1b[<0;6;6M\x1b[<0;6;6m" } else { "" };
            assert_eq!(pty_writes, expected, "{modes:?} with shift: {shift}");
            assert_eq!((mouse.x, mouse.y), (457, 423));
            assert_eq!(ignored_releases(&mouse), [false; 3]);

            let icon = if modes == REPORT_MOUSE && !shift {
                CursorIcon::Default
            } else {
                CursorIcon::Text
            };
            assert_eq!(mouse_cursor, Some(icon));
        }
    }

    #[test]
    fn press_is_not_handled_by_focused_pane_without_pointer_above_it() {
        // The pointer is unknown, or above the frame of the pane or another pane.
        for pointer in [None, Some((100, 100)), Some((400, 450)), Some((-1, -1))] {
            let mouse = Mouse { pointer, ..Mouse::default() };

            let (mouse, _, pty_writes) = pointer_input(true, REPORT_MOUSE, mouse, |processor| {
                processor.sync_pointer();

                assert!(!processor.focus_press(), "{pointer:?}");

                assert_eq!(processor.ctx.pane_ops, []);
                assert_eq!(processor.ctx.pane_lookups.get(), 0);
            });

            assert_eq!(pty_writes, "");
            assert_eq!(mouse.left_button_state, ElementState::Released);
            assert_eq!(mouse.click_state, ClickState::None);
        }
    }

    #[test]
    fn press_focusing_pane_never_continues_click_of_old_pane() {
        // The old pane was clicked right before the press which has focused this pane.
        let mut mouse = Mouse {
            click_state: ClickState::Click,
            last_click_button: MouseButton::Left,
            last_click_timestamp: Instant::now(),
            pointer: Some((457, 423)),
            ..Mouse::default()
        };
        mouse.reset_grid_state();

        let (mouse, ..) = pointer_input(true, "", mouse, |processor| {
            processor.sync_pointer();
            assert!(processor.focus_press());
            assert_eq!(processor.ctx.mouse.click_state, ClickState::Click);

            // The press is the first click of the pane, so the next one is its second.
            processor.mouse_input(ElementState::Pressed, MouseButton::Left);
        });
        assert_eq!(mouse.click_state, ClickState::DoubleClick);
    }

    #[test]
    fn press_focusing_pane_closes_message_bar_below_pointer() {
        // The message bar is shown by the pane once it is the active one, with the pointer
        // being above the button closing it.
        let mouse = Mouse { pointer: Some((782, 594)), ..Mouse::default() };

        let (mouse, mouse_cursor, pty_writes) =
            pointer_input(true, REPORT_MOUSE, mouse, |processor| {
                let warning = Message::new("warning".into(), MessageType::Warning);
                processor.ctx.message_buffer.push(warning);
                processor.sync_pointer();
                assert_eq!(processor.ctx.mouse_cursor, Some(CursorIcon::Pointer));

                assert!(processor.focus_press());

                assert!(processor.ctx.message_buffer.message().is_none());
            });

        // The application never sees a press which is handled by the message bar.
        assert_eq!(pty_writes, "");
        assert_eq!(mouse.left_button_state, ElementState::Pressed);
        assert!(!mouse.left_press_reported);
        assert_eq!(mouse_cursor, Some(CursorIcon::Default));
    }

    /// Escape sequences writing a link to the cell at 457x423 and the ones after it.
    const LINK: &str = "\x1b[6;6Hhttps://example.org";

    type TestProcessor<'a> = Processor<MockEventProxy, ActionContext<'a, MockEventProxy>>;

    /// Highlight the hint below the mouse, like the display does once all events of a wakeup
    /// were handled.
    fn highlight_hint(processor: &mut TestProcessor<'_>) {
        let ctx = &mut processor.ctx;
        let display_offset = ctx.terminal.grid().display_offset();
        let point = ctx.mouse.point(ctx.size_info, ctx.pane_rect, display_offset);
        let mods = ctx.modifiers.state();

        ctx.highlighted_hint = match ctx.mouse.inside_text_area && !ctx.has_selection {
            true => hint::highlighted_at(ctx.terminal, ctx.config, point, mods),
            false => None,
        };
    }

    /// Click with the left button, with the press and the release arriving with different
    /// wakeups.
    fn click(processor: &mut TestProcessor<'_>) {
        processor.mouse_input(ElementState::Pressed, MouseButton::Left);
        highlight_hint(processor);
        processor.mouse_input(ElementState::Released, MouseButton::Left);
    }

    /// Wait until the next click doesn't count as a double click anymore.
    fn wait_for_next_click(processor: &mut TestProcessor<'_>) {
        processor.ctx.mouse.last_click_timestamp -= CLICK_THRESHOLD;
    }

    /// Wait until mouse hints aren't held back anymore.
    fn wait_for_hint_launcher(processor: &mut TestProcessor<'_>) {
        let since = &mut processor.ctx.mouse.hint_launcher_held_back_since;
        *since = since.map(|since| since - CLICK_THRESHOLD);
    }

    #[test]
    fn click_on_link_launches_it() {
        // This is the behavior of a window without panes, which must not change.
        for is_split in [false, true] {
            pointer_input(is_split, LINK, Mouse::default(), |processor| {
                processor.mouse_moved(position(457., 423.));
                highlight_hint(processor);
                assert!(processor.ctx.highlighted_hint.is_some());

                click(processor);
                assert_eq!(processor.ctx.launched_hints, 1);
                assert_eq!(processor.ctx.copied_selections, [ClipboardType::Selection]);

                // A click which clears the selection launches nothing.
                wait_for_next_click(processor);
                processor.ctx.has_selection = true;
                click(processor);
                assert_eq!(processor.ctx.launched_hints, 1);

                // Neither does the release of any other button.
                processor.mouse_input(ElementState::Pressed, MouseButton::Right);
                processor.mouse_input(ElementState::Released, MouseButton::Right);
                assert_eq!(processor.ctx.launched_hints, 1);
            });

            // The release of a press which has focused the pane was lost, which doesn't keep
            // the next click from launching the link.
            let mouse = Mouse { left_press_focused_pane: true, ..Mouse::default() };
            pointer_input(is_split, LINK, mouse, |processor| {
                processor.mouse_moved(position(457., 423.));
                highlight_hint(processor);

                click(processor);
                assert_eq!(processor.ctx.launched_hints, 1);
            });
        }
    }

    #[test]
    fn click_focusing_pane_never_launches_hint() {
        let reported_link = format!("{LINK}{REPORT_MOUSE}");

        // Shift selects text while the application of the pane tracks the mouse.
        for (modes, shift) in [(LINK, false), (reported_link.as_str(), true)] {
            let modifiers: Modifiers = match shift {
                true => ModifiersState::SHIFT.into(),
                false => Default::default(),
            };

            // Other input is handled while the button is still held, with hints launched by
            // the keyboard unblocking the launcher.
            let cases = [(false, false), (true, false), (false, true), (true, true)];
            for (has_selection, other_input) in cases {
                let case = format!("shift: {shift}, selection: {has_selection}, {other_input}");

                // The pane in the top-left corner is the active one, with the pointer being
                // above the link of the pane in the bottom-right corner.
                let (mut mouse, ..) = pointer_input(true, modes, Mouse::default(), |processor| {
                    let bottom_right = use_top_left_pane(processor);
                    processor.ctx.modifiers = modifiers;

                    processor.mouse_moved(position(457., 423.));
                    processor.mouse_input(ElementState::Pressed, MouseButton::Left);

                    let focus = PaneOp::Focus { pane_id: bottom_right, deliver_press: true };
                    assert_eq!(processor.ctx.pane_ops, [focus]);
                });

                // The pane in the bottom-right corner becomes the active one.
                mouse.reset_grid_state();

                let (mouse, _, pty_writes) = pointer_input(true, modes, mouse, |processor| {
                    processor.ctx.modifiers = modifiers;
                    processor.ctx.has_selection = has_selection;
                    processor.sync_pointer();

                    assert!(processor.focus_press());

                    // The link is highlighted once the pane is the active one, which is the
                    // first time the user is able to tell that there is a link.
                    highlight_hint(processor);
                    assert!(processor.ctx.highlighted_hint.is_some(), "{case}");

                    if other_input {
                        processor.mouse_moved(position(458., 424.));
                        processor.mouse_input(ElementState::Pressed, MouseButton::Right);
                        processor.mouse_input(ElementState::Released, MouseButton::Right);
                        processor.ctx.copied_selections.clear();
                        processor.ctx.mouse.block_hint_launcher = false;
                    }

                    // The press has only been aimed at the pane, so its release launches
                    // nothing, while it still finishes the selection of the press.
                    processor.mouse_input(ElementState::Released, MouseButton::Left);
                    assert_eq!(processor.ctx.launched_hints, 0, "{case}");
                    assert_eq!(processor.ctx.copied_selections, [ClipboardType::Selection]);

                    // The next click is aimed at the link.
                    wait_for_next_click(processor);
                    click(processor);
                    assert_eq!(processor.ctx.launched_hints, 1, "{case}");

                    // The press of the next click has started over.
                    assert!(!processor.ctx.mouse.left_press_focused_pane);
                });

                assert_eq!(pty_writes, "", "{case}");
                assert_eq!(mouse.left_button_state, ElementState::Released);
                assert_eq!(ignored_releases(&mouse), [false; 3]);
            }
        }
    }

    #[test]
    fn click_on_frame_focusing_pane_never_launches_hint() {
        // The pane in the top-left corner is the active one, with the pointer being above the
        // frame of the pane in the bottom-right corner.
        let (mut mouse, ..) = pointer_input(true, LINK, Mouse::default(), |processor| {
            let bottom_right = use_top_left_pane(processor);

            processor.mouse_moved(position(400., 423.));
            processor.mouse_input(ElementState::Pressed, MouseButton::Left);

            let focus = PaneOp::Focus { pane_id: bottom_right, deliver_press: false };
            assert_eq!(processor.ctx.pane_ops, [focus]);
        });

        // The pane in the bottom-right corner becomes the active one without handling the
        // press.
        mouse.reset_grid_state();

        let (mouse, ..) = pointer_input(true, LINK, mouse, |processor| {
            processor.sync_pointer();

            // The pointer is moved to the link while the button is still held.
            processor.mouse_moved(position(457., 423.));
            highlight_hint(processor);
            assert!(processor.ctx.highlighted_hint.is_some());
            processor.ctx.mouse.block_hint_launcher = false;

            processor.mouse_input(ElementState::Released, MouseButton::Left);

            assert_eq!(processor.ctx.launched_hints, 0);
            assert_eq!(processor.ctx.copied_selections, []);
        });
        assert_eq!(ignored_releases(&mouse), [false; 3]);
    }

    #[test]
    fn click_after_exit_launches_hint_once_pointer_has_moved() {
        // The link is below the pointer after the exit of a shell, without the pointer having
        // moved there.
        let mouse = || Mouse {
            block_hint_launcher_until_motion: true,
            pointer: Some((457, 423)),
            ..Mouse::default()
        };

        // The pointer is above the window without ever having moved, so its position is only
        // known once it is reported with the press.
        let unknown = Mouse { pointer: None, ..mouse() };
        pointer_input(true, LINK, unknown, |processor| {
            processor.mouse_moved(position(457., 423.));
            click(processor);
            assert!(processor.ctx.highlighted_hint.is_some());
            assert_eq!(processor.ctx.launched_hints, 0);
        });

        for is_split in [true, false] {
            pointer_input(is_split, LINK, mouse(), |processor| {
                processor.sync_pointer();
                highlight_hint(processor);
                assert!(processor.ctx.highlighted_hint.is_some());

                // The position of the pointer is reported with every press on some platforms,
                // which doesn't make it a pointer the user has moved. Neither does a position
                // which is still the same pixel.
                for position in [position(457., 423.), position(457.4, 422.6)] {
                    processor.mouse_moved(position);
                    click(processor);
                    assert_eq!(processor.ctx.launched_hints, 0, "split: {is_split}");
                    assert!(processor.ctx.mouse.block_hint_launcher_until_motion);

                    wait_for_next_click(processor);
                }

                // The user aims at whatever is below the pointer once it has moved, even if
                // it is still above the same cell.
                processor.mouse_moved(position(458., 424.));
                highlight_hint(processor);
                click(processor);
                assert_eq!(processor.ctx.launched_hints, 1, "split: {is_split}");
                assert!(!processor.ctx.mouse.block_hint_launcher_until_motion);
            });
        }
    }

    #[test]
    fn click_shortly_after_focusing_click_launches_no_hint() {
        let reported_link = format!("{LINK}{REPORT_MOUSE}");

        for waits in [false, true] {
            // The pane in the top-left corner is the active one, with the pointer being above
            // the link of the pane in the bottom-right corner.
            let (mut mouse, ..) = pointer_input(true, "", Mouse::default(), |processor| {
                let bottom_right = use_top_left_pane(processor);

                processor.mouse_moved(position(457., 423.));
                processor.mouse_input(ElementState::Pressed, MouseButton::Left);

                let focus = PaneOp::Focus { pane_id: bottom_right, deliver_press: true };
                assert_eq!(processor.ctx.pane_ops, [focus]);
            });

            // The pane in the bottom-right corner becomes the active one by the click.
            mouse.reset_grid_state();
            mouse.hold_back_hint_launcher(false);
            assert!(!mouse.block_hint_launcher_until_motion);

            let (_, _, pty_writes) = pointer_input(true, &reported_link, mouse, |processor| {
                processor.sync_pointer();

                // The click is reported to the application of the pane, so it is no click
                // which the next one would be the double click of.
                assert!(processor.focus_press());
                processor.mouse_input(ElementState::Released, MouseButton::Left);
                assert_eq!(processor.ctx.mouse.click_state, ClickState::None);

                // The application stops tracking the mouse right after the click.
                set_modes(processor.ctx.terminal, "\x1b[?1003l");
                highlight_hint(processor);
                assert!(processor.ctx.highlighted_hint.is_some());

                if waits {
                    wait_for_hint_launcher(processor);
                }

                // The user had no time to see the link, unless the click is a new one.
                click(processor);
                assert_eq!(processor.ctx.mouse.click_state, ClickState::Click);
                assert_eq!(processor.ctx.launched_hints, usize::from(waits), "waits: {waits}");

                // Nothing keeps the launcher blocked once the time has passed.
                wait_for_next_click(processor);
                wait_for_hint_launcher(processor);
                click(processor);
                assert_eq!(processor.ctx.launched_hints, usize::from(waits) + 1);
            });

            assert_eq!(pty_writes, "\x1b[<0;6;6M\x1b[<0;6;6m");
        }
    }

    #[test]
    fn click_shortly_after_focusing_click_on_frame_launches_no_hint() {
        for waits in [false, true] {
            // The pane in the top-left corner is the active one, with the pointer being above
            // the frame of the pane in the bottom-right corner.
            let (mut mouse, ..) = pointer_input(true, LINK, Mouse::default(), |processor| {
                let bottom_right = use_top_left_pane(processor);

                processor.mouse_moved(position(400., 423.));
                processor.mouse_input(ElementState::Pressed, MouseButton::Left);

                let focus = PaneOp::Focus { pane_id: bottom_right, deliver_press: false };
                assert_eq!(processor.ctx.pane_ops, [focus]);
            });

            // The pane in the bottom-right corner becomes the active one without handling
            // the press.
            mouse.reset_grid_state();
            mouse.hold_back_hint_launcher(false);

            pointer_input(true, LINK, mouse, |processor| {
                processor.sync_pointer();
                processor.mouse_input(ElementState::Released, MouseButton::Left);
                assert_eq!(processor.ctx.mouse.click_state, ClickState::None);

                // The pointer is moved to the link right away.
                processor.mouse_moved(position(457., 423.));
                highlight_hint(processor);
                assert!(processor.ctx.highlighted_hint.is_some());

                if waits {
                    wait_for_hint_launcher(processor);
                }

                click(processor);
                assert_eq!(processor.ctx.mouse.click_state, ClickState::Click);
                assert_eq!(processor.ctx.launched_hints, usize::from(waits), "waits: {waits}");

                // Nothing keeps the launcher blocked once the time has passed.
                wait_for_next_click(processor);
                wait_for_hint_launcher(processor);
                click(processor);
                assert_eq!(processor.ctx.launched_hints, usize::from(waits) + 1);
            });
        }
    }

    #[test]
    fn click_shortly_after_exit_launches_no_hint() {
        // The window isn't necessarily split anymore after the exit.
        for (is_split, waits) in [(true, false), (true, true), (false, false), (false, true)] {
            let case = format!("split: {is_split}, waits: {waits}");

            // The link is below the pointer after the exit of a shell.
            let mut mouse = Mouse { pointer: Some((457, 423)), ..Mouse::default() };
            mouse.reset_grid_state();
            mouse.hold_back_hint_launcher(true);

            pointer_input(is_split, LINK, mouse, |processor| {
                processor.sync_pointer();

                // The pointer was moving already, which is no motion aimed at the link.
                processor.mouse_moved(position(458., 424.));
                assert!(!processor.ctx.mouse.block_hint_launcher_until_motion);
                highlight_hint(processor);
                assert!(processor.ctx.highlighted_hint.is_some());

                if waits {
                    wait_for_hint_launcher(processor);
                }

                click(processor);
                assert_eq!(processor.ctx.launched_hints, usize::from(waits), "{case}");

                // Nothing keeps the launcher blocked once the time has passed.
                wait_for_next_click(processor);
                wait_for_hint_launcher(processor);
                click(processor);
                assert_eq!(processor.ctx.launched_hints, usize::from(waits) + 1, "{case}");
            });
        }
    }

    #[test]
    fn click_after_focus_change_by_keyboard_launches_hint() {
        // The pointer is above the link of a pane which becomes the active one by a key
        // binding, which is where the user is looking at afterwards.
        let mut mouse = Mouse { pointer: Some((457, 423)), ..Mouse::default() };
        mouse.reset_grid_state();
        assert_eq!(mouse.hint_launcher_held_back_since, None);

        pointer_input(true, LINK, mouse, |processor| {
            processor.sync_pointer();
            highlight_hint(processor);
            assert!(processor.ctx.highlighted_hint.is_some());

            click(processor);
            assert_eq!(processor.ctx.launched_hints, 1);
        });
    }

    #[test]
    fn hint_launched_by_keyboard_is_never_held_back() {
        // The link is below the pointer after the exit of a shell.
        let mut mouse = Mouse { pointer: Some((457, 423)), ..Mouse::default() };
        mouse.reset_grid_state();
        mouse.hold_back_hint_launcher(true);

        pointer_input(true, LINK, mouse, |processor| {
            processor.sync_pointer();
            processor.mouse_moved(position(458., 424.));
            highlight_hint(processor);

            // Nothing is launched by the mouse.
            click(processor);
            assert_eq!(processor.ctx.launched_hints, 0);
            assert!(processor.ctx.mouse.block_hint_launcher);

            // The link below the vi mode cursor is opened by the user, who has aimed at it
            // without the pointer.
            let ctx = &mut processor.ctx;
            ctx.terminal.toggle_vi_mode();
            let mut view = PaneView::new(PANE, *ctx.size_info, ctx.config);
            view.vi_highlighted_hint = ctx.highlighted_hint.clone();
            assert!(view.vi_highlighted_hint.is_some());
            ctx.view = Some(view);

            Action::Vi(ViAction::Open).execute(ctx);
            assert_eq!(ctx.launched_hints, 1);
        });
    }

    #[test]
    fn stale_press_of_old_pane_is_released_before_press_focusing_new_pane() {
        // The pane in the top-left corner is the active one. The left button is pressed above
        // it and its release is lost, before it is pressed again above the pane in the
        // bottom-right corner.
        let (mut mouse, _, pty_writes) =
            pointer_input(true, REPORT_MOUSE, Mouse::default(), |processor| {
                let bottom_right = use_top_left_pane(processor);

                processor.mouse_moved(position(57., 123.));
                processor.ctx.pty_writes.borrow_mut().clear();
                processor.mouse_input(ElementState::Pressed, MouseButton::Left);
                assert_eq!(*processor.ctx.pty_writes.borrow(), b"\x1b[<0;6;6M");

                processor.mouse_moved(position(457., 423.));
                processor.ctx.pty_writes.borrow_mut().clear();
                processor.mouse_input(ElementState::Pressed, MouseButton::Left);

                let focus = PaneOp::Focus { pane_id: bottom_right, deliver_press: true };
                assert_eq!(processor.ctx.pane_ops, [focus]);
                assert_eq!(ignored_releases(processor.ctx.mouse), [false; 3]);

                // The button is released for the application of the old pane before the pane
                // is left, at the cell the pointer was dragged to.
                processor.release_mouse_buttons(true);
                assert_eq!(ignored_releases(processor.ctx.mouse), [true, false, false]);
            });
        assert_eq!(pty_writes, "\x1b[<0;39;14m");

        mouse.reset_grid_state();

        let (mouse, _, pty_writes) = pointer_input(true, REPORT_MOUSE, mouse, |processor| {
            processor.sync_pointer();

            // The press of the new pane is the one whose release is still to come.
            assert!(processor.focus_press());
            assert_eq!(ignored_releases(processor.ctx.mouse), [false; 3]);

            processor.mouse_input(ElementState::Released, MouseButton::Left);
        });
        assert_eq!(pty_writes, "\x1b[<0;6;6M\x1b[<0;6;6m");
        assert_eq!(mouse.left_button_state, ElementState::Released);
        assert_eq!(ignored_releases(&mouse), [false; 3]);
    }

    #[test]
    fn other_button_of_old_pane_is_released_before_press_focusing_new_pane() {
        // The pane in the top-left corner is the active one. The right button is pressed
        // above it and still held when the left button is pressed above the pane in the
        // bottom-right corner.
        let (mut mouse, _, pty_writes) =
            pointer_input(true, REPORT_MOUSE, Mouse::default(), |processor| {
                let bottom_right = use_top_left_pane(processor);

                processor.mouse_moved(position(57., 123.));
                processor.ctx.pty_writes.borrow_mut().clear();
                processor.mouse_input(ElementState::Pressed, MouseButton::Right);
                assert_eq!(*processor.ctx.pty_writes.borrow(), b"\x1b[<2;6;6M");

                processor.mouse_moved(position(457., 423.));
                processor.ctx.pty_writes.borrow_mut().clear();
                processor.mouse_input(ElementState::Pressed, MouseButton::Left);

                let focus = PaneOp::Focus { pane_id: bottom_right, deliver_press: true };
                assert_eq!(processor.ctx.pane_ops, [focus]);

                // The old pane sees the release of its button, but nothing of the left one.
                processor.release_mouse_buttons(true);
                assert_eq!(ignored_releases(processor.ctx.mouse), [false, false, true]);
            });
        assert_eq!(pty_writes, "\x1b[<2;39;14m");

        mouse.reset_grid_state();

        let (mouse, _, pty_writes) = pointer_input(true, REPORT_MOUSE, mouse, |processor| {
            processor.sync_pointer();
            assert!(processor.focus_press());

            // The new pane sees nothing of the right button, in whichever order the buttons
            // are released.
            processor.mouse_input(ElementState::Released, MouseButton::Right);
            assert_eq!(ignored_releases(processor.ctx.mouse), [false; 3]);
            processor.mouse_input(ElementState::Released, MouseButton::Left);
        });
        assert_eq!(pty_writes, "\x1b[<0;6;6M\x1b[<0;6;6m");
        assert_eq!(mouse.left_button_state, ElementState::Released);
        assert_eq!(mouse.right_button_state, ElementState::Released);
        assert_eq!(ignored_releases(&mouse), [false; 3]);
    }

    #[test]
    fn release_of_user_before_exit_is_not_handled_again() {
        // The selection of a drag is finished by the user right before another shell exits.
        let (mouse, _, pty_writes) = pointer_input(true, "", Mouse::default(), |processor| {
            processor.mouse_moved(position(457., 423.));
            processor.mouse_input(ElementState::Pressed, MouseButton::Left);
            processor.mouse_moved(position(507., 423.));
            processor.mouse_input(ElementState::Released, MouseButton::Left);

            assert_eq!(processor.ctx.copied_selections, [ClipboardType::Selection]);
            assert_eq!(processor.ctx.selection_scrolling_stops, 1);

            // The cells of the pane are moved by the exit.
            processor.release_mouse_buttons(false);

            assert_eq!(processor.ctx.copied_selections, [ClipboardType::Selection]);
            assert_eq!(processor.ctx.selection_scrolling_stops, 1);
        });

        assert_eq!(pty_writes, "");
        assert_eq!(mouse.left_button_state, ElementState::Released);
        assert_eq!(ignored_releases(&mouse), [false; 3]);
    }

    #[test]
    fn click_after_exit_launches_no_hint_until_pointer_moves() {
        // The pointer is above different cells after the exit of a shell.
        let mouse = || Mouse {
            block_hint_launcher_until_motion: true,
            pointer: Some((457, 423)),
            ..Mouse::default()
        };

        for is_split in [true, false] {
            let (mouse_after, ..) = pointer_input(is_split, "", mouse(), |processor| {
                processor.sync_pointer();
                processor.mouse_input(ElementState::Pressed, MouseButton::Left);
            });
            assert!(mouse_after.block_hint_launcher, "split: {is_split}");
            assert!(mouse_after.block_hint_launcher_until_motion);

            // The position of the pointer is reported with every press on some platforms,
            // without the pointer having moved.
            let (mouse_after, ..) = pointer_input(is_split, "", mouse(), |processor| {
                processor.sync_pointer();
                processor.mouse_moved(position(457., 423.));
                processor.mouse_input(ElementState::Pressed, MouseButton::Left);
            });
            assert!(mouse_after.block_hint_launcher, "split: {is_split}");
            assert!(mouse_after.block_hint_launcher_until_motion);

            // The user aims at whatever is below the pointer once it has moved, even if it
            // is still above the same cell.
            let (mouse_after, ..) = pointer_input(is_split, "", mouse(), |processor| {
                processor.sync_pointer();
                processor.mouse_moved(position(458., 424.));
                processor.mouse_input(ElementState::Pressed, MouseButton::Left);
            });
            assert!(!mouse_after.block_hint_launcher, "split: {is_split}");
            assert!(!mouse_after.block_hint_launcher_until_motion);
        }

        // The pointer has moved wherever it is.
        let (mouse_after, ..) = pointer_input(true, "", mouse(), |processor| {
            processor.mouse_moved(position(100., 100.));
        });
        assert!(!mouse_after.block_hint_launcher_until_motion);

        // The first position of a pointer which was unknown is no motion, since it is the one
        // reported with a press as well. A pointer which is back in the window has moved once
        // its position changes.
        let unknown = || Mouse { pointer: None, ..mouse() };
        let (mouse_after, ..) = pointer_input(true, "", unknown(), |processor| {
            processor.mouse_moved(position(457., 423.));
        });
        assert!(mouse_after.block_hint_launcher_until_motion);

        let (mouse_after, ..) = pointer_input(true, "", unknown(), |processor| {
            processor.mouse_moved(position(457., 423.));
            processor.mouse_moved(position(457., 424.));
        });
        assert!(!mouse_after.block_hint_launcher_until_motion);

        // The hint below the mouse is launched by a click without anything being selected.
        let mouse = Mouse { pointer: Some((457, 423)), ..Mouse::default() };
        let (mouse_after, ..) = pointer_input(false, "", mouse, |processor| {
            processor.sync_pointer();
            processor.mouse_input(ElementState::Pressed, MouseButton::Left);
        });
        assert!(!mouse_after.block_hint_launcher);
    }

    #[test]
    fn held_buttons_are_released_for_application_which_has_seen_their_press() {
        // Another button is pressed for selecting text while the application holds one.
        let (mouse, _, pty_writes) =
            pointer_input(true, REPORT_MOUSE, Mouse::default(), |processor| {
                processor.mouse_moved(position(457., 423.));
                processor.mouse_input(ElementState::Pressed, MouseButton::Left);
                processor.ctx.modifiers = ModifiersState::SHIFT.into();
                processor.mouse_input(ElementState::Pressed, MouseButton::Right);
                processor.ctx.modifiers = Default::default();
                processor.ctx.pty_writes.borrow_mut().clear();

                processor.release_mouse_buttons(true);

                // The selection of the other button is copied like for its release.
                assert_eq!(processor.ctx.copied_selections, [ClipboardType::Selection]);
            });
        assert_eq!(pty_writes, "\x1b[<0;6;6m");
        assert_eq!(ignored_releases(&mouse), [true, false, true]);

        // A button the application is never told about is pressed while text is selected.
        let (_, _, pty_writes) = pointer_input(true, REPORT_MOUSE, Mouse::default(), |processor| {
            processor.mouse_moved(position(457., 423.));
            processor.ctx.pty_writes.borrow_mut().clear();
            processor.ctx.modifiers = ModifiersState::SHIFT.into();
            processor.mouse_input(ElementState::Pressed, MouseButton::Left);
            processor.ctx.modifiers = Default::default();
            processor.mouse_input(ElementState::Pressed, MouseButton::Back);

            processor.release_mouse_buttons(true);

            assert_eq!(processor.ctx.copied_selections, [ClipboardType::Selection]);
        });
        assert_eq!(pty_writes, "");

        // The same button is pressed again after its release was lost, with the application
        // only having seen its first press.
        let (mouse, _, pty_writes) =
            pointer_input(true, REPORT_MOUSE, Mouse::default(), |processor| {
                processor.mouse_moved(position(457., 423.));
                processor.mouse_input(ElementState::Pressed, MouseButton::Left);
                assert!(processor.ctx.mouse.left_press_reported);

                processor.ctx.modifiers = ModifiersState::SHIFT.into();
                processor.mouse_input(ElementState::Pressed, MouseButton::Left);
                assert!(!processor.ctx.mouse.left_press_reported);
                processor.ctx.modifiers = Default::default();
                processor.ctx.pty_writes.borrow_mut().clear();

                processor.release_mouse_buttons(false);
            });
        assert_eq!(pty_writes, "");
        assert!(!mouse.left_press_reported);

        // The release of the user is reported itself, so it is never reported twice.
        let (mouse, _, pty_writes) =
            pointer_input(true, REPORT_MOUSE, Mouse::default(), |processor| {
                processor.mouse_moved(position(457., 423.));
                processor.ctx.pty_writes.borrow_mut().clear();
                processor.mouse_input(ElementState::Pressed, MouseButton::Middle);
                assert!(processor.ctx.mouse.middle_press_reported);
                processor.mouse_input(ElementState::Released, MouseButton::Middle);
                assert!(!processor.ctx.mouse.middle_press_reported);

                processor.release_mouse_buttons(true);
            });
        assert_eq!(pty_writes, "\x1b[<1;6;6M\x1b[<1;6;6m");
        assert_eq!(ignored_releases(&mouse), [false; 3]);
    }

    #[test]
    fn button_held_for_message_bar_is_released_without_report() {
        // The pointer is above the button closing the message bar of the pane.
        let (mouse, _, pty_writes) =
            pointer_input(true, REPORT_MOUSE, Mouse::default(), |processor| {
                let warning = Message::new("warning".into(), MessageType::Warning);
                processor.ctx.message_buffer.push(warning);

                processor.mouse_moved(position(782., 594.));
                processor.ctx.pty_writes.borrow_mut().clear();
                processor.mouse_input(ElementState::Pressed, MouseButton::Left);

                // The press has closed the message bar instead of reaching the application.
                assert!(processor.ctx.message_buffer.message().is_none());
                assert_eq!(processor.ctx.mouse.left_button_state, ElementState::Pressed);
                assert_eq!(*processor.ctx.pty_writes.borrow(), b"");

                processor.release_mouse_buttons(false);
            });

        assert_eq!(pty_writes, "");
        assert_eq!(mouse.left_button_state, ElementState::Released);
        assert_eq!(ignored_releases(&mouse), [true, false, false]);
    }

    #[test]
    fn ignored_release_leaves_no_button_held() {
        for button in [MouseButton::Left, MouseButton::Middle, MouseButton::Right] {
            let (mouse, _, pty_writes) =
                pointer_input(true, REPORT_MOUSE, Mouse::default(), |processor| {
                    processor.mouse_moved(position(457., 423.));
                    processor.mouse_input(ElementState::Pressed, button);

                    // The release of the button was lost, so it is still held for the pane
                    // once it is pressed again above its frame.
                    processor.mouse_moved(position(400., 450.));
                    processor.mouse_input(ElementState::Pressed, button);
                    processor.mouse_input(ElementState::Released, button);

                    // The motion of the pointer isn't the one of a drag anymore.
                    processor.ctx.pty_writes.borrow_mut().clear();
                    processor.mouse_moved(position(467., 423.));
                });

            assert_eq!(pty_writes, "\x1b[<35;7;6M", "{button:?}");
            assert_eq!(mouse.left_button_state, ElementState::Released);
            assert_eq!(mouse.middle_button_state, ElementState::Released);
            assert_eq!(mouse.right_button_state, ElementState::Released);
            assert!(!mouse.left_press_reported);
            assert!(!mouse.middle_press_reported);
            assert!(!mouse.right_press_reported);
            assert_eq!(ignored_releases(&mouse), [false; 3]);
        }
    }

    #[test]
    fn release_without_held_buttons_changes_nothing() {
        for modes in ["", REPORT_MOUSE] {
            let (mouse, mouse_cursor, pty_writes) =
                pointer_input(true, modes, Mouse::default(), |processor| {
                    processor.release_mouse_buttons(true);

                    assert_eq!(processor.ctx.copied_selections, []);
                    assert_eq!(processor.ctx.selection_scrolling_stops, 0);
                });

            assert_eq!(pty_writes, "");
            assert_eq!(mouse_cursor, None);
            assert!(!mouse.block_hint_launcher);
        }
    }

    #[test]
    fn mouse_of_entered_pane_is_below_pointer() {
        // The pointer was moved to the text of this pane while a different one was active,
        // which has left the mouse at the position closest to it.
        let mouse = || Mouse { x: 500, y: 592, pointer: Some((457, 423)), ..Mouse::default() };
        let warning = || Message::new("warning".into(), MessageType::Warning);

        let (mouse_after, mouse_cursor, _) = pointer_input(true, "", mouse(), |processor| {
            // The old position is the one of the message bar below the text of this pane.
            processor.ctx.message_buffer.push(warning());

            processor.sync_pointer();
        });
        assert_eq!(mouse_cursor, Some(CursorIcon::Text));
        assert_eq!((mouse_after.x, mouse_after.y), (457, 423));
        assert!(mouse_after.inside_text_area);

        // The mouse isn't moved to a pointer which is above another pane.
        let mouse = Mouse { pointer: Some((100, 100)), ..mouse() };
        let (mouse_after, mouse_cursor, _) = pointer_input(true, "", mouse, |processor| {
            processor.ctx.message_buffer.push(warning());

            processor.sync_pointer();
        });
        assert_eq!(mouse_cursor, Some(CursorIcon::Default));
        assert_eq!((mouse_after.x, mouse_after.y), (500, 592));
        assert!(!mouse_after.inside_text_area);
    }

    #[test]
    fn mouse_of_pane_filling_window_again_is_below_pointer() {
        // The pointer was above another pane, which was closed without the pointer moving.
        let mouse = Mouse { x: 500, y: 592, pointer: Some((457, 423)), ..Mouse::default() };

        let (mouse_after, _, pty_writes) = pointer_input(false, REPORT_MOUSE, mouse, |processor| {
            processor.sync_pointer();

            // The buttons of a window which isn't split rely on the mouse being up to date.
            processor.mouse_input(ElementState::Pressed, MouseButton::Left);
        });
        assert_eq!(pty_writes, "\x1b[<0;6;6M");
        assert_eq!((mouse_after.x, mouse_after.y), (457, 423));
    }

    #[test]
    fn buttons_inside_of_pane_are_handled() {
        let (mouse, _, pty_writes) =
            pointer_input(true, REPORT_MOUSE, Mouse::default(), |processor| {
                processor.mouse_moved(position(457., 423.));
                processor.ctx.pty_writes.borrow_mut().clear();

                processor.mouse_input(ElementState::Pressed, MouseButton::Left);
            });
        assert_eq!(pty_writes, "\x1b[<0;6;6M");
        assert_eq!(mouse.left_button_state, ElementState::Pressed);

        let (mouse, ..) = pointer_input(true, "", Mouse::default(), |processor| {
            processor.mouse_moved(position(457., 423.));
            processor.mouse_input(ElementState::Pressed, MouseButton::Left);
        });
        assert_eq!(mouse.click_state, ClickState::Click);
    }

    #[test]
    fn buttons_without_known_pointer_are_handled_in_window_without_splits() {
        let (mouse, _, pty_writes) =
            pointer_input(false, REPORT_MOUSE, Mouse::default(), |processor| {
                processor.mouse_input(ElementState::Pressed, MouseButton::Left);
            });

        // This is the behavior of a window without panes, which must not change.
        assert_eq!(pty_writes, "\x1b[<0;1;1M");
        assert_eq!(mouse.left_button_state, ElementState::Pressed);
    }

    #[test]
    fn press_uses_position_of_pointer_inside_of_new_pane() {
        // The pointer was moved while a different pane was active, which has ignored it.
        let mouse = Mouse { x: 10, y: 20, pointer: Some((457, 423)), ..Mouse::default() };

        let (mouse, _, pty_writes) = pointer_input(true, REPORT_MOUSE, mouse, |processor| {
            processor.mouse_input(ElementState::Pressed, MouseButton::Left);
        });

        assert_eq!(pty_writes, "\x1b[<0;6;6M");
        assert_eq!((mouse.x, mouse.y), (457, 423));
    }

    #[test]
    fn wheel_outside_of_pane_is_ignored_in_split_window() {
        let scroll = |processor: &mut Processor<_, ActionContext<'_, _>>| {
            let delta = MouseScrollDelta::LineDelta(0., 2.);
            processor.mouse_wheel_input(delta, TouchPhase::Moved);
        };

        let (mouse, _, pty_writes) =
            pointer_input(true, REPORT_MOUSE, Mouse::default(), |processor| {
                processor.mouse_moved(position(100., 100.));
                scroll(processor);
            });
        assert_eq!(pty_writes, "");
        assert_eq!(mouse.accumulated_scroll.y, 0.);

        let (_, _, pty_writes) = pointer_input(true, REPORT_MOUSE, Mouse::default(), |processor| {
            processor.mouse_moved(position(457., 423.));
            processor.ctx.pty_writes.borrow_mut().clear();
            scroll(processor);
        });
        assert_eq!(pty_writes, "\x1b[<64;6;6M\x1b[<64;6;6M");

        // The pointer was moved while a different pane was active, which has ignored it.
        let mouse = Mouse { x: 10, y: 20, pointer: Some((457, 423)), ..Mouse::default() };
        let (_, _, pty_writes) = pointer_input(true, REPORT_MOUSE, mouse, |processor| {
            scroll(processor);
        });
        assert_eq!(pty_writes, "\x1b[<64;6;6M\x1b[<64;6;6M");

        // The wheel always scrolls the terminal of a window without splits.
        let (_, _, pty_writes) =
            pointer_input(false, REPORT_MOUSE, Mouse::default(), |processor| scroll(processor));
        assert_eq!(pty_writes, "\x1b[<64;1;1M\x1b[<64;1;1M");
    }

    #[test]
    fn wheel_scrolls_active_pane_while_pointer_is_unknown() {
        let scroll = |processor: &mut Processor<_, ActionContext<'_, _>>| {
            let delta = MouseScrollDelta::LineDelta(0., 1.);
            processor.mouse_wheel_input(delta, TouchPhase::Moved);
        };

        // The window was opened below a pointer which hasn't moved since.
        let (mouse, _, pty_writes) =
            pointer_input(true, REPORT_MOUSE, Mouse::default(), |processor| scroll(processor));
        assert_eq!(pty_writes, "\x1b[<64;1;1M");
        assert_eq!(mouse.pointer, None);

        // The pointer has left the window.
        let mouse = Mouse { x: 457, y: 423, pointer: None, ..Mouse::default() };
        let (_, _, pty_writes) =
            pointer_input(true, REPORT_MOUSE, mouse, |processor| scroll(processor));
        assert_eq!(pty_writes, "\x1b[<64;6;6M");

        // A pointer which is known to be above another pane doesn't scroll this one.
        let mouse = Mouse { x: 457, y: 423, pointer: Some((100, 100)), ..Mouse::default() };
        let (_, _, pty_writes) =
            pointer_input(true, REPORT_MOUSE, mouse, |processor| scroll(processor));
        assert_eq!(pty_writes, "");
    }

    #[test]
    fn buttons_and_wheel_keep_mouse_of_window_without_splits() {
        // The cell below the pointer has changed without the pointer having moved, like after
        // a change of the font size.
        let stale_mouse = || Mouse {
            x: 457,
            y: 423,
            cell_side: Side::Right,
            inside_text_area: false,
            pointer: Some((651, 500)),
            ..Mouse::default()
        };
        let assert_unchanged = |mouse: &Mouse| {
            assert_eq!((mouse.x, mouse.y), (457, 423));
            assert_eq!(mouse.cell_side, Side::Right);
            assert!(!mouse.inside_text_area);
        };

        // This is the behavior of a window without panes, which must not change.
        let (mouse, _, pty_writes) =
            pointer_input(false, REPORT_MOUSE, stale_mouse(), |processor| {
                processor.mouse_input(ElementState::Pressed, MouseButton::Left);
            });
        assert_eq!(pty_writes, "\x1b[<0;6;6M");
        assert_unchanged(&mouse);

        let (mouse, _, pty_writes) =
            pointer_input(false, REPORT_MOUSE, stale_mouse(), |processor| {
                let delta = MouseScrollDelta::LineDelta(0., 1.);
                processor.mouse_wheel_input(delta, TouchPhase::Moved);
            });
        assert_eq!(pty_writes, "\x1b[<64;6;6M");
        assert_unchanged(&mouse);
    }

    fn touch(id: u64, phase: TouchPhase, x: f64, y: f64) -> TouchEvent {
        TouchEvent {
            device_id: DeviceId::dummy(),
            phase,
            location: position(x, y),
            force: None,
            id,
        }
    }

    #[test]
    fn touch_outside_of_pane_is_ignored_in_split_window() {
        let (mouse, _, pty_writes) =
            pointer_input(true, REPORT_MOUSE, Mouse::default(), |processor| {
                processor.on_touch_start(touch(1, TouchPhase::Started, 100., 100.));
                assert!(matches!(processor.ctx.touch, TouchPurpose::Invalid(_)));

                // Moving into the pane doesn't turn it into a touch of the terminal.
                processor.on_touch_motion(touch(1, TouchPhase::Moved, 457., 423.));
                assert!(matches!(processor.ctx.touch, TouchPurpose::Invalid(_)));

                processor.on_touch_end(touch(1, TouchPhase::Ended, 457., 423.));
                assert!(matches!(processor.ctx.touch, TouchPurpose::None));
            });

        // The terminal was neither clicked, nor has it seen the pointer.
        assert_eq!(pty_writes, "");
        assert_eq!(mouse.left_button_state, ElementState::Released);
        assert_eq!(mouse.click_state, ClickState::None);
        assert_eq!(mouse.pointer, None);
    }

    #[test]
    fn touch_outside_of_pane_invalidates_gesture_of_pane() {
        let (mouse, _, pty_writes) =
            pointer_input(true, REPORT_MOUSE, Mouse::default(), |processor| {
                processor.on_touch_start(touch(1, TouchPhase::Started, 457., 423.));
                assert!(matches!(processor.ctx.touch, TouchPurpose::Tap(_)));

                // A second finger on another pane is no zoom of this one.
                processor.on_touch_start(touch(2, TouchPhase::Started, 100., 100.));
                match &processor.ctx.touch {
                    TouchPurpose::Invalid(slots) => {
                        assert_eq!(slots.len(), 2);
                        assert!(slots.contains(&1) && slots.contains(&2));
                    },
                    purpose => panic!("unexpected touch purpose: {purpose:?}"),
                }

                // The gesture stays invalid until every finger is lifted.
                processor.on_touch_end(touch(1, TouchPhase::Ended, 457., 423.));
                assert!(matches!(processor.ctx.touch, TouchPurpose::Invalid(_)));
                processor.on_touch_end(touch(2, TouchPhase::Ended, 100., 100.));
                assert!(matches!(processor.ctx.touch, TouchPurpose::None));
            });

        assert_eq!(pty_writes, "");
        assert_eq!(mouse.left_button_state, ElementState::Released);
    }

    #[test]
    fn touch_is_always_handled_in_window_without_splits() {
        pointer_input(false, "", Mouse::default(), |processor| {
            // This is the behavior of a window without panes, which must not change.
            processor.on_touch_start(touch(1, TouchPhase::Started, 100., 100.));
            assert!(matches!(processor.ctx.touch, TouchPurpose::Tap(_)));
        });

        // A tap clicks wherever it is.
        let (mouse, _, pty_writes) =
            pointer_input(false, REPORT_MOUSE, Mouse::default(), |processor| {
                processor.on_touch_start(touch(1, TouchPhase::Started, 100., 100.));
                processor.on_touch_end(touch(1, TouchPhase::Ended, 100., 100.));

                assert_eq!(processor.ctx.pane_lookups.get(), 0);
                assert_eq!(processor.ctx.ime_inhibitor_resets, 1);
            });
        assert_eq!(pty_writes, "\x1b[<0;1;1M\x1b[<0;1;1m");
        assert_eq!(mouse.pointer, Some((100, 100)));

        // So does the touch selecting text.
        let (mouse, _, pty_writes) =
            pointer_input(false, REPORT_MOUSE, Mouse::default(), |processor| {
                processor.on_touch_start(touch(1, TouchPhase::Started, 100., 100.));
                processor.on_touch_motion(touch(1, TouchPhase::Moved, 150., 100.));
                assert!(matches!(processor.ctx.touch, TouchPurpose::Select(_)));
                assert_eq!(processor.ctx.mouse.left_button_state, ElementState::Pressed);

                processor.on_touch_end(touch(1, TouchPhase::Ended, 150., 100.));
                assert_eq!(processor.ctx.pane_lookups.get(), 0);
            });
        assert!(pty_writes.starts_with("\x1b[<0;1;1M"), "{pty_writes:?}");
        assert!(pty_writes.ends_with("\x1b[<0;1;1m"), "{pty_writes:?}");
        assert_eq!(mouse.left_button_state, ElementState::Released);
    }

    #[test]
    fn touch_of_unfocused_window_inhibits_ime_until_its_tap_is_finished() {
        for (is_split, is_focused) in [(false, false), (true, false), (false, true)] {
            pointer_input(is_split, "", Mouse::default(), |processor| {
                processor.ctx.terminal.is_focused = is_focused;

                processor.on_touch_start(touch(1, TouchPhase::Started, 457., 423.));
                assert_eq!(processor.ctx.ime_inhibitor_sets, usize::from(!is_focused));
                assert_eq!(processor.ctx.ime_inhibitor_resets, 0);

                processor.on_touch_end(touch(1, TouchPhase::Ended, 457., 423.));
                assert_eq!(processor.ctx.ime_inhibitor_sets, usize::from(!is_focused));
                assert_eq!(processor.ctx.ime_inhibitor_resets, 1);
            });
        }
    }

    #[test]
    fn tap_inside_of_pane_clicks_its_terminal() {
        let (mouse, _, pty_writes) =
            pointer_input(true, REPORT_MOUSE, Mouse::default(), |processor| {
                processor.on_touch_start(touch(1, TouchPhase::Started, 457., 423.));
                processor.on_touch_end(touch(1, TouchPhase::Ended, 457., 423.));

                assert!(matches!(processor.ctx.touch, TouchPurpose::None));
                assert_eq!(processor.ctx.pane_ops, []);
                assert_eq!(processor.ctx.ime_inhibitor_resets, 1);
            });

        // The mouse is moved to the finger before it clicks.
        assert_eq!(pty_writes, "\x1b[<35;6;6M\x1b[<0;6;6M\x1b[<0;6;6m");
        assert_eq!(mouse.left_button_state, ElementState::Released);
        assert_eq!(ignored_releases(&mouse), [false; 3]);
    }

    #[test]
    fn tap_never_focuses_another_pane() {
        let (mouse, _, pty_writes) =
            pointer_input(true, REPORT_MOUSE, Mouse::default(), |processor| {
                processor.on_touch_start(touch(1, TouchPhase::Started, 457., 423.));
                assert!(matches!(processor.ctx.touch, TouchPurpose::Tap(_)));

                // The pane is moved away from the finger before it is lifted, like by the
                // exit of another shell.
                use_top_left_pane(processor);

                processor.on_touch_end(touch(1, TouchPhase::Ended, 457., 423.));

                // Neither is the pane below the finger focused, nor anything clicked.
                assert_eq!(processor.ctx.pane_ops, []);
                assert_eq!(processor.ctx.pane_lookups.get(), 0);
                assert!(matches!(processor.ctx.touch, TouchPurpose::None));
                assert_eq!(processor.ctx.ime_inhibitor_resets, 1);
            });

        assert_eq!(pty_writes, "");
        assert_eq!(mouse.left_button_state, ElementState::Released);
        assert_eq!(mouse.click_state, ClickState::None);
        assert_eq!(ignored_releases(&mouse), [false; 3]);
    }

    #[test]
    fn touch_selecting_text_never_focuses_another_pane() {
        let (mouse, _, pty_writes) =
            pointer_input(true, REPORT_MOUSE, Mouse::default(), |processor| {
                processor.on_touch_start(touch(1, TouchPhase::Started, 457., 423.));

                // The pane is moved away from the finger before it is dragged.
                use_top_left_pane(processor);

                processor.on_touch_motion(touch(1, TouchPhase::Moved, 507., 423.));

                // The gesture is over, since there is nothing it could select.
                assert_eq!(processor.ctx.pane_ops, []);
                assert_eq!(processor.ctx.pane_lookups.get(), 0);
                assert!(matches!(processor.ctx.touch, TouchPurpose::Invalid(_)));
                assert_eq!(processor.ctx.mouse.left_button_state, ElementState::Released);

                processor.on_touch_motion(touch(1, TouchPhase::Moved, 57., 123.));
                processor.on_touch_end(touch(1, TouchPhase::Ended, 57., 123.));
                assert!(matches!(processor.ctx.touch, TouchPurpose::None));
                assert_eq!(processor.ctx.pane_ops, []);
            });

        assert_eq!(pty_writes, "");
        assert_eq!(mouse.left_button_state, ElementState::Released);
        assert_eq!(mouse.click_state, ClickState::None);
        assert_eq!(ignored_releases(&mouse), [false; 3]);
    }

    #[test]
    fn mouse_cursor_of_terminal_is_only_shown_above_its_pane() {
        let (_, mouse_cursor, _) = pointer_input(true, "", Mouse::default(), |processor| {
            processor.mouse_moved(position(100., 100.));

            // The mouse cursor isn't changed for a pane the pointer isn't above.
            processor.reset_mouse_cursor();
        });
        assert_eq!(mouse_cursor, Some(CursorIcon::Default));

        let (_, mouse_cursor, _) = pointer_input(true, "", Mouse::default(), |processor| {
            processor.mouse_moved(position(457., 423.));
            processor.ctx.mouse_cursor = None;
            processor.reset_mouse_cursor();
        });
        assert_eq!(mouse_cursor, Some(CursorIcon::Text));

        let (_, mouse_cursor, _) = pointer_input(false, "", Mouse::default(), |processor| {
            processor.reset_mouse_cursor();
        });
        assert_eq!(mouse_cursor, Some(CursorIcon::Text));
    }

    /// Execute actions and return the requested pane operations and window close requests.
    fn execute_actions(pane_id: PaneId, actions: &[Action]) -> (Vec<PaneOp>, usize) {
        let mut clipboard = Clipboard::new_nop();
        let cfg = UiConfig::default();
        let size = SizeInfo::new(21.0, 51.0, 3.0, 3.0, 0., 0., false);

        let mut terminal = Term::new(cfg.term_options(), &size, MockEventProxy);
        let mut mouse = Mouse::default();
        let mut inline_search_state = InlineSearchState::default();
        let mut message_buffer = MessageBuffer::default();

        let mut context = ActionContext {
            terminal: &mut terminal,
            mouse: &mut mouse,
            size_info: &size,
            clipboard: &mut clipboard,
            modifiers: Default::default(),
            message_buffer: &mut message_buffer,
            inline_search_state: &mut inline_search_state,
            config: &cfg,
            pane_id,
            pane_ops: Vec::new(),
            close_window_requests: 0,
            pane_rect: Rect::default(),
            is_split: false,
            layout: None,
            other_panes: Vec::new(),
            pane_lookups: Default::default(),
            highlighted_hint: None,
            launched_hints: 0,
            has_selection: false,
            ime_inhibitor_sets: 0,
            ime_inhibitor_resets: 0,
            view: None,
            mouse_cursor: None,
            pty_writes: Default::default(),
            touch: Default::default(),
            copied_selections: Vec::new(),
            selection_scrolling_stops: 0,
        };

        for action in actions {
            action.execute(&mut context);
        }

        (context.pane_ops, context.close_window_requests)
    }

    #[test]
    fn focus_report_requires_focus_reporting() {
        assert_eq!(focus_report(TermMode::FOCUS_IN_OUT, true), Some(&b"\x1b[I"[..]));
        assert_eq!(focus_report(TermMode::FOCUS_IN_OUT, false), Some(&b"\x1b[O"[..]));

        assert_eq!(focus_report(TermMode::empty(), true), None);
        assert_eq!(focus_report(TermMode::all() - TermMode::FOCUS_IN_OUT, false), None);
    }

    #[test]
    fn pane_actions_request_pane_operations() {
        let pane_id = PaneId::next();

        let actions = [
            Action::CreateNewPane,
            Action::SplitRight,
            Action::SplitDown,
            Action::FocusNextPane,
            Action::FocusPreviousPane,
            Action::ClosePane,
        ];
        let (pane_ops, close_window_requests) = execute_actions(pane_id, &actions);

        // The pane to close is the one which has handled the action.
        let expected = [
            PaneOp::Create,
            PaneOp::Split(SplitDirection::Right),
            PaneOp::Split(SplitDirection::Down),
            PaneOp::FocusNext,
            PaneOp::FocusPrevious,
            PaneOp::Close(pane_id),
        ];
        assert_eq!(pane_ops, expected);
        assert_eq!(close_window_requests, 0);
    }

    #[test]
    fn quit_closes_window_instead_of_pane() {
        let (pane_ops, close_window_requests) = execute_actions(PaneId::next(), &[Action::Quit]);

        assert_eq!(pane_ops, []);
        assert_eq!(close_window_requests, 1);
    }

    #[test]
    fn other_actions_request_no_pane_operations() {
        let actions = [Action::ClearLogNotice, Action::ScrollLineUp, Action::ReceiveChar];
        let (pane_ops, close_window_requests) = execute_actions(PaneId::next(), &actions);

        assert_eq!(pane_ops, []);
        assert_eq!(close_window_requests, 0);
    }

    macro_rules! test_process_binding {
        {
            name: $name:ident,
            binding: $binding:expr,
            triggers: $triggers:expr,
            mode: $mode:expr,
            mods: $mods:expr,
        } => {
            #[test]
            fn $name() {
                if $triggers {
                    assert!($binding.is_triggered_by($mode, $mods, &KEY));
                } else {
                    assert!(!$binding.is_triggered_by($mode, $mods, &KEY));
                }
            }
        }
    }

    test_clickstate! {
        name: single_click,
        initial_state: ClickState::None,
        initial_button: MouseButton::Other(0),
        input: WinitEvent::WindowEvent {
            event: WindowEvent::MouseInput {
                state: ElementState::Pressed,
                button: MouseButton::Left,
                device_id: DeviceId::dummy(),
            },
            window_id: WindowId::dummy(),
        },
        end_state: ClickState::Click,
        input_delay: Duration::ZERO,
    }

    test_clickstate! {
        name: single_right_click,
        initial_state: ClickState::None,
        initial_button: MouseButton::Other(0),
        input: WinitEvent::WindowEvent {
            event: WindowEvent::MouseInput {
                state: ElementState::Pressed,
                button: MouseButton::Right,
                device_id: DeviceId::dummy(),
            },
            window_id: WindowId::dummy(),
        },
        end_state: ClickState::Click,
        input_delay: Duration::ZERO,
    }

    test_clickstate! {
        name: single_middle_click,
        initial_state: ClickState::None,
        initial_button: MouseButton::Other(0),
        input: WinitEvent::WindowEvent {
            event: WindowEvent::MouseInput {
                state: ElementState::Pressed,
                button: MouseButton::Middle,
                device_id: DeviceId::dummy(),
            },
            window_id: WindowId::dummy(),
        },
        end_state: ClickState::Click,
        input_delay: Duration::ZERO,
    }

    test_clickstate! {
        name: double_click,
        initial_state: ClickState::Click,
        initial_button: MouseButton::Left,
        input: WinitEvent::WindowEvent {
            event: WindowEvent::MouseInput {
                state: ElementState::Pressed,
                button: MouseButton::Left,
                device_id: DeviceId::dummy(),
            },
            window_id: WindowId::dummy(),
        },
        end_state: ClickState::DoubleClick,
        input_delay: Duration::ZERO,
    }

    test_clickstate! {
        name: double_click_failed,
        initial_state: ClickState::Click,
        initial_button: MouseButton::Left,
        input: WinitEvent::WindowEvent {
            event: WindowEvent::MouseInput {
                state: ElementState::Pressed,
                button: MouseButton::Left,
                device_id: DeviceId::dummy(),
            },
            window_id: WindowId::dummy(),
        },
        end_state: ClickState::Click,
        input_delay: CLICK_THRESHOLD,
    }

    test_clickstate! {
        name: triple_click,
        initial_state: ClickState::DoubleClick,
        initial_button: MouseButton::Left,
        input: WinitEvent::WindowEvent {
            event: WindowEvent::MouseInput {
                state: ElementState::Pressed,
                button: MouseButton::Left,
                device_id:  DeviceId::dummy(),
            },
            window_id:  WindowId::dummy(),
        },
        end_state: ClickState::TripleClick,
        input_delay: Duration::ZERO,
    }

    test_clickstate! {
        name: triple_click_failed,
        initial_state: ClickState::DoubleClick,
        initial_button: MouseButton::Left,
        input: WinitEvent::WindowEvent {
            event: WindowEvent::MouseInput {
                state: ElementState::Pressed,
                button: MouseButton::Left,
                device_id: DeviceId::dummy(),
            },
            window_id: WindowId::dummy(),
        },
        end_state: ClickState::Click,
        input_delay: CLICK_THRESHOLD,
    }

    test_clickstate! {
        name: multi_click_separate_buttons,
        initial_state: ClickState::DoubleClick,
        initial_button: MouseButton::Left,
        input: WinitEvent::WindowEvent {
            event: WindowEvent::MouseInput {
                state: ElementState::Pressed,
                button: MouseButton::Right,
                device_id: DeviceId::dummy(),
            },
            window_id: WindowId::dummy(),
        },
        end_state: ClickState::Click,
        input_delay: Duration::ZERO,
    }

    test_process_binding! {
        name: process_binding_nomode_shiftmod_require_shift,
        binding: Binding { trigger: KEY, mods: ModifiersState::SHIFT, action: Action::from("\x1b[1;2D"), mode: BindingMode::empty(), notmode: BindingMode::empty() },
        triggers: true,
        mode: BindingMode::empty(),
        mods: ModifiersState::SHIFT,
    }

    test_process_binding! {
        name: process_binding_nomode_nomod_require_shift,
        binding: Binding { trigger: KEY, mods: ModifiersState::SHIFT, action: Action::from("\x1b[1;2D"), mode: BindingMode::empty(), notmode: BindingMode::empty() },
        triggers: false,
        mode: BindingMode::empty(),
        mods: ModifiersState::empty(),
    }

    test_process_binding! {
        name: process_binding_nomode_controlmod,
        binding: Binding { trigger: KEY, mods: ModifiersState::CONTROL, action: Action::from("\x1b[1;5D"), mode: BindingMode::empty(), notmode: BindingMode::empty() },
        triggers: true,
        mode: BindingMode::empty(),
        mods: ModifiersState::CONTROL,
    }

    test_process_binding! {
        name: process_binding_nomode_nomod_require_not_appcursor,
        binding: Binding { trigger: KEY, mods: ModifiersState::empty(), action: Action::from("\x1b[D"), mode: BindingMode::empty(), notmode: BindingMode::APP_CURSOR },
        triggers: true,
        mode: BindingMode::empty(),
        mods: ModifiersState::empty(),
    }

    test_process_binding! {
        name: process_binding_appcursormode_nomod_require_appcursor,
        binding: Binding { trigger: KEY, mods: ModifiersState::empty(), action: Action::from("\x1bOD"), mode: BindingMode::APP_CURSOR, notmode: BindingMode::empty() },
        triggers: true,
        mode: BindingMode::APP_CURSOR,
        mods: ModifiersState::empty(),
    }

    test_process_binding! {
        name: process_binding_nomode_nomod_require_appcursor,
        binding: Binding { trigger: KEY, mods: ModifiersState::empty(), action: Action::from("\x1bOD"), mode: BindingMode::APP_CURSOR, notmode: BindingMode::empty() },
        triggers: false,
        mode: BindingMode::empty(),
        mods: ModifiersState::empty(),
    }

    test_process_binding! {
        name: process_binding_appcursormode_appkeypadmode_nomod_require_appcursor,
        binding: Binding { trigger: KEY, mods: ModifiersState::empty(), action: Action::from("\x1bOD"), mode: BindingMode::APP_CURSOR, notmode: BindingMode::empty() },
        triggers: true,
        mode: BindingMode::APP_CURSOR | BindingMode::APP_KEYPAD,
        mods: ModifiersState::empty(),
    }

    test_process_binding! {
        name: process_binding_fail_with_extra_mods,
        binding: Binding { trigger: KEY, mods: ModifiersState::SUPER, action: Action::from("arst"), mode: BindingMode::empty(), notmode: BindingMode::empty() },
        triggers: false,
        mode: BindingMode::empty(),
        mods: ModifiersState::ALT | ModifiersState::SUPER,
    }
}
