//! State for displaying the terminal of a pane.

use glutin::surface::Rect as DamageRect;

use alacritty_terminal::event::{EventListener, OnResize};
use alacritty_terminal::grid::Dimensions;
use alacritty_terminal::term::Term;

use crate::config::UiConfig;
use crate::display::SizeInfo;
use crate::display::bell::VisualBell;
use crate::display::damage::DamageTracker;
use crate::display::hint::HintMatch;
use crate::event::SearchState;
use crate::layout::Rect;
use crate::message_bar::Message;

/// Cell size and padding shared by the terminals of all panes of a window.
#[derive(Debug, Copy, Clone, PartialEq)]
pub struct GridMetrics {
    pub cell_width: f32,
    pub cell_height: f32,

    /// Horizontal padding requested by the user.
    pub padding_x: f32,

    /// Vertical padding requested by the user.
    pub padding_y: f32,

    /// Whether the space which isn't filled by cells is spread evenly around them.
    pub dynamic_padding: bool,
}

impl GridMetrics {
    /// Size of a terminal filling an area of `width` by `height` pixels.
    pub fn size_info(&self, width: f32, height: f32) -> SizeInfo {
        SizeInfo::new(
            width,
            height,
            self.cell_width,
            self.cell_height,
            self.padding_x,
            self.padding_y,
            self.dynamic_padding,
        )
    }
}

/// Size of the terminal of a pane filling a rectangle of its window.
///
/// The message bar and the search bar are part of the pane showing them, so their lines aren't
/// available to its terminal.
pub fn pane_size_info(
    rect: Rect,
    metrics: &GridMetrics,
    message: Option<&Message>,
    search_active: bool,
) -> SizeInfo {
    let mut size_info = metrics.size_info(rect.width as f32, rect.height as f32);

    // Update number of column/lines in the viewport.
    let message_bar_lines = message.map_or(0, |m| m.text(&size_info).len());
    let search_lines = usize::from(search_active);
    size_info.reserve_lines(message_bar_lines + search_lines);

    size_info
}

/// Size of the terminal a new pane is created with.
///
/// The new pane becomes the active pane of its window, which makes room for the message shown
/// by the window. Its terminal is created with this room being reserved already, instead of
/// being resized for it right after its shell was started. The search of a new pane is never
/// active.
pub fn new_pane_size_info(
    rect: Rect,
    metrics: &GridMetrics,
    window_message: Option<&Message>,
) -> SizeInfo {
    pane_size_info(rect, metrics, window_message, false)
}

/// Check if a pane is drawn at all.
///
/// The tiles of a window which is too small for all of its panes can be empty. The content of
/// such a pane has no pixel of its own, so drawing it would paint over another pane.
pub fn pane_is_drawn(is_split: bool, tile: Rect) -> bool {
    !is_split || !tile.is_empty()
}

/// Check if a pane must be drawn clipped to its rectangle.
///
/// Only the pane of a window which isn't split is drawn like a window without panes, as long as
/// it fills the entire area of the window's panes.
pub(super) fn pane_is_clipped(is_split: bool, rect: Rect, pane_area: Rect) -> bool {
    is_split || rect != pane_area
}

/// Check if only the damaged parts of a frame are presented.
///
/// The damage of the panes doesn't cover the frames around them, so split windows are always
/// presented entirely. The same is true while damage is highlighted, to clear the highlights
/// of the previous frame.
pub(super) fn presents_damage(is_wayland: bool, debug_damage: bool, is_split: bool) -> bool {
    is_wayland && !debug_damage && !is_split
}

/// Check if a terminal must be resized to match the size of its pane.
fn needs_resize<D: Dimensions>(terminal: &D, size_info: &SizeInfo) -> bool {
    terminal.screen_lines() != size_info.screen_lines() || terminal.columns() != size_info.columns()
}

/// Convert damage of a pane to the coordinates of its window.
///
/// Both use the bottom-left corner as their origin.
fn pane_damage_to_window(mut damage: DamageRect, pane: Rect, window_height: u32) -> DamageRect {
    let pane_bottom = pane.y.saturating_add(pane.height);
    let offset_y = window_height.saturating_sub(pane_bottom);

    damage.x = damage.x.saturating_add(i32::try_from(pane.x).unwrap_or(i32::MAX));
    damage.y = damage.y.saturating_add(i32::try_from(offset_y).unwrap_or(i32::MAX));

    damage
}

/// State for displaying the terminal of a pane.
///
/// Every pane has its own state, so multiple panes can be drawn in the same frame.
pub struct PaneView {
    /// Rectangle of the pane inside of its window.
    rect: Rect,

    /// Size of the pane's terminal, with all coordinates being relative to the pane's rectangle.
    size_info: SizeInfo,

    /// Damage tracker for the pane, which always matches the dimensions of its terminal.
    pub damage_tracker: DamageTracker,

    pub visual_bell: VisualBell,

    /// UI cursor visibility for blinking.
    pub cursor_hidden: bool,

    /// Hint highlighted by the vi mode cursor.
    pub vi_highlighted_hint: Option<HintMatch>,

    /// Frames since hint highlight was created.
    pub(super) vi_highlighted_hint_age: usize,
}

impl PaneView {
    /// Create the view of a new pane, which must match the size its terminal is created with.
    pub fn new(rect: Rect, size_info: SizeInfo, config: &UiConfig) -> Self {
        let mut damage_tracker = DamageTracker::new(size_info.screen_lines(), size_info.columns());
        damage_tracker.debug = config.debug.highlight_damage;

        Self {
            visual_bell: VisualBell::from(&config.bell),
            damage_tracker,
            size_info,
            rect,
            vi_highlighted_hint_age: Default::default(),
            vi_highlighted_hint: Default::default(),
            cursor_hidden: Default::default(),
        }
    }

    /// Rectangle of the pane inside of its window.
    #[inline]
    pub fn rect(&self) -> Rect {
        self.rect
    }

    /// Size of the pane's terminal, with all coordinates being relative to the pane's rectangle.
    #[inline]
    pub fn size_info(&self) -> &SizeInfo {
        &self.size_info
    }

    /// Update to a new configuration.
    pub fn update_config(&mut self, config: &UiConfig) {
        self.damage_tracker.debug = config.debug.highlight_damage;
        self.visual_bell.update_config(&config.bell);
    }

    /// Reset all state which is outdated once a different pane was active.
    ///
    /// This must be called before the pane is drawn again.
    pub fn reset(&mut self) {
        self.vi_highlighted_hint = None;
        self.cursor_hidden = false;

        // Nothing of the previous frame can be reused.
        self.damage_tracker.frame().mark_fully_damaged();
    }

    /// Keep the entire pane damaged until its content is drawn.
    ///
    /// This must be called for every frame which is presented without the content of the pane,
    /// since nothing of such a frame can be reused by the next one.
    pub fn mark_undrawn(&mut self) {
        self.damage_tracker.frame().mark_fully_damaged();
        self.damage_tracker.next_frame().mark_fully_damaged();
    }

    /// Update the pane after a change to its window.
    ///
    /// The terminal must be the one of this pane, with `pty` being its PTY. The message is the
    /// one shown by this pane, which is `None` unless the pane hosts the window's message bar.
    ///
    /// Returns `true` if the size of the pane has changed.
    pub fn update<T: EventListener>(
        &mut self,
        terminal: &mut Term<T>,
        pty: &mut dyn OnResize,
        rect: Rect,
        metrics: &GridMetrics,
        message: Option<&Message>,
        search_state: &mut SearchState,
    ) -> bool {
        let search_active = search_state.history_index.is_some();
        let size_info = pane_size_info(rect, metrics, message, search_active);

        self.rect = rect;

        let resized = self.resize(terminal, pty, size_info);
        if resized {
            // Clear focused search match.
            search_state.clear_focused_match();
        }

        resized
    }

    /// Ensure the terminal has the size of its pane, which is assumed while drawing.
    pub fn sync_size<T: EventListener>(&mut self, terminal: &mut Term<T>, pty: &mut dyn OnResize) {
        self.resize(terminal, pty, self.size_info);
    }

    /// Damage of the current frame in the coordinates of the window.
    pub fn frame_damage(&self, window_height: u32) -> Vec<DamageRect> {
        let mut damage = self.damage_tracker.shape_frame_damage(self.size_info.into());
        for rect in &mut damage {
            *rect = pane_damage_to_window(*rect, self.rect, window_height);
        }
        damage
    }

    /// Resize the terminal with its PTY and damage tracking.
    ///
    /// This is the only place where any of them is resized, since they must always agree on the
    /// dimensions of the terminal.
    ///
    /// Returns `true` if the size of the pane has changed.
    fn resize<T: EventListener>(
        &mut self,
        terminal: &mut Term<T>,
        pty: &mut dyn OnResize,
        size_info: SizeInfo,
    ) -> bool {
        // Resize when terminal when its dimensions have changed.
        if needs_resize(terminal, &size_info) {
            // Resize PTY.
            pty.on_resize(size_info.into());

            // Resize terminal.
            terminal.resize(size_info);

            // Resize damage tracking.
            self.damage_tracker.resize(size_info.screen_lines(), size_info.columns());
        }

        let resized = size_info != self.size_info;
        self.size_info = size_info;

        resized
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    use alacritty_terminal::event::{VoidListener, WindowSize};
    use alacritty_terminal::index::{Column, Line, Point};
    use alacritty_terminal::term::LineDamageBounds;

    use crate::message_bar::{MessageBuffer, MessageType};

    const METRICS: GridMetrics = GridMetrics {
        cell_width: 10.,
        cell_height: 20.,
        padding_x: 0.,
        padding_y: 0.,
        dynamic_padding: false,
    };

    /// PTY recording the sizes it was resized to.
    #[derive(Default)]
    struct Pty(Vec<(u16, u16)>);

    impl OnResize for Pty {
        fn on_resize(&mut self, size: WindowSize) {
            self.0.push((size.num_cols, size.num_lines));
        }
    }

    /// Create a pane filling a rectangle, with its terminal and PTY.
    fn pane(rect: Rect) -> (PaneView, Term<VoidListener>, Pty) {
        let config = UiConfig::default();
        let size_info = pane_size_info(rect, &METRICS, None, false);

        let terminal = Term::new(config.term_options(), &size_info, VoidListener);
        let view = PaneView::new(rect, size_info, &config);

        (view, terminal, Pty::default())
    }

    fn message_buffer(text: &str) -> MessageBuffer {
        let mut message_buffer = MessageBuffer::default();
        message_buffer.push(Message::new(text.into(), MessageType::Warning));
        message_buffer
    }

    /// Ensure terminal and damage tracking of a pane agree with its size.
    fn assert_consistent(view: &mut PaneView, terminal: &Term<VoidListener>) {
        let (columns, lines) = (view.size_info().columns(), view.size_info().screen_lines());
        assert_eq!((terminal.columns(), terminal.screen_lines()), (columns, lines));

        // Damage of lines the tracker doesn't know about would be lost.
        assert_eq!(view.damage_tracker.tracked_lines(), [lines, lines]);
    }

    #[test]
    fn pane_filling_window_has_size_of_window() {
        let metrics = GridMetrics {
            cell_width: 9.,
            cell_height: 18.,
            padding_x: 5.,
            padding_y: 3.,
            dynamic_padding: true,
        };
        let rect = Rect::new(0, 0, 803, 601);

        let size_info = pane_size_info(rect, &metrics, None, false);

        // This is the size of a window without panes.
        assert_eq!(size_info, SizeInfo::new(803., 601., 9., 18., 5., 3., true));
        assert_eq!((size_info.columns(), size_info.screen_lines()), (88, 33));
        assert_eq!((size_info.padding_x(), size_info.padding_y()), (5., 3.));

        let metrics = GridMetrics { dynamic_padding: false, ..metrics };
        let size_info = pane_size_info(rect, &metrics, None, false);
        assert_eq!(size_info, SizeInfo::new(803., 601., 9., 18., 5., 3., false));
    }

    #[test]
    fn dynamic_padding_is_spread_inside_of_pane() {
        let metrics = GridMetrics {
            cell_width: 10.,
            cell_height: 20.,
            padding_x: 2.,
            padding_y: 2.,
            dynamic_padding: true,
        };

        // The space left by 20 columns and 5 lines is 6 by 10 pixels.
        let size_info = metrics.size_info(210., 114.);
        assert_eq!((size_info.columns(), size_info.screen_lines()), (20, 5));
        assert_eq!((size_info.padding_x(), size_info.padding_y()), (5., 7.));

        let metrics = GridMetrics { dynamic_padding: false, ..metrics };
        let size_info = metrics.size_info(210., 114.);
        assert_eq!((size_info.padding_x(), size_info.padding_y()), (2., 2.));
    }

    #[test]
    fn pane_size_depends_on_its_rectangle_only() {
        let size_info = pane_size_info(Rect::new(0, 0, 400, 300), &METRICS, None, false);
        assert_eq!((size_info.columns(), size_info.screen_lines()), (40, 15));
        assert_eq!((size_info.width(), size_info.height()), (400., 300.));

        // The position of the pane inside of its window doesn't matter.
        let moved = pane_size_info(Rect::new(400, 300, 400, 300), &METRICS, None, false);
        assert_eq!(moved, size_info);

        let size_info = pane_size_info(Rect::new(0, 0, 405, 139), &METRICS, None, false);
        assert_eq!((size_info.columns(), size_info.screen_lines()), (40, 6));
    }

    #[test]
    fn search_bar_reserves_line_of_pane() {
        let rect = Rect::new(0, 0, 400, 300);

        let size_info = pane_size_info(rect, &METRICS, None, true);

        assert_eq!((size_info.columns(), size_info.screen_lines()), (40, 14));
        assert_eq!(size_info.height(), 300.);
    }

    #[test]
    fn message_bar_reserves_lines_of_pane() {
        let rect = Rect::new(0, 0, 400, 300);

        // A short message fits into a single line.
        let buffer = message_buffer("short");
        let size_info = pane_size_info(rect, &METRICS, buffer.message(), false);
        assert_eq!(size_info.screen_lines(), 14);

        // The search bar is shown in addition to the message bar.
        let size_info = pane_size_info(rect, &METRICS, buffer.message(), true);
        assert_eq!(size_info.screen_lines(), 13);

        // The number of lines depends on the width of the pane showing the message.
        let buffer = message_buffer(&"long ".repeat(12));
        let size_info = pane_size_info(rect, &METRICS, buffer.message(), false);
        assert_eq!(size_info.screen_lines(), 13);

        let rect = Rect::new(0, 0, 200, 300);
        let narrow = pane_size_info(rect, &METRICS, buffer.message(), false);
        assert_eq!(narrow.screen_lines(), 11);
    }

    #[test]
    fn tiny_pane_keeps_minimum_grid() {
        let buffer = message_buffer("message");

        for rect in [Rect::new(0, 0, 1, 1), Rect::new(0, 0, 0, 0), Rect::new(9, 9, 15, 25)] {
            let size_info = pane_size_info(rect, &METRICS, buffer.message(), true);
            assert_eq!((size_info.columns(), size_info.screen_lines()), (2, 1));
        }
    }

    #[test]
    fn new_pane_is_created_with_room_for_message() {
        let rect = Rect::new(402, 2, 396, 296);
        let buffer = message_buffer("message");
        let config = UiConfig::default();
        let mut search_state = SearchState::default();

        // Spawn the shell of the new pane.
        let size_info = new_pane_size_info(rect, &METRICS, buffer.message());
        let mut terminal = Term::new(config.term_options(), &size_info, VoidListener);
        let mut view = PaneView::new(rect, size_info, &config);
        let mut pty = Pty::default();
        assert_eq!((size_info.columns(), size_info.screen_lines()), (39, 13));

        // The pane becomes the active one, which is the one showing the message.
        let message = buffer.message();
        assert!(!view.update(&mut terminal, &mut pty, rect, &METRICS, message, &mut search_state));

        // The shell never sees a size other than the final one.
        assert_eq!(pty.0, []);
        assert_consistent(&mut view, &terminal);

        // Without a message, the terminal fills the entire pane.
        let size_info = new_pane_size_info(rect, &METRICS, None);
        assert_eq!((size_info.columns(), size_info.screen_lines()), (39, 14));
        assert_eq!(size_info, pane_size_info(rect, &METRICS, None, false));
    }

    #[test]
    fn only_panes_with_pixels_of_their_own_are_drawn() {
        assert!(pane_is_drawn(true, Rect::new(0, 0, 400, 300)));
        assert!(pane_is_drawn(true, Rect::new(7, 9, 1, 1)));

        // The content of an empty tile reaches into the tile of another pane.
        assert!(!pane_is_drawn(true, Rect::new(7, 9, 0, 300)));
        assert!(!pane_is_drawn(true, Rect::new(7, 9, 400, 0)));
        assert!(!pane_is_drawn(true, Rect::new(0, 0, 0, 0)));

        // The pane of a window which isn't split is always drawn, like a window without panes.
        assert!(pane_is_drawn(false, Rect::new(0, 0, 400, 300)));
        assert!(pane_is_drawn(false, Rect::new(0, 0, 0, 300)));
        assert!(pane_is_drawn(false, Rect::new(0, 0, 0, 0)));
    }

    #[test]
    fn only_pane_filling_unsplit_window_is_drawn_unclipped() {
        let area = Rect::new(0, 0, 800, 600);

        // This is the path of a window without panes, which must not change.
        assert!(!pane_is_clipped(false, area, area));

        // Nothing may be drawn outside of a pane which doesn't fill the window.
        assert!(pane_is_clipped(false, Rect::new(0, 0, 800, 599), area));
        assert!(pane_is_clipped(false, Rect::new(1, 0, 799, 600), area));
        assert!(pane_is_clipped(false, Rect::new(2, 2, 796, 596), area));

        // Panes of a split window are always clipped, even if their rectangle is the entire
        // area, which happens when the window is too small for all of them.
        assert!(pane_is_clipped(true, Rect::new(2, 2, 396, 596), area));
        assert!(pane_is_clipped(true, area, area));
        assert!(pane_is_clipped(true, Rect::new(0, 0, 1, 1), Rect::new(0, 0, 1, 1)));
    }

    #[test]
    fn damage_is_only_presented_for_unsplit_window() {
        assert!(presents_damage(true, false, false));

        // The frames around the panes aren't part of any pane's damage.
        assert!(!presents_damage(true, false, true));

        // Highlights of the previous frame have to be cleared.
        assert!(!presents_damage(true, true, false));
        assert!(!presents_damage(true, true, true));

        // Partial presentation is limited to Wayland.
        assert!(!presents_damage(false, false, false));
        assert!(!presents_damage(false, true, true));
    }

    #[test]
    fn resize_is_only_needed_for_different_dimensions() {
        let size_info = |width, height| SizeInfo::new(width, height, 10., 20., 0., 0., false);
        let size = size_info(800., 480.);

        // Checking the size for every frame must never resize the PTY.
        assert!(!needs_resize(&size, &size));
        assert!(!needs_resize(&size_info(800., 480.), &size));

        // The same number of cells doesn't require a resize.
        assert!(!needs_resize(&size_info(805., 485.), &size));

        assert!(needs_resize(&size_info(800., 460.), &size));
        assert!(needs_resize(&size_info(790., 480.), &size));
        assert!(needs_resize(&size_info(400., 240.), &size));
        assert!(needs_resize(&size_info(810., 500.), &size));
    }

    #[test]
    fn new_pane_is_consistent() {
        let rect = Rect::new(30, 40, 400, 300);
        let (mut view, terminal, _) = pane(rect);

        assert_eq!(view.rect(), rect);
        assert_eq!((view.size_info().columns(), view.size_info().screen_lines()), (40, 15));
        assert_consistent(&mut view, &terminal);
    }

    #[test]
    fn update_resizes_terminal_pty_and_damage_tracking_together() {
        let (mut view, mut terminal, mut pty) = pane(Rect::new(0, 0, 400, 300));
        let mut search_state = SearchState::default();

        // Grow the pane.
        let rect = Rect::new(0, 0, 800, 600);
        assert!(view.update(&mut terminal, &mut pty, rect, &METRICS, None, &mut search_state));

        assert_eq!(view.rect(), rect);
        assert_eq!((view.size_info().columns(), view.size_info().screen_lines()), (80, 30));
        assert_eq!(pty.0, [(80, 30)]);
        assert_consistent(&mut view, &terminal);

        // Shrink the pane.
        let rect = Rect::new(0, 0, 200, 100);
        assert!(view.update(&mut terminal, &mut pty, rect, &METRICS, None, &mut search_state));

        assert_eq!(pty.0, [(80, 30), (20, 5)]);
        assert_consistent(&mut view, &terminal);
    }

    #[test]
    fn update_reserves_lines_of_terminal() {
        let rect = Rect::new(0, 0, 400, 300);
        let (mut view, mut terminal, mut pty) = pane(rect);
        let mut search_state = SearchState::default();

        // Start a search.
        search_state.history_index = Some(0);
        assert!(view.update(&mut terminal, &mut pty, rect, &METRICS, None, &mut search_state));
        assert_eq!(pty.0, [(40, 14)]);
        assert_consistent(&mut view, &terminal);

        // Show a message.
        let buffer = message_buffer("message");
        let message = buffer.message();
        assert!(view.update(&mut terminal, &mut pty, rect, &METRICS, message, &mut search_state));
        assert_eq!(pty.0, [(40, 14), (40, 13)]);
        assert_consistent(&mut view, &terminal);

        // Stop the search.
        search_state.history_index = None;
        assert!(view.update(&mut terminal, &mut pty, rect, &METRICS, message, &mut search_state));
        assert_eq!(pty.0, [(40, 14), (40, 13), (40, 14)]);
        assert_consistent(&mut view, &terminal);
    }

    #[test]
    fn update_clears_focused_match_of_resized_pane() {
        let rect = Rect::new(0, 0, 400, 300);
        let (mut view, mut terminal, mut pty) = pane(rect);
        let mut search_state = SearchState::default();
        let focused_match = Point::new(Line(0), Column(0))..=Point::new(Line(0), Column(3));

        // The match stays focused while the pane keeps its size.
        search_state.focus_match(focused_match.clone());
        assert!(!view.update(&mut terminal, &mut pty, rect, &METRICS, None, &mut search_state));
        assert_eq!(search_state.focused_match(), Some(&focused_match));

        // The match could be anywhere after a resize.
        let rect = Rect::new(0, 0, 405, 300);
        assert!(view.update(&mut terminal, &mut pty, rect, &METRICS, None, &mut search_state));
        assert_eq!(search_state.focused_match(), None);
    }

    #[test]
    fn update_without_change_keeps_everything() {
        let rect = Rect::new(0, 0, 400, 300);
        let (mut view, mut terminal, mut pty) = pane(rect);
        let mut search_state = SearchState::default();

        // Finish the first frame, which is always damaged.
        let size_info: SizeInfo<u32> = (*view.size_info()).into();
        view.damage_tracker.swap_damage();
        assert_eq!(view.damage_tracker.shape_frame_damage(size_info), []);

        assert!(!view.update(&mut terminal, &mut pty, rect, &METRICS, None, &mut search_state));
        view.sync_size(&mut terminal, &mut pty);

        // Neither is the shell notified, nor the frame damaged.
        assert_eq!(pty.0, []);
        assert_eq!(view.damage_tracker.shape_frame_damage(size_info), []);
    }

    #[test]
    fn update_without_dimension_change_keeps_pty() {
        let (mut view, mut terminal, mut pty) = pane(Rect::new(0, 0, 400, 300));
        let mut search_state = SearchState::default();

        // A few more pixels don't add any cells.
        let rect = Rect::new(0, 0, 405, 310);
        assert!(view.update(&mut terminal, &mut pty, rect, &METRICS, None, &mut search_state));

        assert_eq!(pty.0, []);
        assert_eq!((view.size_info().width(), view.size_info().height()), (405., 310.));
        assert_consistent(&mut view, &terminal);

        // Moving the pane doesn't change its size.
        let rect = Rect::new(50, 60, 405, 310);
        assert!(!view.update(&mut terminal, &mut pty, rect, &METRICS, None, &mut search_state));

        assert_eq!(view.rect(), rect);
        assert_eq!(pty.0, []);
    }

    #[test]
    fn sync_size_recovers_terminal_of_different_size() {
        let (mut view, _, mut pty) = pane(Rect::new(0, 0, 400, 300));

        // Terminal which doesn't have the dimensions of the pane.
        let size_info = SizeInfo::new(800., 600., 10., 20., 0., 0., false);
        let config = UiConfig::default();
        let mut terminal = Term::new(config.term_options(), &size_info, VoidListener);

        view.sync_size(&mut terminal, &mut pty);

        assert_eq!(pty.0, [(40, 15)]);
        assert_consistent(&mut view, &terminal);
    }

    #[test]
    fn resize_damages_entire_pane() {
        let (mut view, mut terminal, mut pty) = pane(Rect::new(0, 0, 400, 300));
        let mut search_state = SearchState::default();
        view.damage_tracker.swap_damage();

        let rect = Rect::new(0, 0, 200, 100);
        assert!(view.update(&mut terminal, &mut pty, rect, &METRICS, None, &mut search_state));

        let size_info: SizeInfo<u32> = (*view.size_info()).into();
        let damage = view.damage_tracker.shape_frame_damage(size_info);
        assert_eq!(damage, [DamageRect::new(0, 0, 200, 100)]);
    }

    #[test]
    fn reset_shows_cursor_and_damages_entire_pane() {
        let (mut view, ..) = pane(Rect::new(0, 0, 400, 300));
        view.damage_tracker.swap_damage();
        view.cursor_hidden = true;

        view.reset();

        assert!(!view.cursor_hidden);
        assert_eq!(view.frame_damage(300), [DamageRect::new(0, 0, 400, 300)]);
    }

    #[test]
    fn pane_stays_damaged_until_it_is_drawn() {
        let (mut view, ..) = pane(Rect::new(0, 0, 400, 300));
        view.damage_tracker.swap_damage();
        assert_eq!(view.frame_damage(300), []);

        // Frames presented without the content of the pane, like the ones of a pane which has
        // no room for any of its cells.
        for _ in 0..3 {
            view.mark_undrawn();
            assert_eq!(view.frame_damage(300), [DamageRect::new(0, 0, 400, 300)]);
            view.damage_tracker.swap_damage();
        }

        // The first frame with the content of the pane can't reuse anything.
        assert_eq!(view.frame_damage(300), [DamageRect::new(0, 0, 400, 300)]);
        view.damage_tracker.swap_damage();

        // The frame after it is the first one which is only damaged by changes.
        assert_eq!(view.frame_damage(300), []);
    }

    #[test]
    fn frame_damage_of_pane_filling_window_is_unchanged() {
        let (mut view, ..) = pane(Rect::new(0, 0, 400, 300));
        view.damage_tracker.swap_damage();
        view.damage_tracker.frame().damage_line(LineDamageBounds::new(2, 3, 5));

        let size_info: SizeInfo<u32> = (*view.size_info()).into();
        let damage = view.damage_tracker.shape_frame_damage(size_info);
        assert_eq!(damage.len(), 1);

        assert_eq!(view.frame_damage(300), damage);
    }

    #[test]
    fn frame_damage_is_moved_to_position_of_pane() {
        // Pane in the top-right corner of a window with 800 by 600 pixels.
        let (mut view, ..) = pane(Rect::new(400, 0, 400, 300));
        assert_eq!(view.frame_damage(600), [DamageRect::new(400, 300, 400, 300)]);

        view.damage_tracker.swap_damage();
        view.damage_tracker.frame().damage_line(LineDamageBounds::new(2, 3, 5));
        let size_info: SizeInfo<u32> = (*view.size_info()).into();
        let local = view.damage_tracker.shape_frame_damage(size_info)[0];

        let damage = view.frame_damage(600);
        let expected = DamageRect::new(local.x + 400, local.y + 300, local.width, local.height);
        assert_eq!(damage, [expected]);

        // Pane in the bottom-left corner, which is the origin of the damage.
        let (view, ..) = pane(Rect::new(0, 300, 400, 300));
        assert_eq!(view.frame_damage(600), [DamageRect::new(0, 0, 400, 300)]);
    }

    #[test]
    fn frame_damage_of_pane_outside_of_window_never_overflows() {
        let damage = DamageRect::new(i32::MAX - 1, 5, 10, 10);

        let moved = pane_damage_to_window(damage, Rect::new(u32::MAX, 0, 10, 10), u32::MAX);
        assert_eq!(moved, DamageRect::new(i32::MAX, i32::MAX, 10, 10));

        // A pane below its window is never moved to a negative position.
        let moved = pane_damage_to_window(damage, Rect::new(0, 500, 10, 10), 100);
        assert_eq!(moved, DamageRect::new(i32::MAX - 1, 5, 10, 10));

        let moved = pane_damage_to_window(damage, Rect::new(0, u32::MAX, 10, u32::MAX), 100);
        assert_eq!(moved, DamageRect::new(i32::MAX - 1, 5, 10, 10));
    }
}
