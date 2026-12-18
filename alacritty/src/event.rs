//! Process window events.

use crate::ConfigMonitor;
use glutin::config::GetGlConfig;
use std::borrow::Cow;
use std::cmp::min;
use std::collections::{HashMap, HashSet, VecDeque};
use std::error::Error;
use std::ffi::OsStr;
use std::fmt::Debug;
#[cfg(unix)]
use std::os::unix::net::UnixStream;
use std::path::PathBuf;
use std::rc::Rc;
#[cfg(unix)]
use std::sync::Arc;
use std::time::{Duration, Instant};
use std::{env, f32, mem};

use ahash::RandomState;
use crossfont::Size as FontSize;
use glutin::config::Config as GlutinConfig;
use glutin::display::GetGlDisplay;
use log::{debug, error, info, warn};
use winit::application::ApplicationHandler;
use winit::event::{
    ElementState, Event as WinitEvent, Ime, Modifiers, MouseButton, StartCause,
    Touch as TouchEvent, WindowEvent,
};
use winit::event_loop::{ActiveEventLoop, ControlFlow, DeviceEvents, EventLoop, EventLoopProxy};
use winit::raw_window_handle::HasDisplayHandle;
use winit::window::{CursorIcon, WindowId};

use alacritty_terminal::event::{Event as TerminalEvent, EventListener, Notify};
use alacritty_terminal::event_loop::Notifier;
use alacritty_terminal::grid::{BidirectionalIterator, Dimensions, Scroll};
use alacritty_terminal::index::{Boundary, Column, Direction, Line, Point, Side};
use alacritty_terminal::selection::{Selection, SelectionType};
use alacritty_terminal::term::cell::Flags;
use alacritty_terminal::term::search::{Match, RegexSearch};
use alacritty_terminal::term::{self, ClipboardType, Term, TermMode};
use alacritty_terminal::vte::ansi::NamedColor;

use crate::batch::{PaneEvent, Route};
#[cfg(unix)]
use crate::cli::{IpcConfig, ParsedOptions};
use crate::cli::{Options as CliOptions, WindowOptions};
use crate::clipboard::Clipboard;
use crate::config::ui_config::{HintAction, HintInternalAction};
use crate::config::{self, UiConfig};
use crate::daemon::spawn_daemon;
use crate::display::color::Rgb;
use crate::display::hint::HintMatch;
use crate::display::window::{ImeInhibitor, Window};
use crate::display::{Display, PaneView, Preedit, SizeInfo};
use crate::input::{self, ActionContext as _, FONT_SIZE_STEP};
use crate::layout::{Layout, PaneHit, Rect};
use crate::logging::{LOG_TARGET_CONFIG, LOG_TARGET_WINIT};
#[cfg(target_os = "macos")]
use crate::macos;
use crate::message_bar::{Message, MessageBuffer};
#[cfg(not(windows))]
use crate::pane::PaneChild;
use crate::pane::{PaneId, PaneOp, clipboard_access_allowed, pane_is_focused};
#[cfg(unix)]
use crate::polling::ipc::{self, SocketReply};
use crate::scheduler::{Scheduler, TimerId, Topic};
use crate::window_context::WindowContext;

/// Duration after the last user input until an unlimited search is performed.
pub const TYPING_SEARCH_DELAY: Duration = Duration::from_millis(500);

/// Maximum number of lines for the blocking search while still typing the search regex.
const MAX_SEARCH_WHILE_TYPING: Option<usize> = Some(1000);

/// Maximum number of search terms stored in the history.
const MAX_SEARCH_HISTORY_SIZE: usize = 255;

/// Touch zoom speed.
const TOUCH_ZOOM_FACTOR: f32 = 0.01;

/// Cooldown between invocations of the bell command.
const BELL_CMD_COOLDOWN: Duration = Duration::from_millis(100);

/// The event processor.
///
/// Stores some state from received events and dispatches actions when they are
/// triggered.
pub struct Processor {
    pub config_monitor: Option<ConfigMonitor>,

    clipboard: Clipboard,
    scheduler: Scheduler,
    initial_window_options: Option<WindowOptions>,
    initial_window_error: Option<Box<dyn Error>>,
    windows: HashMap<WindowId, WindowContext, RandomState>,

    /// Windows in the order they were created in, which is the order of cycling through them.
    window_order: Vec<WindowId>,
    proxy: EventLoopProxy<Event>,
    gl_config: Option<GlutinConfig>,
    #[cfg(unix)]
    global_ipc_options: ParsedOptions,
    cli_options: CliOptions,
    config: Rc<UiConfig>,
}

impl Processor {
    /// Create a new event processor.
    pub fn new(
        config: UiConfig,
        cli_options: CliOptions,
        event_loop: &EventLoop<Event>,
    ) -> Processor {
        let proxy = event_loop.create_proxy();
        let scheduler = Scheduler::new(proxy.clone());
        let initial_window_options = Some(cli_options.window_options.clone());

        // Disable all device events, since we don't care about them.
        event_loop.listen_device_events(DeviceEvents::Never);

        // SAFETY: Since this takes a pointer to the winit event loop, it MUST be dropped first,
        // which is done in `loop_exiting`.
        let clipboard = unsafe { Clipboard::new(event_loop.display_handle().unwrap().as_raw()) };

        // Create a config monitor.
        //
        // The monitor watches the config file for changes and reloads it. Pending
        // config changes are processed in the main loop.
        let mut config_monitor = None;
        if config.live_config_reload() {
            config_monitor =
                ConfigMonitor::new(config.config_paths.clone(), event_loop.create_proxy());
        }

        Processor {
            initial_window_options,
            initial_window_error: None,
            cli_options,
            proxy,
            scheduler,
            gl_config: None,
            config: Rc::new(config),
            clipboard,
            windows: Default::default(),
            window_order: Default::default(),
            #[cfg(unix)]
            global_ipc_options: Default::default(),
            config_monitor,
        }
    }

    /// Create initial window and load GL platform.
    ///
    /// This will initialize the OpenGL Api and pick a config that
    /// will be used for the rest of the windows.
    pub fn create_initial_window(
        &mut self,
        event_loop: &ActiveEventLoop,
        window_options: WindowOptions,
    ) -> Result<(), Box<dyn Error>> {
        let window_context = WindowContext::initial(
            event_loop,
            self.proxy.clone(),
            self.config.clone(),
            window_options,
        )?;

        self.gl_config = Some(window_context.display.gl_context().config());
        self.window_order.push(window_context.id());
        self.windows.insert(window_context.id(), window_context);

        Ok(())
    }

    /// Create a new terminal window.
    pub fn create_window(
        &mut self,
        event_loop: &ActiveEventLoop,
        options: WindowOptions,
    ) -> Result<(), Box<dyn Error>> {
        let gl_config = self.gl_config.as_ref().unwrap();

        // Override config with CLI/IPC options.
        let mut config_overrides = options.config_overrides();
        #[cfg(unix)]
        config_overrides.extend_from_slice(&self.global_ipc_options);
        let mut config = self.config.clone();
        config = config_overrides.override_config_rc(config);

        let window_context = WindowContext::additional(
            gl_config,
            event_loop,
            self.proxy.clone(),
            config,
            options,
            config_overrides,
        )?;

        self.window_order.push(window_context.id());
        self.windows.insert(window_context.id(), window_context);
        Ok(())
    }

    /// Run the event loop.
    ///
    /// The result is exit code generate from the loop.
    pub fn run(&mut self, event_loop: EventLoop<Event>) -> Result<(), Box<dyn Error>> {
        let result = event_loop.run_app(self);
        match self.initial_window_error.take() {
            Some(initial_window_error) => Err(initial_window_error),
            _ => result.map_err(Into::into),
        }
    }

    /// Close a window with all of its panes.
    fn remove_window(&mut self, event_loop: &ActiveEventLoop, window_id: WindowId) {
        let window_context = match self.windows.remove(&window_id) {
            Some(window_context) => window_context,
            None => return,
        };
        self.window_order.retain(|id| *id != window_id);

        // Unschedule pending events.
        self.scheduler.unschedule_window(window_context.id());

        // Shutdown if no more terminals are open.
        if self.windows.is_empty() && !self.cli_options.daemon {
            // Write ref tests of last window to disk.
            if self.config.debug.ref_test {
                window_context.write_ref_test_results();
            }

            event_loop.exit();
        }
    }

    /// Check if an event is irrelevant and can be skipped.
    fn skip_window_event(event: &WindowEvent) -> bool {
        matches!(
            event,
            WindowEvent::KeyboardInput { is_synthetic: true, .. }
                | WindowEvent::ActivationTokenDone { .. }
                | WindowEvent::DoubleTapGesture { .. }
                | WindowEvent::TouchpadPressure { .. }
                | WindowEvent::RotationGesture { .. }
                | WindowEvent::CursorEntered { .. }
                | WindowEvent::PinchGesture { .. }
                | WindowEvent::AxisMotion { .. }
                | WindowEvent::PanGesture { .. }
                | WindowEvent::HoveredFileCancelled
                | WindowEvent::Destroyed
                | WindowEvent::ThemeChanged(_)
                | WindowEvent::HoveredFile(_)
                | WindowEvent::Moved(_)
        )
    }
}

impl ApplicationHandler<Event> for Processor {
    fn resumed(&mut self, _event_loop: &ActiveEventLoop) {}

    fn new_events(&mut self, event_loop: &ActiveEventLoop, cause: StartCause) {
        if cause != StartCause::Init {
            return;
        }

        #[cfg(target_os = "macos")]
        macos::add_window_menu();

        if self.cli_options.daemon {
            return;
        }

        if let Some(window_options) = self.initial_window_options.take() {
            if let Err(err) = self.create_initial_window(event_loop, window_options) {
                self.initial_window_error = Some(err);
                event_loop.exit();
                return;
            }
        }

        info!("Initialisation complete");
    }

    fn window_event(
        &mut self,
        _event_loop: &ActiveEventLoop,
        window_id: WindowId,
        event: WindowEvent,
    ) {
        if self.config.debug.print_events {
            info!(target: LOG_TARGET_WINIT, "{event:?}");
        }

        // Ignore all events we do not care about.
        if Self::skip_window_event(&event) {
            return;
        }

        let window_context = match self.windows.get_mut(&window_id) {
            Some(window_context) => window_context,
            None => return,
        };

        let is_redraw = matches!(event, WindowEvent::RedrawRequested);

        window_context.handle_event(
            #[cfg(target_os = "macos")]
            _event_loop,
            &self.proxy,
            &mut self.clipboard,
            &mut self.scheduler,
            WinitEvent::WindowEvent { window_id, event },
        );

        if is_redraw {
            window_context.draw(&mut self.scheduler);
        }
    }

    fn user_event(&mut self, event_loop: &ActiveEventLoop, event: Event) {
        if self.config.debug.print_events {
            info!(target: LOG_TARGET_WINIT, "{event:?}");
        }

        let pane_id = event.pane_id;

        // Terminal events are only valid for the pane they originate from.
        if pane_id.is_none() && matches!(event.payload, EventType::Terminal(_)) {
            debug!("Ignoring terminal event without pane");
            return;
        }

        // Handle events which don't mandate the WindowId.
        match (event.payload, event.window_id.as_ref()) {
            // Process IPC config update.
            #[cfg(unix)]
            (EventType::IpcConfig(ipc_config), window_id) => {
                // Try and parse options as toml.
                let mut options = ParsedOptions::from_options(&ipc_config.options);

                // Override IPC config for each window with matching ID.
                for (_, window_context) in self
                    .windows
                    .iter_mut()
                    .filter(|(id, _)| window_id.is_none() || window_id == Some(*id))
                {
                    if ipc_config.reset {
                        window_context.reset_window_config(self.config.clone());
                    } else {
                        window_context.add_window_config(self.config.clone(), &options);
                    }
                }

                // Persist global options for future windows.
                if window_id.is_none() {
                    if ipc_config.reset {
                        self.global_ipc_options.clear();
                    } else {
                        self.global_ipc_options.append(&mut options);
                    }
                }
            },
            // Process IPC config requests.
            #[cfg(unix)]
            (EventType::IpcGetConfig(stream), window_id) => {
                // Get the config for the requested window ID.
                let config = match self.windows.iter().find(|(id, _)| window_id == Some(*id)) {
                    Some((_, window_context)) => window_context.config(),
                    None => &self.global_ipc_options.override_config_rc(self.config.clone()),
                };

                // Convert config to JSON format.
                let config_json = match serde_json::to_string(&config) {
                    Ok(config_json) => config_json,
                    Err(err) => {
                        error!("Failed config serialization: {err}");
                        return;
                    },
                };

                // Send JSON config to the socket.
                if let Ok(mut stream) = stream.try_clone() {
                    ipc::send_reply(&mut stream, SocketReply::GetConfig(config_json));
                }
            },
            (EventType::ConfigReload(path), _) => {
                // Clear config logs from message bar for all terminals.
                for window_context in self.windows.values_mut() {
                    if !window_context.message_buffer.is_empty() {
                        window_context.message_buffer.remove_target(LOG_TARGET_CONFIG);
                        window_context.display.pending_update.dirty = true;
                    }
                }

                // Load config and update each terminal.
                if let Ok(config) = config::reload(&path, &mut self.cli_options) {
                    self.config = Rc::new(config);

                    // Restart config monitor if imports changed.
                    if let Some(monitor) = self.config_monitor.take() {
                        let paths = &self.config.config_paths;
                        self.config_monitor = if monitor.needs_restart(paths) {
                            monitor.shutdown();
                            ConfigMonitor::new(paths.clone(), self.proxy.clone())
                        } else {
                            Some(monitor)
                        };
                    }

                    for window_context in self.windows.values_mut() {
                        window_context.update_config(self.config.clone());
                    }
                }
            },
            // Create a new terminal window.
            (EventType::CreateWindow(options), _) => {
                // XXX Ensure that no context is current when creating a new window,
                // otherwise it may lock the backing buffer of the
                // surface of current context when asking
                // e.g. EGL on Wayland to create a new context.
                for window_context in self.windows.values_mut() {
                    window_context.display.make_not_current();
                }

                if self.gl_config.is_none() {
                    // Handle initial window creation in daemon mode.
                    if let Err(err) = self.create_initial_window(event_loop, options) {
                        self.initial_window_error = Some(err);
                        event_loop.exit();
                    }
                } else if let Err(err) = self.create_window(event_loop, options) {
                    error!("Could not open window: {err:?}");
                }
            },
            // Shutdown all windows.
            #[cfg(unix)]
            (EventType::Shutdown, _) => event_loop.exit(),
            // Process events affecting all windows.
            (payload, None) => {
                let event = WinitEvent::UserEvent(Event::new(payload, None));
                for window_context in self.windows.values_mut() {
                    window_context.handle_event(
                        #[cfg(target_os = "macos")]
                        event_loop,
                        &self.proxy,
                        &mut self.clipboard,
                        &mut self.scheduler,
                        event.clone(),
                    );
                }
            },
            (EventType::Terminal(TerminalEvent::Wakeup), Some(window_id)) => {
                // Every pane of a window is visible, so only wakeups from panes which have been
                // closed already are ignored.
                let window_context = self
                    .windows
                    .get_mut(window_id)
                    .filter(|window| pane_id.is_some_and(|pane_id| window.has_pane(pane_id)));
                if let Some(window_context) = window_context {
                    window_context.dirty = true;
                    if window_context.display.window.has_frame {
                        window_context.display.window.request_redraw();
                    }
                }
            },
            (EventType::Terminal(TerminalEvent::ChildExit(_)), Some(window_id)) => {
                if let (Some(window_context), Some(pane_id)) =
                    (self.windows.get_mut(window_id), pane_id)
                {
                    window_context.mark_pane_exited(pane_id);
                }
            },
            (EventType::Terminal(TerminalEvent::Exit), Some(window_id)) => {
                let (window_context, pane_id) = match (self.windows.get_mut(window_id), pane_id) {
                    (Some(window_context), Some(pane_id)) => (window_context, pane_id),
                    _ => return,
                };

                // Remove the pane of the closed terminal, keeping the window open while it still
                // has other panes.
                let close_window = window_context.handle_pane_exit(
                    #[cfg(target_os = "macos")]
                    event_loop,
                    &self.proxy,
                    &mut self.clipboard,
                    &mut self.scheduler,
                    pane_id,
                );

                if close_window {
                    self.remove_window(event_loop, *window_id);
                }
            },
            (EventType::CloseWindow, Some(window_id)) => {
                self.remove_window(event_loop, *window_id);
            },
            // Focus the window next to the one which requested it.
            (EventType::FocusWindow(direction), Some(window_id)) => {
                let target = cycle_neighbor(&self.window_order, *window_id, direction)
                    .and_then(|window_id| self.windows.get(&window_id));

                if let Some(window_context) = target {
                    let window = &window_context.display.window;

                    // A minimized window can't be focused, so it is restored first.
                    window.set_minimized(false);
                    window.focus_window();
                }
            },
            // NOTE: This event bypasses batching to minimize input latency.
            (EventType::Frame, Some(window_id)) => {
                if let Some(window_context) = self.windows.get_mut(window_id) {
                    window_context.display.window.has_frame = true;
                    if window_context.dirty {
                        window_context.display.window.request_redraw();
                    }
                }
            },
            (payload, Some(window_id)) => {
                if let Some(window_context) = self.windows.get_mut(window_id) {
                    window_context.handle_event(
                        #[cfg(target_os = "macos")]
                        event_loop,
                        &self.proxy,
                        &mut self.clipboard,
                        &mut self.scheduler,
                        WinitEvent::UserEvent(Event {
                            window_id: Some(*window_id),
                            pane_id,
                            payload,
                        }),
                    );
                }
            },
        };
    }

    fn about_to_wait(&mut self, event_loop: &ActiveEventLoop) {
        if self.config.debug.print_events {
            info!(target: LOG_TARGET_WINIT, "About to wait");
        }

        // Dispatch event to all windows.
        for window_context in self.windows.values_mut() {
            window_context.handle_event(
                #[cfg(target_os = "macos")]
                event_loop,
                &self.proxy,
                &mut self.clipboard,
                &mut self.scheduler,
                WinitEvent::AboutToWait,
            );
        }

        // Update the scheduler after event processing to ensure
        // the event loop deadline is as accurate as possible.
        let control_flow = match self.scheduler.update() {
            Some(instant) => ControlFlow::WaitUntil(instant),
            None => ControlFlow::Wait,
        };
        event_loop.set_control_flow(control_flow);
    }

    fn exiting(&mut self, _event_loop: &ActiveEventLoop) {
        if self.config.debug.print_events {
            info!("Exiting the event loop");
        }

        match self.gl_config.take().map(|config| config.display()) {
            #[cfg(not(target_os = "macos"))]
            Some(glutin::display::Display::Egl(display)) => {
                // Ensure that all the windows are dropped, so the destructors for
                // Renderer and contexts ran.
                self.windows.clear();

                // SAFETY: the display is being destroyed after destroying all the
                // windows, thus no attempt to access the EGL state will be made.
                unsafe {
                    display.terminate();
                }
            },
            _ => (),
        }

        // SAFETY: The clipboard must be dropped before the event loop, so use the nop clipboard
        // as a safe placeholder.
        self.clipboard = Clipboard::new_nop();
    }
}

/// Alacritty events.
#[derive(Debug, Clone)]
pub struct Event {
    /// Limit event to a specific window.
    window_id: Option<WindowId>,

    /// Limit event to a specific pane of the window.
    pane_id: Option<PaneId>,

    /// Event payload.
    payload: EventType,
}

impl Event {
    pub fn new<I: Into<Option<WindowId>>>(payload: EventType, window_id: I) -> Self {
        Self { window_id: window_id.into(), pane_id: None, payload }
    }

    /// Create an event for a specific pane of a window.
    pub fn for_pane(payload: EventType, window_id: WindowId, pane_id: PaneId) -> Self {
        Self { window_id: Some(window_id), pane_id: Some(pane_id), payload }
    }
}

impl From<Event> for WinitEvent<Event> {
    fn from(event: Event) -> Self {
        WinitEvent::UserEvent(event)
    }
}

impl PaneEvent for WinitEvent<Event> {
    fn route(&self) -> Route {
        match self {
            WinitEvent::UserEvent(Event { pane_id: Some(pane_id), .. }) => Route::Pane(*pane_id),
            // Terminal events must never be handled by a pane they don't originate from.
            WinitEvent::UserEvent(Event { payload: EventType::Terminal(_), .. }) => Route::Discard,
            // Timers are always scheduled for the pane they belong to.
            WinitEvent::UserEvent(Event {
                payload:
                    EventType::Scroll(_)
                    | EventType::SearchNext
                    | EventType::BlinkCursor
                    | EventType::BlinkCursorTimeout,
                ..
            }) => Route::Discard,
            _ => Route::Active,
        }
    }
}

/// Alacritty events.
#[derive(Debug, Clone)]
pub enum EventType {
    Terminal(TerminalEvent),
    ConfigReload(PathBuf),
    Message(Message),
    Scroll(Scroll),
    CreateWindow(WindowOptions),
    #[cfg(unix)]
    IpcConfig(IpcConfig),
    #[cfg(unix)]
    IpcGetConfig(Arc<UnixStream>),
    BlinkCursor,
    BlinkCursorTimeout,
    SearchNext,
    CloseWindow,
    FocusWindow(CycleDirection),
    #[cfg(unix)]
    Shutdown,
    Frame,
}

/// Direction of cycling through the windows of the process.
#[derive(Debug, Copy, Clone, PartialEq, Eq)]
pub enum CycleDirection {
    Next,
    Previous,
}

/// Item next to `current` in a direction, wrapping around at both ends.
///
/// Returns `None` if there is no other item, or `current` is missing.
fn cycle_neighbor<T: Copy + PartialEq>(
    items: &[T],
    current: T,
    direction: CycleDirection,
) -> Option<T> {
    let index = items.iter().position(|item| *item == current)?;
    let offset = match direction {
        CycleDirection::Next => 1,
        CycleDirection::Previous => items.len() - 1,
    };

    Some(items[(index + offset) % items.len()]).filter(|neighbor| *neighbor != current)
}

impl EventType {
    /// Check if this event must be ignored by panes which aren't active.
    ///
    /// Timers are unscheduled when their pane is left, but events which were emitted already can
    /// still arrive afterwards.
    fn requires_active_pane(&self) -> bool {
        matches!(self, Self::Scroll(_) | Self::SearchNext)
    }
}

impl From<TerminalEvent> for EventType {
    fn from(event: TerminalEvent) -> Self {
        Self::Terminal(event)
    }
}

/// Regex search state.
pub struct SearchState {
    /// Search direction.
    pub direction: Direction,

    /// Current position in the search history.
    pub history_index: Option<usize>,

    /// Change in display offset since the beginning of the search.
    display_offset_delta: i32,

    /// Search origin in viewport coordinates relative to original display offset.
    origin: Point,

    /// Focused match during active search.
    focused_match: Option<Match>,

    /// Search regex and history.
    ///
    /// During an active search, the first element is the user's current input.
    ///
    /// While going through history, the [`SearchState::history_index`] will point to the element
    /// in history which is currently being previewed.
    history: VecDeque<String>,

    /// Compiled search automatons.
    dfas: Option<RegexSearch>,
}

impl SearchState {
    /// Search regex text if a search is active.
    pub fn regex(&self) -> Option<&String> {
        self.history_index.and_then(|index| self.history.get(index))
    }

    /// Direction of the search from the search origin.
    pub fn direction(&self) -> Direction {
        self.direction
    }

    /// Focused match during vi-less search.
    pub fn focused_match(&self) -> Option<&Match> {
        self.focused_match.as_ref()
    }

    /// Clear the focused match.
    pub fn clear_focused_match(&mut self) {
        self.focused_match = None;
    }

    /// Focus a match, like a search finding it.
    #[cfg(test)]
    pub fn focus_match(&mut self, focused_match: Match) {
        self.focused_match = Some(focused_match);
    }

    /// Active search dfas.
    pub fn dfas(&mut self) -> Option<&mut RegexSearch> {
        self.dfas.as_mut()
    }

    /// Search regex text if a search is active.
    fn regex_mut(&mut self) -> Option<&mut String> {
        self.history_index.and_then(move |index| self.history.get_mut(index))
    }
}

impl Default for SearchState {
    fn default() -> Self {
        Self {
            direction: Direction::Right,
            display_offset_delta: Default::default(),
            focused_match: Default::default(),
            history_index: Default::default(),
            history: Default::default(),
            origin: Default::default(),
            dfas: Default::default(),
        }
    }
}

/// Cell the vi mode cursor returns to once its search is stopped.
///
/// This is the origin of the search, which doesn't have to be a cell of the grid: It is a line
/// above the grid for a search which was started in its topmost line, and the terminal might
/// have lost lines or columns since. The line and the column are moved into the grid
/// independently, so neither of them is changed without being out of bounds itself.
fn search_origin_in_grid<D: Dimensions>(dimensions: &D, origin: Point) -> Point {
    let line = origin.line.grid_clamp(dimensions, Boundary::Grid);
    let column = min(origin.column, dimensions.last_column());

    Point::new(line, column)
}

/// Vi inline search state.
pub struct InlineSearchState {
    /// Whether inline search is currently waiting for search character input.
    pub char_pending: bool,
    pub character: Option<char>,

    direction: Direction,
    stop_short: bool,
}

impl Default for InlineSearchState {
    fn default() -> Self {
        Self {
            direction: Direction::Right,
            char_pending: Default::default(),
            stop_short: Default::default(),
            character: Default::default(),
        }
    }
}

pub struct ActionContext<'a, N, T> {
    pub pane_id: PaneId,
    pub is_active_pane: bool,
    pub window_focused: &'a mut bool,
    pub pane_ops: &'a mut Vec<PaneOp>,
    pub title: &'a mut Option<String>,
    pub notifier: &'a mut N,
    pub terminal: &'a mut Term<T>,
    pub clipboard: &'a mut Clipboard,
    pub mouse: &'a mut Mouse,
    pub touch: &'a mut TouchPurpose,
    pub modifiers: &'a mut Modifiers,
    pub display: &'a mut Display,

    /// State for displaying the terminal of the pane.
    pub view: &'a mut PaneView,
    pub message_buffer: &'a mut MessageBuffer,
    pub config: &'a UiConfig,
    pub cursor_blink_timed_out: &'a mut bool,
    pub prev_bell_cmd: &'a mut Option<Instant>,
    #[cfg(target_os = "macos")]
    pub event_loop: &'a ActiveEventLoop,
    pub event_proxy: &'a EventLoopProxy<Event>,
    pub scheduler: &'a mut Scheduler,
    pub search_state: &'a mut SearchState,
    pub inline_search_state: &'a mut InlineSearchState,

    /// Arrangement of the window's panes.
    pub layout: &'a Layout,
    pub dirty: &'a mut bool,
    pub occluded: &'a mut bool,
    pub preserve_title: bool,
    /// Process running inside the PTY of the pane.
    #[cfg(not(windows))]
    pub child: &'a PaneChild,
}

impl<'a, N: Notify + 'a, T: EventListener> input::ActionContext<T> for ActionContext<'a, N, T> {
    #[inline]
    fn write_to_pty<B: Into<Cow<'static, [u8]>>>(&self, val: B) {
        self.notifier.notify(val);
    }

    /// Request a redraw.
    #[inline]
    fn mark_dirty(&mut self) {
        *self.dirty = true;
    }

    #[inline]
    fn size_info(&self) -> SizeInfo {
        *self.view.size_info()
    }

    #[inline]
    fn pane_id(&self) -> PaneId {
        self.pane_id
    }

    fn queue_pane_op(&mut self, op: PaneOp) {
        self.pane_ops.push(op);
    }

    fn close_window(&mut self) {
        close_window(&mut self.display.window, self.event_proxy);
    }

    fn scroll(&mut self, scroll: Scroll) {
        let old_offset = self.terminal.grid().display_offset() as i32;

        let old_vi_cursor = self.terminal.vi_mode_cursor;
        self.terminal.scroll_display(scroll);

        let lines_changed = old_offset - self.terminal.grid().display_offset() as i32;

        // Keep track of manual display offset changes during search.
        if self.search_active() {
            self.search_state.display_offset_delta += lines_changed;
        }

        let vi_mode = self.terminal.mode().contains(TermMode::VI);

        // Update selection.
        if vi_mode && self.terminal.selection.as_ref().is_some_and(|s| !s.is_empty()) {
            self.update_selection(self.terminal.vi_mode_cursor.point, Side::Right);
        } else if self.mouse.left_button_state == ElementState::Pressed
            || self.mouse.right_button_state == ElementState::Pressed
        {
            let display_offset = self.terminal.grid().display_offset();
            let point = self.mouse.point(&self.size_info(), self.view.rect(), display_offset);
            self.update_selection(point, self.mouse.cell_side);
        }

        // Scrolling inside Vi mode moves the cursor, so start typing.
        if vi_mode {
            self.on_typing_start();
        }

        // Update dirty if actually scrolled or moved Vi cursor in Vi mode.
        *self.dirty |=
            lines_changed != 0 || (vi_mode && old_vi_cursor != self.terminal.vi_mode_cursor);
    }

    // Copy text selection.
    fn copy_selection(&mut self, ty: ClipboardType) {
        let text = match self.terminal.selection_to_string().filter(|s| !s.is_empty()) {
            Some(text) => text,
            None => return,
        };

        if ty == ClipboardType::Selection && self.config.selection.save_to_clipboard {
            self.clipboard.store(ClipboardType::Clipboard, text.clone());
        }
        self.clipboard.store(ty, text);
    }

    fn selection_is_empty(&self) -> bool {
        self.terminal.selection.as_ref().is_none_or(Selection::is_empty)
    }

    fn clear_selection(&mut self) {
        // Clear the selection on the terminal.
        let selection = self.terminal.selection.take();
        // Mark the terminal as dirty when selection wasn't empty.
        *self.dirty |= selection.is_some_and(|s| !s.is_empty());
    }

    fn update_selection(&mut self, mut point: Point, side: Side) {
        let mut selection = match self.terminal.selection.take() {
            Some(selection) => selection,
            None => return,
        };

        // Treat motion over message bar like motion over the last line.
        point.line = min(point.line, self.terminal.bottommost_line());

        // Update selection.
        selection.update(point, side);

        // Move vi cursor and expand selection.
        if self.terminal.mode().contains(TermMode::VI) && !self.search_active() {
            self.terminal.vi_mode_cursor.point = point;
            selection.include_all();
        }

        self.terminal.selection = Some(selection);
        *self.dirty = true;
    }

    fn start_selection(&mut self, ty: SelectionType, point: Point, side: Side) {
        self.terminal.selection = Some(Selection::new(ty, point, side));
        *self.dirty = true;

        self.copy_selection(ClipboardType::Selection);
    }

    fn toggle_selection(&mut self, ty: SelectionType, point: Point, side: Side) {
        match &mut self.terminal.selection {
            Some(selection) if selection.ty == ty && !selection.is_empty() => {
                self.clear_selection();
            },
            Some(selection) if !selection.is_empty() => {
                selection.ty = ty;
                *self.dirty = true;

                self.copy_selection(ClipboardType::Selection);
            },
            _ => self.start_selection(ty, point, side),
        }
    }

    #[inline]
    fn mouse_mode(&self) -> bool {
        self.terminal.mode().intersects(TermMode::MOUSE_MODE)
            && !self.terminal.mode().contains(TermMode::VI)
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
        self.touch
    }

    #[inline]
    fn modifiers(&mut self) -> &mut Modifiers {
        self.modifiers
    }

    #[inline]
    fn window(&mut self) -> &mut Window {
        &mut self.display.window
    }

    #[inline]
    fn display(&mut self) -> &mut Display {
        self.display
    }

    #[inline]
    fn view(&mut self) -> &mut PaneView {
        self.view
    }

    #[inline]
    fn pane_rect(&self) -> Rect {
        self.view.rect()
    }

    #[inline]
    fn is_split(&self) -> bool {
        self.layout.is_split()
    }

    #[inline]
    fn pane_hit(&self, x: u32, y: u32) -> Option<PaneHit> {
        self.layout.hit_test(self.display.pane_area(), self.display.pane_frame(), x, y)
    }

    #[inline]
    fn set_mouse_cursor(&mut self, cursor: CursorIcon) {
        self.display.window.set_mouse_cursor(cursor);
    }

    #[inline]
    fn highlighted_hint(&self) -> Option<&HintMatch> {
        self.display.highlighted_hint.as_ref()
    }

    fn stop_selection_scrolling(&mut self) {
        let window_id = self.display.window.id();
        let timer_id = TimerId::for_pane(Topic::SelectionScrolling, window_id, self.pane_id);
        self.scheduler.unschedule(timer_id);
    }

    #[inline]
    fn terminal(&self) -> &Term<T> {
        self.terminal
    }

    #[inline]
    fn terminal_mut(&mut self) -> &mut Term<T> {
        self.terminal
    }

    fn spawn_new_instance(&mut self) {
        let mut env_args = env::args();
        let alacritty = env_args.next().unwrap();

        let mut args: Vec<String> = Vec::new();

        // Reuse the arguments passed to Alacritty for the new instance.
        #[allow(clippy::while_let_on_iterator)]
        while let Some(arg) = env_args.next() {
            // New instances shouldn't inherit command.
            if arg == "-e" || arg == "--command" {
                break;
            }

            // On unix, the working directory of the foreground shell is used by `start_daemon`.
            #[cfg(not(windows))]
            if arg == "--working-directory" {
                let _ = env_args.next();
                continue;
            }

            args.push(arg);
        }

        self.spawn_daemon(&alacritty, &args);
    }

    #[cfg(not(windows))]
    fn create_new_window(&mut self, #[cfg(target_os = "macos")] tabbing_id: Option<String>) {
        let mut options = WindowOptions::default();
        options.terminal_options.working_directory = self.child.working_directory();

        #[cfg(target_os = "macos")]
        {
            options.window_tabbing_id = tabbing_id;
        }

        let _ = self.event_proxy.send_event(Event::new(EventType::CreateWindow(options), None));
    }

    #[cfg(windows)]
    fn create_new_window(&mut self) {
        let _ = self
            .event_proxy
            .send_event(Event::new(EventType::CreateWindow(WindowOptions::default()), None));
    }

    fn focus_window(&mut self, direction: CycleDirection) {
        let window_id = self.display.window.id();
        let _ =
            self.event_proxy.send_event(Event::new(EventType::FocusWindow(direction), window_id));
    }

    fn spawn_daemon<I, S>(&self, program: &str, args: I)
    where
        I: IntoIterator<Item = S> + Debug + Copy,
        S: AsRef<OsStr>,
    {
        #[cfg(not(windows))]
        let working_directory = self.child.working_directory();
        #[cfg(not(windows))]
        let result = spawn_daemon(program, args, working_directory);
        #[cfg(windows)]
        let result = spawn_daemon(program, args);

        match result {
            Ok(_) => debug!("Launched {program} with args {args:?}"),
            Err(err) => warn!("Unable to launch {program} with args {args:?}: {err}"),
        }
    }

    fn change_font_size(&mut self, delta: f32) {
        // Round to pick integral px steps, since fonts look better on them.
        let new_size = self.display.font_size.as_px().round() + delta;
        self.display.font_size = FontSize::from_px(new_size);
        let font = self.config.font.clone().with_size(self.display.font_size);
        self.display.pending_update.set_font(font);
    }

    fn reset_font_size(&mut self) {
        let scale_factor = self.display.window.scale_factor as f32;
        self.display.font_size = self.config.font.size().scale(scale_factor);
        self.display
            .pending_update
            .set_font(self.config.font.clone().with_size(self.display.font_size));
    }

    #[inline]
    fn pop_message(&mut self) {
        if !self.message_buffer.is_empty() {
            self.display.pending_update.dirty = true;
            self.message_buffer.pop();
        }
    }

    #[inline]
    fn start_search(&mut self, direction: Direction) {
        // Only create new history entry if the previous regex wasn't empty.
        if self.search_state.history.front().is_none_or(|regex| !regex.is_empty()) {
            self.search_state.history.push_front(String::new());
            self.search_state.history.truncate(MAX_SEARCH_HISTORY_SIZE);
        }

        self.search_state.history_index = Some(0);
        self.search_state.direction = direction;
        self.search_state.focused_match = None;

        // Store original search position as origin and reset location.
        if self.terminal.mode().contains(TermMode::VI) {
            self.search_state.origin = self.terminal.vi_mode_cursor.point;
            self.search_state.display_offset_delta = 0;

            // Adjust origin for content moving upward on search start.
            if self.terminal.grid().cursor.point.line + 1 == self.terminal.screen_lines() {
                self.search_state.origin.line -= 1;
            }
        } else {
            let viewport_top = Line(-(self.terminal.grid().display_offset() as i32)) - 1;
            let viewport_bottom = viewport_top + self.terminal.bottommost_line();
            let last_column = self.terminal.last_column();
            self.search_state.origin = match direction {
                Direction::Right => Point::new(viewport_top, Column(0)),
                Direction::Left => Point::new(viewport_bottom, last_column),
            };
        }

        // Remove vi mode IME inhibitor, so the user can input the target character.
        self.window().set_ime_inhibitor(ImeInhibitor::VI, false);

        self.view.damage_tracker.frame().mark_fully_damaged();
        self.display.pending_update.dirty = true;
    }

    #[inline]
    fn start_seeded_search(&mut self, direction: Direction, text: String) {
        let origin = self.terminal.vi_mode_cursor.point;

        // Start new search.
        self.clear_selection();
        self.start_search(direction);

        // Enter initial selection text.
        for c in text.chars() {
            if let '$' | '('..='+' | '?' | '['..='^' | '{'..='}' = c {
                self.search_input('\\');
            }
            self.search_input(c);
        }

        // Leave search mode.
        self.confirm_search();

        if !self.terminal.mode().contains(TermMode::VI) {
            return;
        }

        // Find the target vi cursor point by going to the next match to the right of the origin,
        // then jump to the next search match in the target direction.
        let target = self.search_next(origin, Direction::Right, Side::Right).and_then(|rm| {
            let regex_match = match direction {
                Direction::Right => {
                    let origin = rm.end().add(self.terminal, Boundary::None, 1);
                    self.search_next(origin, Direction::Right, Side::Left)?
                },
                Direction::Left => {
                    let origin = rm.start().sub(self.terminal, Boundary::None, 1);
                    self.search_next(origin, Direction::Left, Side::Left)?
                },
            };
            Some(*regex_match.start())
        });

        // Move the vi cursor to the target position.
        if let Some(target) = target {
            self.terminal_mut().vi_goto_point(target);
            self.mark_dirty();
        }
    }

    #[inline]
    fn confirm_search(&mut self) {
        // Just cancel search when not in vi mode.
        if !self.terminal.mode().contains(TermMode::VI) {
            self.cancel_search();
            return;
        }

        // Force unlimited search if the previous one was interrupted.
        let timer_id =
            TimerId::for_pane(Topic::DelayedSearch, self.display.window.id(), self.pane_id);
        if self.scheduler.scheduled(timer_id) {
            self.goto_match(None);
        }

        self.exit_search();
    }

    #[inline]
    fn cancel_search(&mut self) {
        if self.terminal.mode().contains(TermMode::VI) {
            // Recover pre-search state in vi mode.
            self.search_reset_state();
        } else if let Some(focused_match) = &self.search_state.focused_match {
            // Create a selection for the focused match.
            let start = *focused_match.start();
            let end = *focused_match.end();
            self.start_selection(SelectionType::Simple, start, Side::Left);
            self.update_selection(end, Side::Right);
            self.copy_selection(ClipboardType::Selection);
        }

        self.search_state.dfas = None;

        self.exit_search();
    }

    #[inline]
    fn search_input(&mut self, c: char) {
        match self.search_state.history_index {
            Some(0) => (),
            // When currently in history, replace active regex with history on change.
            Some(index) => {
                self.search_state.history[0] = self.search_state.history[index].clone();
                self.search_state.history_index = Some(0);
            },
            None => return,
        }
        let regex = &mut self.search_state.history[0];

        match c {
            // Handle backspace/ctrl+h.
            '\x08' | '\x7f' => {
                let _ = regex.pop();
            },
            // Add ascii and unicode text.
            ' '..='~' | '\u{a0}'..='\u{10ffff}' => regex.push(c),
            // Ignore non-printable characters.
            _ => return,
        }

        if !self.terminal.mode().contains(TermMode::VI) {
            // Clear selection so we do not obstruct any matches.
            self.terminal.selection = None;
        }

        self.update_search();
    }

    #[inline]
    fn search_pop_word(&mut self) {
        if let Some(regex) = self.search_state.regex_mut() {
            *regex = regex.trim_end().to_owned();
            regex.truncate(regex.rfind(' ').map_or(0, |i| i + 1));
            self.update_search();
        }
    }

    /// Go to the previous regex in the search history.
    #[inline]
    fn search_history_previous(&mut self) {
        let index = match &mut self.search_state.history_index {
            None => return,
            Some(index) if *index + 1 >= self.search_state.history.len() => return,
            Some(index) => index,
        };

        *index += 1;
        self.update_search();
    }

    /// Go to the previous regex in the search history.
    #[inline]
    fn search_history_next(&mut self) {
        let index = match &mut self.search_state.history_index {
            Some(0) | None => return,
            Some(index) => index,
        };

        *index -= 1;
        self.update_search();
    }

    #[inline]
    fn advance_search_origin(&mut self, direction: Direction) {
        // Use focused match as new search origin if available.
        if let Some(focused_match) = &self.search_state.focused_match {
            let new_origin = match direction {
                Direction::Right => focused_match.end().add(self.terminal, Boundary::None, 1),
                Direction::Left => focused_match.start().sub(self.terminal, Boundary::None, 1),
            };

            self.terminal.scroll_to_point(new_origin);

            self.search_state.display_offset_delta = 0;
            self.search_state.origin = new_origin;
        }

        // Search for the next match using the supplied direction.
        let search_direction = mem::replace(&mut self.search_state.direction, direction);
        self.goto_match(None);
        self.search_state.direction = search_direction;

        // If we found a match, we set the search origin right in front of it to make sure that
        // after modifications to the regex the search is started without moving the focused match
        // around.
        let focused_match = match &self.search_state.focused_match {
            Some(focused_match) => focused_match,
            None => return,
        };

        // Set new origin to the left/right of the match, depending on search direction.
        let new_origin = match self.search_state.direction {
            Direction::Right => *focused_match.start(),
            Direction::Left => *focused_match.end(),
        };

        // Store the search origin with display offset by checking how far we need to scroll to it.
        let old_display_offset = self.terminal.grid().display_offset() as i32;
        self.terminal.scroll_to_point(new_origin);
        let new_display_offset = self.terminal.grid().display_offset() as i32;
        self.search_state.display_offset_delta = new_display_offset - old_display_offset;

        // Store origin and scroll back to the match.
        self.terminal.scroll_display(Scroll::Delta(-self.search_state.display_offset_delta));
        self.search_state.origin = new_origin;
    }

    /// Find the next search match.
    fn search_next(&mut self, origin: Point, direction: Direction, side: Side) -> Option<Match> {
        self.search_state
            .dfas
            .as_mut()
            .and_then(|dfas| self.terminal.search_next(dfas, origin, direction, side, None))
    }

    #[inline]
    fn search_direction(&self) -> Direction {
        self.search_state.direction
    }

    #[inline]
    fn search_active(&self) -> bool {
        self.search_state.history_index.is_some()
    }

    /// Handle keyboard typing start.
    ///
    /// This will temporarily disable some features like terminal cursor blinking or the mouse
    /// cursor.
    ///
    /// All features are re-enabled again automatically.
    #[inline]
    fn on_typing_start(&mut self) {
        // Disable cursor blinking.
        let timer_id =
            TimerId::for_pane(Topic::BlinkCursor, self.display.window.id(), self.pane_id);
        if self.scheduler.unschedule(timer_id).is_some() {
            self.schedule_blinking();

            // Mark the cursor as visible and queue redraw if the cursor was hidden.
            if mem::take(&mut self.view.cursor_hidden) {
                *self.dirty = true;
            }
        } else if *self.cursor_blink_timed_out {
            self.update_cursor_blinking();
        }

        // Hide mouse cursor.
        if self.config.mouse.hide_when_typing && self.display.window.mouse_visible() {
            self.display.window.set_mouse_visible(false);

            // Request hint highlights update, since the mouse may have been hovering a hint.
            self.mouse.hint_highlight_dirty = true
        }
    }

    /// Process a new character for keyboard hints.
    fn hint_input(&mut self, c: char) {
        if let Some(hint) = self.display.hint_state.keyboard_input(self.terminal, c) {
            self.mouse.block_hint_launcher = false;
            self.trigger_hint(&hint);
        }
        *self.dirty = true;
    }

    /// Trigger a hint action.
    fn trigger_hint(&mut self, hint: &HintMatch) {
        if self.mouse.block_hint_launcher {
            return;
        }

        let hint_bounds = hint.bounds();
        let text = match hint.text(self.terminal) {
            Some(text) => text,
            None => return,
        };

        match &hint.action() {
            // Launch an external program.
            HintAction::Command(command) => {
                let mut args = command.args().to_vec();
                args.push(text.into());
                self.spawn_daemon(command.program(), &args);
            },
            // Copy the text to the clipboard.
            HintAction::Action(HintInternalAction::Copy) => {
                self.clipboard.store(ClipboardType::Clipboard, text);
            },
            // Write the text to the PTY/search.
            HintAction::Action(HintInternalAction::Paste) => self.paste(&text, true),
            // Select the text.
            HintAction::Action(HintInternalAction::Select) => {
                self.start_selection(SelectionType::Simple, *hint_bounds.start(), Side::Left);
                self.update_selection(*hint_bounds.end(), Side::Right);
                self.copy_selection(ClipboardType::Selection);
            },
            // Move the vi mode cursor.
            HintAction::Action(HintInternalAction::MoveViModeCursor) => {
                // Enter vi mode if we're not in it already.
                if !self.terminal.mode().contains(TermMode::VI) {
                    self.terminal.toggle_vi_mode();
                }

                self.terminal.vi_goto_point(*hint_bounds.start());
                self.mark_dirty();
            },
        }
    }

    /// Expand the selection to the current mouse cursor position.
    #[inline]
    fn expand_selection(&mut self) {
        let control = self.modifiers().state().control_key();
        let selection_type = match self.mouse().click_state {
            ClickState::None => return,
            _ if control => SelectionType::Block,
            ClickState::Click => SelectionType::Simple,
            ClickState::DoubleClick => SelectionType::Semantic,
            ClickState::TripleClick => SelectionType::Lines,
        };

        // Load mouse point, treating message bar and padding as the closest cell.
        let display_offset = self.terminal().grid().display_offset();
        let point = self.mouse().point(&self.size_info(), self.view.rect(), display_offset);

        let cell_side = self.mouse().cell_side;

        let selection = match &mut self.terminal_mut().selection {
            Some(selection) => selection,
            None => return,
        };

        selection.ty = selection_type;
        self.update_selection(point, cell_side);

        // Move vi mode cursor to mouse click position.
        if self.terminal().mode().contains(TermMode::VI) && !self.search_active() {
            self.terminal_mut().vi_mode_cursor.point = point;
        }
    }

    /// Get the semantic word at the specified point.
    fn semantic_word(&self, point: Point) -> String {
        let terminal = self.terminal();
        let grid = terminal.grid();

        // Find the next semantic word boundary to the right.
        let mut end = terminal.semantic_search_right(point);

        // Get point at which skipping over semantic characters has led us back to the
        // original character.
        let start_cell = &grid[point];
        let search_end = if start_cell.flags.intersects(Flags::LEADING_WIDE_CHAR_SPACER) {
            point.add(terminal, Boundary::None, 2)
        } else if start_cell.flags.intersects(Flags::WIDE_CHAR) {
            point.add(terminal, Boundary::None, 1)
        } else {
            point
        };

        // Keep moving until we're not on top of a semantic escape character.
        let semantic_chars = terminal.semantic_escape_chars();
        loop {
            let cell = &grid[end];

            // Get cell's character, taking wide characters into account.
            let c = if cell.flags.contains(Flags::WIDE_CHAR_SPACER) {
                grid[end.sub(terminal, Boundary::None, 1)].c
            } else {
                cell.c
            };

            if !semantic_chars.contains(c) {
                break;
            }

            end = terminal.semantic_search_right(end.add(terminal, Boundary::None, 1));

            // Stop if the entire grid is only semantic escape characters.
            if end == search_end {
                return String::new();
            }
        }

        // Find the beginning of the semantic word.
        let start = terminal.semantic_search_left(end);

        terminal.bounds_to_string(start, end)
    }

    /// Handle beginning of terminal text input.
    fn on_terminal_input_start(&mut self) {
        self.on_typing_start();
        self.clear_selection();

        if self.terminal().grid().display_offset() != 0 {
            self.scroll(Scroll::Bottom);
        }
    }

    /// Paste a text into the terminal.
    fn paste(&mut self, text: &str, bracketed: bool) {
        if self.search_active() {
            for c in text.chars() {
                self.search_input(c);
            }
        } else if self.inline_search_state.char_pending {
            self.inline_search_input(text);
        } else if bracketed && self.terminal().mode().contains(TermMode::BRACKETED_PASTE) {
            self.on_terminal_input_start();

            self.write_to_pty(&b"\x1b[200~"[..]);

            // Write filtered escape sequences.
            //
            // We remove `\x1b` to ensure it's impossible for the pasted text to write the bracketed
            // paste end escape `\x1b[201~` and `\x03` since some shells incorrectly terminate
            // bracketed paste when they receive it.
            let filtered = text.replace(['\x1b', '\x03'], "");
            self.write_to_pty(filtered.into_bytes());

            self.write_to_pty(&b"\x1b[201~"[..]);
        } else {
            self.on_terminal_input_start();

            let payload = if bracketed {
                // In non-bracketed (ie: normal) mode, terminal applications cannot distinguish
                // pasted data from keystrokes.
                //
                // In theory, we should construct the keystrokes needed to produce the data we are
                // pasting... since that's neither practical nor sensible (and probably an
                // impossible task to solve in a general way), we'll just replace line breaks
                // (windows and unix style) with a single carriage return (\r, which is what the
                // Enter key produces).
                text.replace("\r\n", "\r").replace('\n', "\r").into_bytes()
            } else {
                // When we explicitly disable bracketed paste don't manipulate with the input,
                // so we pass user input as is.
                text.to_owned().into_bytes()
            };

            self.write_to_pty(payload);
        }
    }

    /// Toggle the vi mode status.
    #[inline]
    fn toggle_vi_mode(&mut self) {
        let was_in_vi_mode = self.terminal.mode().contains(TermMode::VI);
        if was_in_vi_mode {
            // If we had search running when leaving Vi mode we should mark terminal fully damaged
            // to cleanup highlighted results.
            if self.search_state.dfas.take().is_some() {
                self.view.damage_tracker.frame().mark_fully_damaged();
            }
        } else {
            self.clear_selection();
        }

        if self.search_active() {
            self.cancel_search();
        }

        // We don't want IME in Vi mode.
        self.window().set_ime_inhibitor(ImeInhibitor::VI, !was_in_vi_mode);

        self.terminal.toggle_vi_mode();

        *self.dirty = true;
    }

    /// Get vi inline search state.
    fn inline_search_state(&mut self) -> &mut InlineSearchState {
        self.inline_search_state
    }

    /// Start vi mode inline search.
    fn start_inline_search(&mut self, direction: Direction, stop_short: bool) {
        self.inline_search_state.stop_short = stop_short;
        self.inline_search_state.direction = direction;
        self.inline_search_state.char_pending = true;
        self.inline_search_state.character = None;
    }

    /// Jump to the next matching character in the line.
    fn inline_search_next(&mut self) {
        let direction = self.inline_search_state.direction;
        self.inline_search(direction);
    }

    /// Jump to the next matching character in the line.
    fn inline_search_previous(&mut self) {
        let direction = self.inline_search_state.direction.opposite();
        self.inline_search(direction);
    }

    /// Process input during inline search.
    fn inline_search_input(&mut self, text: &str) {
        // Ignore input with empty text, like modifier keys.
        let c = match text.chars().next() {
            Some(c) => c,
            None => return,
        };

        self.inline_search_state.char_pending = false;
        self.inline_search_state.character = Some(c);
        self.window().set_ime_inhibitor(ImeInhibitor::VI, true);

        // Immediately move to the captured character.
        self.inline_search_next();
    }

    fn message(&self) -> Option<&Message> {
        self.message_buffer.message()
    }

    fn config(&self) -> &UiConfig {
        self.config
    }

    #[cfg(target_os = "macos")]
    fn event_loop(&self) -> &ActiveEventLoop {
        self.event_loop
    }

    fn clipboard_mut(&mut self) -> &mut Clipboard {
        self.clipboard
    }

    fn scheduler_mut(&mut self) -> &mut Scheduler {
        self.scheduler
    }
}

impl<'a, N: Notify + 'a, T: EventListener> ActionContext<'a, N, T> {
    /// Check if the terminal may access the clipboard through escape sequences.
    fn clipboard_access_allowed(&self) -> bool {
        clipboard_access_allowed(
            self.terminal.is_focused,
            *self.window_focused,
            self.is_active_pane,
        )
    }

    fn update_search(&mut self) {
        let regex = match self.search_state.regex() {
            Some(regex) => regex,
            None => return,
        };

        // Hide cursor while typing into the search bar.
        if self.config.mouse.hide_when_typing {
            self.display.window.set_mouse_visible(false);
        }

        if regex.is_empty() {
            // Stop search if there's nothing to search for.
            self.search_reset_state();
            self.search_state.dfas = None;
        } else {
            // Create search dfas for the new regex string.
            self.search_state.dfas = RegexSearch::new(regex).ok();

            // Update search highlighting.
            self.goto_match(MAX_SEARCH_WHILE_TYPING);
        }

        *self.dirty = true;
    }

    /// Reset terminal to the state before search was started.
    fn search_reset_state(&mut self) {
        // Unschedule pending timers.
        let timer_id =
            TimerId::for_pane(Topic::DelayedSearch, self.display.window.id(), self.pane_id);
        self.scheduler.unschedule(timer_id);

        // Clear focused match.
        self.search_state.focused_match = None;

        // The viewport reset logic is only needed for vi mode, since without it our origin is
        // always at the current display offset instead of at the vi cursor position which we need
        // to recover to.
        if !self.terminal.mode().contains(TermMode::VI) {
            return;
        }

        // Reset display offset and cursor position.
        //
        // The origin doesn't have to be a cell of the grid anymore. Scrolling the display
        // moves the line of the cursor into the viewport, but nothing bounds its column for a
        // terminal which has lost columns since the search was started.
        let origin = search_origin_in_grid(self.terminal, self.search_state.origin);
        self.terminal.vi_mode_cursor.point = origin;
        self.terminal.scroll_display(Scroll::Delta(self.search_state.display_offset_delta));
        self.search_state.display_offset_delta = 0;

        *self.dirty = true;
    }

    /// Jump to the first regex match from the search origin.
    fn goto_match(&mut self, mut limit: Option<usize>) {
        let dfas = match &mut self.search_state.dfas {
            Some(dfas) => dfas,
            None => return,
        };

        // Limit search only when enough lines are available to run into the limit.
        limit = limit.filter(|&limit| limit <= self.terminal.total_lines());

        // Jump to the next match.
        let direction = self.search_state.direction;
        let clamped_origin = self.search_state.origin.grid_clamp(self.terminal, Boundary::Grid);
        match self.terminal.search_next(dfas, clamped_origin, direction, Side::Left, limit) {
            Some(regex_match) => {
                let old_offset = self.terminal.grid().display_offset() as i32;

                if self.terminal.mode().contains(TermMode::VI) {
                    // Move vi cursor to the start of the match.
                    self.terminal.vi_goto_point(*regex_match.start());
                } else {
                    // Select the match when vi mode is not active.
                    self.terminal.scroll_to_point(*regex_match.start());
                }

                // Update the focused match.
                self.search_state.focused_match = Some(regex_match);

                // Store number of lines the viewport had to be moved.
                let display_offset = self.terminal.grid().display_offset();
                self.search_state.display_offset_delta += old_offset - display_offset as i32;

                // Since we found a result, we require no delayed re-search.
                let window_id = self.display.window.id();
                let timer_id = TimerId::for_pane(Topic::DelayedSearch, window_id, self.pane_id);
                self.scheduler.unschedule(timer_id);
            },
            // Reset viewport only when we know there is no match, to prevent unnecessary jumping.
            None if limit.is_none() => self.search_reset_state(),
            None => {
                // Schedule delayed search if we ran into our search limit.
                let window_id = self.display.window.id();
                let timer_id = TimerId::for_pane(Topic::DelayedSearch, window_id, self.pane_id);
                if !self.scheduler.scheduled(timer_id) {
                    let event = Event::for_pane(EventType::SearchNext, window_id, self.pane_id);
                    self.scheduler.schedule(event, TYPING_SEARCH_DELAY, false, timer_id);
                }

                // Clear focused match.
                self.search_state.focused_match = None;
            },
        }

        *self.dirty = true;
    }

    /// Cleanup the search state.
    fn exit_search(&mut self) {
        let vi_mode = self.terminal.mode().contains(TermMode::VI);
        self.window().set_ime_inhibitor(ImeInhibitor::VI, vi_mode);

        self.view.damage_tracker.frame().mark_fully_damaged();
        self.display.pending_update.dirty = true;
        self.search_state.history_index = None;

        // Clear focused match.
        self.search_state.focused_match = None;
    }

    /// Stop the search without the user asking for it.
    ///
    /// Other than [`input::ActionContext::cancel_search`], this never selects the focused match,
    /// so nothing is copied to the clipboard.
    pub fn abort_search(&mut self) {
        self.search_reset_state();

        self.search_state.dfas = None;

        self.exit_search();
    }

    /// Update the cursor blinking state.
    pub fn update_cursor_blinking(&mut self) {
        // Get config cursor style.
        let mut cursor_style = self.config.cursor.style;
        let vi_mode = self.terminal.mode().contains(TermMode::VI);
        if vi_mode {
            cursor_style = self.config.cursor.vi_mode_style.unwrap_or(cursor_style);
        }

        // Check terminal cursor style.
        let terminal_blinking = self.terminal.cursor_style().blinking;
        let mut blinking = cursor_style.blinking_override().unwrap_or(terminal_blinking);
        blinking &= (vi_mode || self.terminal().mode().contains(TermMode::SHOW_CURSOR))
            && self.display().ime.preedit().is_none();

        // Update cursor blinking state.
        let window_id = self.display.window.id();
        self.scheduler.unschedule(TimerId::for_pane(Topic::BlinkCursor, window_id, self.pane_id));
        self.scheduler.unschedule(TimerId::for_pane(Topic::BlinkTimeout, window_id, self.pane_id));

        // Reset blinking timeout.
        *self.cursor_blink_timed_out = false;

        // Only the terminal of the active pane is ever focused, so the cursors of all other
        // panes never blink and are always shown.
        if blinking && self.terminal.is_focused {
            self.schedule_blinking();
            self.schedule_blinking_timeout();
        } else {
            self.view.cursor_hidden = false;
            *self.dirty = true;
        }
    }

    fn schedule_blinking(&mut self) {
        let window_id = self.display.window.id();
        let timer_id = TimerId::for_pane(Topic::BlinkCursor, window_id, self.pane_id);
        let event = Event::for_pane(EventType::BlinkCursor, window_id, self.pane_id);
        let blinking_interval = Duration::from_millis(self.config.cursor.blink_interval());
        self.scheduler.schedule(event, blinking_interval, true, timer_id);
    }

    fn schedule_blinking_timeout(&mut self) {
        let blinking_timeout = self.config.cursor.blink_timeout();
        if blinking_timeout == Duration::ZERO {
            return;
        }

        let window_id = self.display.window.id();
        let event = Event::for_pane(EventType::BlinkCursorTimeout, window_id, self.pane_id);
        let timer_id = TimerId::for_pane(Topic::BlinkTimeout, window_id, self.pane_id);

        self.scheduler.schedule(event, blinking_timeout, false, timer_id);
    }

    /// Perform vi mode inline search in the specified direction.
    fn inline_search(&mut self, direction: Direction) {
        let c = match self.inline_search_state.character {
            Some(c) => c,
            None => return,
        };
        let mut buf = [0; 4];
        let search_character = c.encode_utf8(&mut buf);

        // Find next match in this line.
        let vi_point = self.terminal.vi_mode_cursor.point;
        let point = match direction {
            Direction::Right => self.terminal.inline_search_right(vi_point, search_character),
            Direction::Left => self.terminal.inline_search_left(vi_point, search_character),
        };

        // Jump to point if there's a match.
        if let Ok(mut point) = point {
            if self.inline_search_state.stop_short {
                let grid = self.terminal.grid();
                point = match direction {
                    Direction::Right => {
                        grid.iter_from(point).prev().map_or(point, |cell| cell.point)
                    },
                    Direction::Left => {
                        grid.iter_from(point).next().map_or(point, |cell| cell.point)
                    },
                };
            }

            self.terminal.vi_goto_point(point);
            self.mark_dirty();
        }
    }
}

/// Request closing a window with all of its panes.
pub fn close_window(window: &mut Window, event_proxy: &EventLoopProxy<Event>) {
    // User asked to close the window, so no need to hold it.
    window.hold = false;

    let _ = event_proxy.send_event(Event::new(EventType::CloseWindow, window.id()));
}

/// Identified purpose of the touch input.
#[derive(Default, Debug)]
pub enum TouchPurpose {
    #[default]
    None,
    Select(TouchEvent),
    Scroll(TouchEvent),
    Zoom(TouchZoom),
    ZoomPendingSlot(TouchEvent),
    Tap(TouchEvent),
    Invalid(HashSet<u64, RandomState>),
}

impl TouchPurpose {
    /// Invalidate the gesture, with `touch` being the ID of another touch which is part of it.
    ///
    /// The gesture stays invalid until all of its touches have ended, so none of them is used
    /// for anything else. Without any touch, there is no gesture to invalidate.
    pub fn invalidate(&mut self, touch: Option<u64>) {
        let mut slots = HashSet::default();
        match mem::take(self) {
            TouchPurpose::None => (),
            TouchPurpose::Tap(event)
            | TouchPurpose::Scroll(event)
            | TouchPurpose::Select(event)
            | TouchPurpose::ZoomPendingSlot(event) => {
                slots.insert(event.id);
            },
            TouchPurpose::Zoom(zoom) => {
                let (first, second) = zoom.slots();
                slots.insert(first.id);
                slots.insert(second.id);
            },
            TouchPurpose::Invalid(invalid) => slots = invalid,
        }
        slots.extend(touch);

        if !slots.is_empty() {
            *self = TouchPurpose::Invalid(slots);
        }
    }
}

/// Touch zooming state.
#[derive(Debug)]
pub struct TouchZoom {
    slots: (TouchEvent, TouchEvent),
    fractions: f32,
}

impl TouchZoom {
    pub fn new(slots: (TouchEvent, TouchEvent)) -> Self {
        Self { slots, fractions: Default::default() }
    }

    /// Get slot distance change since last update.
    pub fn font_delta(&mut self, slot: TouchEvent) -> f32 {
        let old_distance = self.distance();

        // Update touch slots.
        if slot.id == self.slots.0.id {
            self.slots.0 = slot;
        } else {
            self.slots.1 = slot;
        }

        // Calculate font change in `FONT_SIZE_STEP` increments.
        let delta = (self.distance() - old_distance) * TOUCH_ZOOM_FACTOR + self.fractions;
        let font_delta = (delta.abs() / FONT_SIZE_STEP).floor() * FONT_SIZE_STEP * delta.signum();
        self.fractions = delta - font_delta;

        font_delta
    }

    /// Get active touch slots.
    pub fn slots(&self) -> (TouchEvent, TouchEvent) {
        self.slots
    }

    /// Calculate distance between slots.
    fn distance(&self) -> f32 {
        let delta_x = self.slots.0.location.x - self.slots.1.location.x;
        let delta_y = self.slots.0.location.y - self.slots.1.location.y;
        delta_x.hypot(delta_y) as f32
    }
}

/// State of the mouse.
#[derive(Debug)]
pub struct Mouse {
    pub left_button_state: ElementState,
    pub middle_button_state: ElementState,
    pub right_button_state: ElementState,
    pub last_click_timestamp: Instant,
    pub last_click_button: MouseButton,
    pub click_state: ClickState,
    pub accumulated_scroll: AccumulatedScroll,
    pub cell_side: Side,
    pub block_hint_launcher: bool,
    pub hint_highlight_dirty: bool,
    pub inside_text_area: bool,

    /// Whether mouse hints are only launched once the pointer has moved.
    ///
    /// The area below the pointer belongs to a different pane after the exit of a shell, without
    /// the user having asked for it. A click which was aimed at the old pane must not launch
    /// the hint of the new one.
    pub block_hint_launcher_until_motion: bool,

    /// Time since which mouse hints are held back for a moment.
    ///
    /// This is the last time something else was put below the pointer without the user having
    /// aimed at it, which is the exit of a shell or a click making another pane the active
    /// one. The user needs a moment to see what is below the pointer since then, so no hint is
    /// launched by a press which follows it as fast as the second press of a double click.
    pub hint_launcher_held_back_since: Option<Instant>,

    /// Whether the next release of the left button is ignored.
    ///
    /// The release of the user isn't meant for any pane, whichever pane is the active one when
    /// it arrives, in each of these cases:
    ///
    ///  - The release of the held button was handled before the user has released it, since
    ///    its pane has stopped receiving the input of the mouse or its cells were moved.
    ///  - The press of the button was ignored, since it wasn't above the active pane.
    ///  - The press has made another pane the active one, which has not handled the press
    ///    itself.
    ///
    /// Every press of the button starts over.
    pub left_release_ignored: bool,

    /// Whether the next release of the middle button is ignored.
    pub middle_release_ignored: bool,

    /// Whether the next release of the right button is ignored.
    pub right_release_ignored: bool,

    /// Whether the held left button was pressed for making its pane the active one.
    ///
    /// The user had no way of telling what is below the pointer in a pane which isn't the
    /// active one, so the release of this press never launches a hint.
    pub left_press_focused_pane: bool,

    /// Whether the press of the held left button was reported to the application.
    ///
    /// Only the release of a press which was reported is reported once the button is released
    /// without the user having released it.
    pub left_press_reported: bool,

    /// Whether the press of the held middle button was reported to the application.
    pub middle_press_reported: bool,

    /// Whether the press of the held right button was reported to the application.
    pub right_press_reported: bool,

    /// Horizontal position in the pixels of the window.
    ///
    /// This is always inside of the pane which received the last motion, see [`Self::position`]
    /// for the position inside of a pane.
    pub x: usize,

    /// Vertical position in the pixels of the window.
    pub y: usize,

    /// Last position reported for the pointer in the pixels of the window.
    ///
    /// Other than the position above, this isn't limited to any pane. It is `None` while the
    /// position of the pointer is unknown, like after it has left the window.
    pub pointer: Option<(i32, i32)>,
}

impl Default for Mouse {
    fn default() -> Mouse {
        Mouse {
            last_click_timestamp: Instant::now(),
            last_click_button: MouseButton::Left,
            left_button_state: ElementState::Released,
            middle_button_state: ElementState::Released,
            right_button_state: ElementState::Released,
            click_state: ClickState::None,
            cell_side: Side::Left,
            hint_highlight_dirty: Default::default(),
            block_hint_launcher: Default::default(),
            inside_text_area: Default::default(),
            block_hint_launcher_until_motion: Default::default(),
            hint_launcher_held_back_since: Default::default(),
            left_release_ignored: Default::default(),
            middle_release_ignored: Default::default(),
            right_release_ignored: Default::default(),
            left_press_focused_pane: Default::default(),
            left_press_reported: Default::default(),
            middle_press_reported: Default::default(),
            right_press_reported: Default::default(),
            accumulated_scroll: Default::default(),
            pointer: Default::default(),
            x: Default::default(),
            y: Default::default(),
        }
    }
}

impl Mouse {
    /// Forget everything which refers to the cells of a terminal.
    ///
    /// This must be called once a different terminal is below the mouse or the cells of the
    /// terminal have moved, to ensure no click or drag is continued at a different position.
    pub fn reset_grid_state(&mut self) {
        self.left_button_state = ElementState::Released;
        self.middle_button_state = ElementState::Released;
        self.right_button_state = ElementState::Released;
        self.click_state = ClickState::None;

        // No button is held for the application anymore.
        self.left_press_reported = false;
        self.middle_press_reported = false;
        self.right_press_reported = false;

        // A button which is still held by the user was pressed for other cells, so its release
        // must never launch the hint which is below the mouse by then.
        self.block_hint_launcher = true;

        // Hints are only highlighted again once the mouse was updated for the new cells.
        self.inside_text_area = false;
        self.hint_highlight_dirty = true;
    }

    /// Hold back mouse hints for a moment, since the user hasn't aimed at what is below the
    /// pointer now.
    ///
    /// With `until_motion` set, no hint is launched before the pointer has moved either.
    pub fn hold_back_hint_launcher(&mut self, until_motion: bool) {
        self.hint_launcher_held_back_since = Some(Instant::now());
        self.block_hint_launcher_until_motion |= until_motion;
    }

    /// Check if mouse hints were still held back at the time of the last click.
    ///
    /// They are held back for presses which are less than `threshold` after the change the
    /// user hasn't aimed at, so a change which is long ago doesn't matter anymore.
    pub fn hint_launcher_held_back(&self, threshold: Duration) -> bool {
        self.hint_launcher_held_back_since.is_some_and(|since| {
            self.last_click_timestamp.saturating_duration_since(since) < threshold
        })
    }

    /// Ignore the next release of a button, since it isn't meant for any pane.
    ///
    /// Either its release was handled already, or its press wasn't handled by any pane. Only
    /// the left, middle and right button are tracked.
    pub fn ignore_next_release(&mut self, button: MouseButton) {
        if let Some(release_ignored) = self.release_ignored_mut(button) {
            *release_ignored = true;
        }
    }

    /// Check if the next release of a button is ignored, with its input being handled again
    /// afterwards.
    ///
    /// This must be called for every press and release of a button. It is its release which
    /// is ignored, while its press only starts over.
    pub fn take_ignored_release(&mut self, button: MouseButton) -> bool {
        self.release_ignored_mut(button).is_some_and(mem::take)
    }

    /// Whether the next release of a button is ignored, for the buttons with a tracked state.
    fn release_ignored_mut(&mut self, button: MouseButton) -> Option<&mut bool> {
        match button {
            MouseButton::Left => Some(&mut self.left_release_ignored),
            MouseButton::Middle => Some(&mut self.middle_release_ignored),
            MouseButton::Right => Some(&mut self.right_release_ignored),
            _ => None,
        }
    }

    /// Remember if the press of a button was reported to the application.
    ///
    /// Only the left, middle and right button are tracked.
    pub fn set_press_reported(&mut self, button: MouseButton, reported: bool) {
        if let Some(press_reported) = self.press_reported_mut(button) {
            *press_reported = reported;
        }
    }

    /// Check if the press of a button was reported to the application, forgetting about it.
    pub fn take_press_reported(&mut self, button: MouseButton) -> bool {
        self.press_reported_mut(button).is_some_and(mem::take)
    }

    /// Whether the press of a button was reported, for the buttons with a tracked state.
    fn press_reported_mut(&mut self, button: MouseButton) -> Option<&mut bool> {
        match button {
            MouseButton::Left => Some(&mut self.left_press_reported),
            MouseButton::Middle => Some(&mut self.middle_press_reported),
            MouseButton::Right => Some(&mut self.right_press_reported),
            _ => None,
        }
    }

    /// Forget that a button is held, without handling its release.
    pub fn forget_press(&mut self, button: MouseButton) {
        match button {
            MouseButton::Left => {
                self.left_button_state = ElementState::Released;
                self.left_press_focused_pane = false;
            },
            MouseButton::Middle => self.middle_button_state = ElementState::Released,
            MouseButton::Right => self.right_button_state = ElementState::Released,
            // The state of all other buttons isn't tracked.
            _ => return,
        }

        self.set_press_reported(button, false);
    }

    /// Position of the mouse in the pixels of a pane.
    ///
    /// The position is relative to the top-left corner of `pane`, which is the pane's rectangle
    /// inside of the window. Positions to the left of the pane or above it are clamped to its
    /// closest pixel.
    #[inline]
    pub fn position(&self, pane: Rect) -> (usize, usize) {
        (self.x.saturating_sub(pane.x as usize), self.y.saturating_sub(pane.y as usize))
    }

    /// Convert mouse pixel coordinates to viewport point.
    ///
    /// The terminal with the supplied size is displayed by `pane`, which is the pane's rectangle
    /// inside of the window.
    ///
    /// If the coordinates are outside of the terminal grid, like positions inside the padding, the
    /// coordinates will be clamped to the closest grid coordinates.
    #[inline]
    pub fn point(&self, size: &SizeInfo, pane: Rect, display_offset: usize) -> Point {
        let (x, y) = self.position(pane);

        let col = x.saturating_sub(size.padding_x() as usize) / (size.cell_width() as usize);
        let col = min(Column(col), size.last_column());

        let line = y.saturating_sub(size.padding_y() as usize) / (size.cell_height() as usize);
        let line = min(line, size.bottommost_line().0 as usize);

        term::viewport_to_point(display_offset, Point::new(line, col))
    }
}

#[derive(Debug, Eq, PartialEq)]
pub enum ClickState {
    None,
    Click,
    DoubleClick,
    TripleClick,
}

/// The amount of scroll accumulated from the pointer events.
#[derive(Default, Debug)]
pub struct AccumulatedScroll {
    /// Scroll we should perform along `x` axis.
    pub x: f64,

    /// Scroll we should perform along `y` axis.
    pub y: f64,
}

impl input::Processor<EventProxy, ActionContext<'_, Notifier, EventProxy>> {
    /// Handle events from winit.
    pub fn handle_event(&mut self, event: WinitEvent<Event>) {
        match event {
            WinitEvent::UserEvent(Event { payload, .. }) => match payload {
                // Ignore viewport changes requested by the timers of panes which aren't active
                // anymore.
                payload if payload.requires_active_pane() && !self.ctx.is_active_pane => (),
                EventType::SearchNext => self.ctx.goto_match(None),
                EventType::Scroll(scroll) => self.ctx.scroll(scroll),
                EventType::BlinkCursor => {
                    // Only change state when timeout isn't reached, since we could get
                    // BlinkCursor and BlinkCursorTimeout events at the same time.
                    //
                    // Timers of panes which aren't active anymore are ignored, so their cursors
                    // are never hidden.
                    if !*self.ctx.cursor_blink_timed_out && self.ctx.is_active_pane {
                        self.ctx.view.cursor_hidden ^= true;
                        *self.ctx.dirty = true;
                    }
                },
                EventType::BlinkCursorTimeout => {
                    // Disable blinking after timeout reached.
                    let window_id = self.ctx.display.window.id();
                    let timer_id =
                        TimerId::for_pane(Topic::BlinkCursor, window_id, self.ctx.pane_id);
                    self.ctx.scheduler.unschedule(timer_id);
                    *self.ctx.cursor_blink_timed_out = true;
                    self.ctx.view.cursor_hidden = false;
                    *self.ctx.dirty = true;
                },
                // Add message only if it's not already queued.
                EventType::Message(message) if !self.ctx.message_buffer.is_queued(&message) => {
                    self.ctx.message_buffer.push(message);
                    self.ctx.display.pending_update.dirty = true;
                },
                EventType::Terminal(event) => match event {
                    TerminalEvent::Title(title) => {
                        // The window always shows the title of its active pane.
                        if !self.ctx.preserve_title
                            && self.ctx.config.window.dynamic_title
                            && self.ctx.is_active_pane
                        {
                            self.ctx.window().set_title(title.clone());
                        }
                        *self.ctx.title = Some(title);
                    },
                    TerminalEvent::ResetTitle => {
                        let window_config = &self.ctx.config.window;
                        if !self.ctx.preserve_title
                            && window_config.dynamic_title
                            && self.ctx.is_active_pane
                        {
                            self.ctx.display.window.set_title(window_config.identity.title.clone());
                        }
                        *self.ctx.title = None;
                    },
                    TerminalEvent::Bell => {
                        // Set window urgency hint when window is not focused.
                        //
                        // The focus of the terminal isn't used here, since the terminals of panes
                        // which aren't active are never focused.
                        let focused = *self.ctx.window_focused;
                        if !focused && self.ctx.terminal.mode().contains(TermMode::URGENCY_HINTS) {
                            self.ctx.window().set_urgent(true);
                        }

                        // Ring the visual bell of the pane itself, which is confined to its
                        // rectangle.
                        self.ctx.view.visual_bell.ring();

                        // Execute bell command.
                        if let Some(bell_command) = &self.ctx.config.bell.command {
                            if self
                                .ctx
                                .prev_bell_cmd
                                .is_none_or(|i| i.elapsed() >= BELL_CMD_COOLDOWN)
                            {
                                self.ctx.spawn_daemon(bell_command.program(), bell_command.args());

                                *self.ctx.prev_bell_cmd = Some(Instant::now());
                            }
                        }
                    },
                    TerminalEvent::ClipboardStore(clipboard_type, content) => {
                        if self.ctx.clipboard_access_allowed() {
                            self.ctx.clipboard.store(clipboard_type, content);
                        }
                    },
                    TerminalEvent::ClipboardLoad(clipboard_type, format) => {
                        if self.ctx.clipboard_access_allowed() {
                            let text = format(self.ctx.clipboard.load(clipboard_type).as_str());
                            self.ctx.write_to_pty(text.into_bytes());
                        }
                    },
                    TerminalEvent::ColorRequest(index, format) => {
                        let color = match self.ctx.terminal().colors()[index] {
                            Some(color) => Rgb(color),
                            // Ignore cursor color requests unless it was changed.
                            None if index == NamedColor::Cursor as usize => return,
                            None => self.ctx.display.colors[index],
                        };
                        self.ctx.write_to_pty(format(color.0).into_bytes());
                    },
                    TerminalEvent::TextAreaSizeRequest(format) => {
                        let text = format(self.ctx.size_info().into());
                        self.ctx.write_to_pty(text.into_bytes());
                    },
                    TerminalEvent::PtyWrite(text) => self.ctx.write_to_pty(text.into_bytes()),
                    // The mouse cursor always matches the terminal of the active pane.
                    TerminalEvent::MouseCursorDirty if self.ctx.is_active_pane => {
                        self.reset_mouse_cursor()
                    },
                    TerminalEvent::MouseCursorDirty => (),
                    TerminalEvent::CursorBlinkingChange => self.ctx.update_cursor_blinking(),
                    TerminalEvent::Exit | TerminalEvent::ChildExit(_) | TerminalEvent::Wakeup => (),
                },
                #[cfg(unix)]
                EventType::IpcConfig(_) | EventType::IpcGetConfig(..) | EventType::Shutdown => (),
                EventType::Message(_)
                | EventType::ConfigReload(_)
                | EventType::CreateWindow(_)
                | EventType::CloseWindow
                | EventType::FocusWindow(_)
                | EventType::Frame => (),
            },
            WinitEvent::WindowEvent { event, .. } => {
                match event {
                    WindowEvent::CloseRequested => self.ctx.close_window(),
                    WindowEvent::ScaleFactorChanged { scale_factor, .. } => {
                        let old_scale_factor =
                            mem::replace(&mut self.ctx.window().scale_factor, scale_factor);

                        let display_update_pending = &mut self.ctx.display.pending_update;

                        // Rescale font size for the new factor.
                        let font_scale = scale_factor as f32 / old_scale_factor as f32;
                        self.ctx.display.font_size = self.ctx.display.font_size.scale(font_scale);

                        let font = self.ctx.config.font.clone();
                        display_update_pending.set_font(font.with_size(self.ctx.display.font_size));
                    },
                    WindowEvent::Resized(size) => {
                        // Ignore resize events to zero in any dimension, to avoid issues with Winit
                        // and the ConPTY. A 0x0 resize will also occur when the window is minimized
                        // on Windows.
                        if size.width == 0 || size.height == 0 {
                            return;
                        }

                        self.ctx.display.pending_update.set_dimensions(size);
                    },
                    WindowEvent::KeyboardInput { event, is_synthetic: false, .. } => {
                        self.key_input(event);
                    },
                    WindowEvent::ModifiersChanged(modifiers) => self.modifiers_input(modifiers),
                    WindowEvent::MouseInput { state, button, .. } => {
                        self.ctx.window().set_mouse_visible(true);
                        self.mouse_input(state, button);
                    },
                    WindowEvent::CursorMoved { position, .. } => {
                        self.ctx.window().set_mouse_visible(true);
                        self.mouse_moved(position);
                    },
                    WindowEvent::MouseWheel { delta, phase, .. } => {
                        self.ctx.window().set_mouse_visible(true);
                        self.mouse_wheel_input(delta, phase);
                    },
                    WindowEvent::Touch(touch) => self.touch(touch),
                    WindowEvent::Focused(is_focused) => {
                        *self.ctx.window_focused = is_focused;
                        self.ctx.terminal.is_focused =
                            pane_is_focused(is_focused, self.ctx.is_active_pane);

                        // When the unfocused hollow is used we must redraw on focus change.
                        if self.ctx.config.cursor.unfocused_hollow {
                            *self.ctx.dirty = true;
                        }

                        // Reset the urgency hint when gaining focus.
                        if is_focused {
                            self.ctx.window().set_urgent(false);
                        }

                        self.ctx.update_cursor_blinking();
                        self.on_focus_change(is_focused);

                        // Ensure IME is disabled while unfocused.
                        self.ctx.window().set_ime_inhibitor(ImeInhibitor::FOCUS, !is_focused);
                    },
                    WindowEvent::Occluded(occluded) => {
                        *self.ctx.occluded = occluded;
                    },
                    WindowEvent::DroppedFile(path) => {
                        let path: String = path.to_string_lossy().into();
                        self.ctx.paste(&(path + " "), true);
                    },
                    WindowEvent::CursorLeft { .. } => {
                        self.ctx.mouse.inside_text_area = false;
                        self.ctx.mouse.pointer = None;

                        if self.ctx.display().highlighted_hint.is_some() {
                            *self.ctx.dirty = true;
                        }
                    },
                    WindowEvent::Ime(ime) => match ime {
                        Ime::Commit(text) => {
                            *self.ctx.dirty = true;
                            // Don't use bracketed paste for single char input.
                            self.ctx.paste(&text, text.chars().count() > 1);
                            self.ctx.update_cursor_blinking();
                        },
                        Ime::Preedit(text, cursor_offset) => {
                            let preedit =
                                (!text.is_empty()).then(|| Preedit::new(text, cursor_offset));

                            if self.ctx.display.ime.preedit() != preedit.as_ref() {
                                self.ctx.display.ime.set_preedit(preedit);
                                self.ctx.update_cursor_blinking();
                                *self.ctx.dirty = true;
                            }
                        },
                        Ime::Enabled => {
                            self.ctx.display.ime.set_enabled(true);
                            *self.ctx.dirty = true;
                        },
                        Ime::Disabled => {
                            self.ctx.display.ime.set_enabled(false);
                            *self.ctx.dirty = true;
                        },
                    },
                    WindowEvent::KeyboardInput { is_synthetic: true, .. }
                    | WindowEvent::ActivationTokenDone { .. }
                    | WindowEvent::DoubleTapGesture { .. }
                    | WindowEvent::TouchpadPressure { .. }
                    | WindowEvent::RotationGesture { .. }
                    | WindowEvent::CursorEntered { .. }
                    | WindowEvent::PinchGesture { .. }
                    | WindowEvent::AxisMotion { .. }
                    | WindowEvent::PanGesture { .. }
                    | WindowEvent::HoveredFileCancelled
                    | WindowEvent::Destroyed
                    | WindowEvent::ThemeChanged(_)
                    | WindowEvent::HoveredFile(_)
                    | WindowEvent::RedrawRequested
                    | WindowEvent::Moved(_) => (),
                }
            },
            WinitEvent::Suspended
            | WinitEvent::NewEvents { .. }
            | WinitEvent::DeviceEvent { .. }
            | WinitEvent::LoopExiting
            | WinitEvent::Resumed
            | WinitEvent::MemoryWarning
            | WinitEvent::AboutToWait => (),
        }
    }
}

#[derive(Debug, Clone)]
pub struct EventProxy {
    proxy: EventLoopProxy<Event>,
    window_id: WindowId,
    pane_id: PaneId,
}

impl EventProxy {
    pub fn new(proxy: EventLoopProxy<Event>, window_id: WindowId, pane_id: PaneId) -> Self {
        Self { proxy, window_id, pane_id }
    }

    /// Send an event to the event loop.
    pub fn send_event(&self, event: EventType) {
        let _ = self.proxy.send_event(Event::for_pane(event, self.window_id, self.pane_id));
    }
}

impl EventListener for EventProxy {
    fn send_event(&self, event: TerminalEvent) {
        let _ = self.proxy.send_event(Event::for_pane(event.into(), self.window_id, self.pane_id));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    use winit::dpi::PhysicalPosition;
    use winit::event::{DeviceId, TouchPhase};

    use crate::message_bar::MessageType;

    /// Grid of 80 columns and 24 lines, with lines above it in its history.
    struct TestGrid {
        history: usize,
    }

    impl Dimensions for TestGrid {
        fn total_lines(&self) -> usize {
            self.screen_lines() + self.history
        }

        fn screen_lines(&self) -> usize {
            24
        }

        fn columns(&self) -> usize {
            80
        }
    }

    #[test]
    fn search_origin_inside_of_grid_is_unchanged() {
        let grid = TestGrid { history: 100 };

        let lines = [Line(-100), Line(-1), Line(0), Line(23)];
        for line in lines {
            for column in [Column(0), Column(17), Column(79)] {
                let origin = Point::new(line, column);
                assert_eq!(search_origin_in_grid(&grid, origin), origin);
            }
        }
    }

    #[test]
    fn search_origin_outside_of_grid_keeps_what_is_inside_of_it() {
        let grid = TestGrid { history: 100 };

        // The search was started in the topmost line, with the origin being the line above it.
        let origin = search_origin_in_grid(&grid, Point::new(Line(-101), Column(17)));
        assert_eq!(origin, Point::new(Line(-100), Column(17)));

        // The terminal has lost lines since the search was started.
        let origin = search_origin_in_grid(&grid, Point::new(Line(30), Column(17)));
        assert_eq!(origin, Point::new(Line(23), Column(17)));

        // The terminal has lost columns since the search was started.
        for line in [Line(-100), Line(5), Line(23)] {
            let origin = search_origin_in_grid(&grid, Point::new(line, Column(120)));
            assert_eq!(origin, Point::new(line, Column(79)));
        }

        // Both are out of bounds.
        let origin = search_origin_in_grid(&grid, Point::new(Line(-101), Column(80)));
        assert_eq!(origin, Point::new(Line(-100), Column(79)));
        let origin = search_origin_in_grid(&grid, Point::new(Line(24), Column(80)));
        assert_eq!(origin, Point::new(Line(23), Column(79)));

        // The alternate screen has no history.
        let grid = TestGrid { history: 0 };
        let origin = search_origin_in_grid(&grid, Point::new(Line(-1), Column(17)));
        assert_eq!(origin, Point::new(Line(0), Column(17)));
    }

    fn window_id() -> WindowId {
        WindowId::from(1)
    }

    fn route(event: Event) -> Route {
        WinitEvent::from(event).route()
    }

    #[test]
    fn pane_events_are_routed_to_their_pane() {
        let pane_id = PaneId::next();

        let clipboard_store = TerminalEvent::ClipboardStore(ClipboardType::Clipboard, "x".into());
        let payloads = [
            EventType::Terminal(TerminalEvent::Bell),
            EventType::Terminal(TerminalEvent::Title("title".into())),
            EventType::Terminal(clipboard_store),
            EventType::Terminal(TerminalEvent::PtyWrite("reply".into())),
            EventType::BlinkCursor,
            EventType::BlinkCursorTimeout,
            EventType::SearchNext,
            EventType::Scroll(Scroll::Delta(1)),
        ];

        for payload in payloads {
            assert_eq!(route(Event::for_pane(payload, window_id(), pane_id)), Route::Pane(pane_id));
        }
    }

    #[test]
    fn terminal_events_without_pane_are_never_handled() {
        let terminal_events = [
            TerminalEvent::Bell,
            TerminalEvent::Title("title".into()),
            TerminalEvent::ResetTitle,
            TerminalEvent::ClipboardStore(ClipboardType::Clipboard, "x".into()),
            TerminalEvent::PtyWrite("reply".into()),
            TerminalEvent::MouseCursorDirty,
            TerminalEvent::CursorBlinkingChange,
            TerminalEvent::Wakeup,
            TerminalEvent::Exit,
        ];

        // Falling back to the active pane would grant it the privileges of another terminal.
        for terminal_event in terminal_events {
            let payload = EventType::Terminal(terminal_event);
            assert_eq!(route(Event::new(payload.clone(), window_id())), Route::Discard);
            assert_eq!(route(Event::new(payload, None)), Route::Discard);
        }
    }

    #[test]
    fn window_events_are_routed_to_active_pane() {
        let message = EventType::Message(Message::new("message".into(), MessageType::Warning));
        assert_eq!(route(Event::new(message.clone(), window_id())), Route::Active);
        assert_eq!(route(Event::new(message, None)), Route::Active);
        assert_eq!(route(Event::new(EventType::Frame, window_id())), Route::Active);

        let events = [
            WindowEvent::Focused(true),
            WindowEvent::CloseRequested,
            WindowEvent::CursorLeft { device_id: DeviceId::dummy() },
        ];
        for event in events {
            let event = WinitEvent::<Event>::WindowEvent { window_id: window_id(), event };
            assert_eq!(event.route(), Route::Active);
        }

        assert_eq!(WinitEvent::<Event>::AboutToWait.route(), Route::Active);
    }

    #[test]
    fn timer_events_without_pane_are_never_handled() {
        let payloads = [
            EventType::Scroll(Scroll::Delta(1)),
            EventType::SearchNext,
            EventType::BlinkCursor,
            EventType::BlinkCursorTimeout,
        ];

        // Timers are always scheduled for the pane they belong to.
        for payload in payloads {
            assert_eq!(route(Event::new(payload.clone(), window_id())), Route::Discard);
            assert_eq!(route(Event::new(payload.clone(), None)), Route::Discard);

            let pane_id = PaneId::next();
            assert_eq!(route(Event::for_pane(payload, window_id(), pane_id)), Route::Pane(pane_id));
        }
    }

    #[test]
    fn scrolling_and_search_timers_require_active_pane() {
        // Both change the viewport, which is only valid for the pane the user is working with.
        assert!(EventType::Scroll(Scroll::Delta(1)).requires_active_pane());
        assert!(EventType::SearchNext.requires_active_pane());

        // Background panes still have to answer their terminal and track their own blinking.
        let other_payloads = [
            EventType::Terminal(TerminalEvent::PtyWrite("reply".into())),
            EventType::Terminal(TerminalEvent::Title("title".into())),
            EventType::Terminal(TerminalEvent::Bell),
            EventType::Terminal(TerminalEvent::CursorBlinkingChange),
            EventType::BlinkCursor,
            EventType::BlinkCursorTimeout,
            EventType::Message(Message::new("message".into(), MessageType::Warning)),
            EventType::Frame,
        ];
        for payload in other_payloads {
            assert!(!payload.requires_active_pane(), "{payload:?}");
        }
    }

    fn touch(id: u64) -> TouchEvent {
        TouchEvent {
            device_id: DeviceId::dummy(),
            phase: TouchPhase::Started,
            location: PhysicalPosition::new(10., 20.),
            force: None,
            id,
        }
    }

    /// IDs of the touches of an invalid gesture in ascending order.
    fn invalid_touches(touch_purpose: &TouchPurpose) -> Option<Vec<u64>> {
        match touch_purpose {
            TouchPurpose::Invalid(slots) => {
                let mut slots: Vec<_> = slots.iter().copied().collect();
                slots.sort_unstable();
                Some(slots)
            },
            _ => None,
        }
    }

    #[test]
    fn invalidated_touch_gesture_keeps_track_of_its_touches() {
        let gestures = [
            (TouchPurpose::Tap(touch(3)), vec![3]),
            (TouchPurpose::Scroll(touch(4)), vec![4]),
            (TouchPurpose::Select(touch(5)), vec![5]),
            (TouchPurpose::ZoomPendingSlot(touch(6)), vec![6]),
            (TouchPurpose::Zoom(TouchZoom::new((touch(7), touch(9)))), vec![7, 9]),
        ];

        for (mut touch_purpose, touches) in gestures {
            touch_purpose.invalidate(None);

            // The gesture is only over once every finger was lifted.
            assert_eq!(invalid_touches(&touch_purpose), Some(touches), "{touch_purpose:?}");
        }

        // More touches can become part of a gesture which is invalid already.
        let mut touch_purpose = TouchPurpose::Scroll(touch(4));
        touch_purpose.invalidate(Some(8));
        assert_eq!(invalid_touches(&touch_purpose), Some(vec![4, 8]));
        touch_purpose.invalidate(Some(2));
        touch_purpose.invalidate(None);
        assert_eq!(invalid_touches(&touch_purpose), Some(vec![2, 4, 8]));

        // A touch is invalid without any other touch as well.
        let mut touch_purpose = TouchPurpose::None;
        touch_purpose.invalidate(Some(1));
        assert_eq!(invalid_touches(&touch_purpose), Some(vec![1]));
    }

    #[test]
    fn touch_gesture_is_only_invalidated_with_touches() {
        let mut touch_purpose = TouchPurpose::None;

        touch_purpose.invalidate(None);

        // The next touch starts a new gesture.
        assert!(matches!(touch_purpose, TouchPurpose::None));
    }

    #[test]
    fn grid_state_of_mouse_is_reset() {
        let mut mouse = Mouse {
            left_button_state: ElementState::Pressed,
            middle_button_state: ElementState::Pressed,
            right_button_state: ElementState::Pressed,
            click_state: ClickState::DoubleClick,
            inside_text_area: true,
            block_hint_launcher_until_motion: true,
            hint_launcher_held_back_since: Some(Instant::now()),
            left_release_ignored: true,
            right_release_ignored: true,
            left_press_focused_pane: true,
            left_press_reported: true,
            middle_press_reported: true,
            right_press_reported: true,
            pointer: Some((57, 123)),
            x: 57,
            y: 123,
            ..Mouse::default()
        };

        mouse.reset_grid_state();

        // Neither a drag nor a multi-click is continued in cells which have moved.
        assert_eq!(mouse.left_button_state, ElementState::Released);
        assert_eq!(mouse.middle_button_state, ElementState::Released);
        assert_eq!(mouse.right_button_state, ElementState::Released);
        assert_eq!(mouse.click_state, ClickState::None);

        // The hint below the mouse is cleared and stays so until the mouse is updated for the
        // new cells.
        assert!(!mouse.inside_text_area);
        assert!(mouse.hint_highlight_dirty);

        // The release of a button which was pressed for other cells never launches a hint.
        assert!(mouse.block_hint_launcher);

        // The pointer itself hasn't moved.
        assert_eq!(mouse.pointer, Some((57, 123)));
        assert_eq!((mouse.x, mouse.y), (57, 123));

        // The buttons are still held by the user, so their releases are still to come.
        assert!(mouse.left_release_ignored);
        assert!(!mouse.middle_release_ignored);
        assert!(mouse.right_release_ignored);

        // No button is held for the application anymore.
        assert_eq!(reported_presses(&mouse), [false; 3]);

        // The pointer still has to move before a hint is launched.
        assert!(mouse.block_hint_launcher_until_motion);

        // The button is still held by the user, whose release launches nothing either.
        assert!(mouse.left_press_focused_pane);

        // Hints are held back for as long as they were before.
        assert!(mouse.hint_launcher_held_back_since.is_some());
    }

    #[test]
    fn hint_launcher_is_held_back_for_clicks_right_after_change() {
        let threshold = Duration::from_millis(400);
        let click = Instant::now();
        let held_back = |since| {
            let mouse = Mouse {
                last_click_timestamp: click,
                hint_launcher_held_back_since: since,
                ..Mouse::default()
            };
            mouse.hint_launcher_held_back(threshold)
        };

        // Nothing is ever held back without a change the user hasn't aimed at.
        assert!(!held_back(None));

        assert!(held_back(Some(click)));
        assert!(held_back(Some(click - Duration::from_millis(399))));

        // A change which is long ago doesn't matter anymore.
        assert!(!held_back(Some(click - Duration::from_millis(400))));
        assert!(!held_back(Some(click - Duration::from_secs(60))));

        // The last click was before the change, so it wasn't aimed at what is there now.
        assert!(held_back(Some(click + Duration::from_millis(1))));
        assert!(held_back(Some(click + Duration::from_secs(60))));
    }

    #[test]
    fn holding_back_hint_launcher_starts_over() {
        let mut mouse = Mouse::default();
        assert_eq!(mouse.hint_launcher_held_back_since, None);

        let before = Instant::now();
        mouse.hold_back_hint_launcher(false);
        let first = mouse.hint_launcher_held_back_since.unwrap();
        assert!((before..=Instant::now()).contains(&first));
        assert!(!mouse.block_hint_launcher_until_motion);

        mouse.hold_back_hint_launcher(true);
        let second = mouse.hint_launcher_held_back_since.unwrap();
        assert!((first..=Instant::now()).contains(&second));
        assert!(mouse.block_hint_launcher_until_motion);

        // Only the motion of the pointer tells that the user is aiming with it again.
        mouse.hold_back_hint_launcher(false);
        assert!(mouse.hint_launcher_held_back_since.unwrap() >= second);
        assert!(mouse.block_hint_launcher_until_motion);
    }

    /// Buttons whose press was reported, in the order left, middle, right.
    fn reported_presses(mouse: &Mouse) -> [bool; 3] {
        [mouse.left_press_reported, mouse.middle_press_reported, mouse.right_press_reported]
    }

    #[test]
    fn reported_press_of_button_is_taken_once() {
        let buttons = [MouseButton::Left, MouseButton::Middle, MouseButton::Right];

        for (index, button) in buttons.into_iter().enumerate() {
            let mut mouse = Mouse::default();
            assert!(!mouse.take_press_reported(button));

            // Every button is tracked on its own.
            mouse.set_press_reported(button, true);
            let mut expected = [false; 3];
            expected[index] = true;
            assert_eq!(reported_presses(&mouse), expected, "{button:?}");

            assert!(mouse.take_press_reported(button), "{button:?}");
            assert!(!mouse.take_press_reported(button), "{button:?}");
            assert_eq!(reported_presses(&mouse), [false; 3]);

            // A press which isn't reported replaces the one which was.
            mouse.set_press_reported(button, true);
            mouse.set_press_reported(button, false);
            assert_eq!(reported_presses(&mouse), [false; 3]);
        }

        // The state of all other buttons isn't tracked.
        for button in [MouseButton::Back, MouseButton::Forward, MouseButton::Other(7)] {
            let mut mouse = Mouse::default();
            mouse.set_press_reported(button, true);
            assert!(!mouse.take_press_reported(button));
            assert_eq!(reported_presses(&mouse), [false; 3]);
        }
    }

    #[test]
    fn forgotten_press_leaves_no_button_held() {
        let held = || Mouse {
            left_button_state: ElementState::Pressed,
            middle_button_state: ElementState::Pressed,
            right_button_state: ElementState::Pressed,
            left_press_focused_pane: true,
            left_press_reported: true,
            middle_press_reported: true,
            right_press_reported: true,
            ..Mouse::default()
        };
        let states = |mouse: &Mouse| {
            [mouse.left_button_state, mouse.middle_button_state, mouse.right_button_state]
        };

        let buttons = [MouseButton::Left, MouseButton::Middle, MouseButton::Right];
        for (index, button) in buttons.into_iter().enumerate() {
            let mut mouse = held();
            mouse.forget_press(button);

            // All other buttons are still held.
            let mut expected_states = [ElementState::Pressed; 3];
            expected_states[index] = ElementState::Released;
            assert_eq!(states(&mouse), expected_states, "{button:?}");

            let mut expected_reports = [true; 3];
            expected_reports[index] = false;
            assert_eq!(reported_presses(&mouse), expected_reports, "{button:?}");

            // Only the left button is pressed for making its pane the active one.
            assert_eq!(mouse.left_press_focused_pane, button != MouseButton::Left);
        }

        // The state of all other buttons isn't tracked.
        let mut mouse = held();
        mouse.forget_press(MouseButton::Back);
        assert_eq!(states(&mouse), [ElementState::Pressed; 3]);
        assert_eq!(reported_presses(&mouse), [true; 3]);
    }

    /// Buttons whose next release is ignored, in the order left, middle, right.
    fn ignored_releases(mouse: &Mouse) -> [bool; 3] {
        [mouse.left_release_ignored, mouse.middle_release_ignored, mouse.right_release_ignored]
    }

    #[test]
    fn ignored_release_of_button_is_taken_once() {
        let mut mouse = Mouse::default();
        assert!(!mouse.take_ignored_release(MouseButton::Left));
        assert!(!mouse.take_ignored_release(MouseButton::Middle));
        assert!(!mouse.take_ignored_release(MouseButton::Right));

        for button in [MouseButton::Left, MouseButton::Middle, MouseButton::Right] {
            let mut mouse = Mouse::default();
            mouse.ignore_next_release(button);
            mouse.ignore_next_release(button);

            // Every button is tracked on its own.
            let ignored = ignored_releases(&mouse);
            assert_eq!(ignored.iter().filter(|ignored| **ignored).count(), 1, "{button:?}");
            for other in [MouseButton::Left, MouseButton::Middle, MouseButton::Right] {
                if other != button {
                    assert!(!mouse.take_ignored_release(other), "{other:?} after {button:?}");
                }
            }

            // Only the next press or release of the button is affected.
            assert!(mouse.take_ignored_release(button), "{button:?}");
            assert!(!mouse.take_ignored_release(button), "{button:?}");
            assert_eq!(ignored_releases(&mouse), [false; 3]);
        }

        // The state of all other buttons isn't tracked.
        for button in [MouseButton::Back, MouseButton::Forward, MouseButton::Other(7)] {
            let mut mouse = Mouse::default();
            mouse.ignore_next_release(button);
            assert!(!mouse.take_ignored_release(button));
        }
    }

    /// Terminal with 40 columns and 15 lines of 10 by 20 pixels, without padding.
    fn pane_size() -> SizeInfo {
        SizeInfo::new(400., 300., 10., 20., 0., 0., false)
    }

    fn mouse(x: usize, y: usize) -> Mouse {
        Mouse { x, y, ..Mouse::default() }
    }

    #[test]
    fn mouse_position_of_pane_filling_window_is_unchanged() {
        let pane = Rect::new(0, 0, 400, 300);

        assert_eq!(mouse(0, 0).position(pane), (0, 0));
        assert_eq!(mouse(57, 123).position(pane), (57, 123));
        assert_eq!(mouse(399, 299).position(pane), (399, 299));

        // Positions of a window which was bigger are kept.
        assert_eq!(mouse(500, 400).position(pane), (500, 400));

        assert_eq!(mouse(57, 123).point(&pane_size(), pane, 0), Point::new(Line(6), Column(5)));
    }

    #[test]
    fn mouse_position_is_relative_to_pane() {
        let pane = Rect::new(400, 300, 400, 300);

        assert_eq!(mouse(400, 300).position(pane), (0, 0));
        assert_eq!(mouse(457, 423).position(pane), (57, 123));
        assert_eq!(mouse(799, 599).position(pane), (399, 299));

        // Only the position of the pane matters.
        assert_eq!(mouse(457, 423).position(Rect::new(400, 300, 1, 1)), (57, 123));
    }

    #[test]
    fn mouse_position_outside_of_pane_is_clamped_to_its_origin() {
        let pane = Rect::new(400, 300, 400, 300);

        assert_eq!(mouse(0, 0).position(pane), (0, 0));
        assert_eq!(mouse(399, 423).position(pane), (0, 123));
        assert_eq!(mouse(457, 299).position(pane), (57, 0));
    }

    #[test]
    fn mouse_point_is_cell_of_pane() {
        let size = pane_size();

        // Panes of a window with 800 by 600 pixels.
        let top_right = Rect::new(400, 0, 400, 300);
        let bottom_left = Rect::new(0, 300, 400, 300);
        let bottom_right = Rect::new(400, 300, 400, 300);

        let point = |x, y, pane| mouse(x, y).point(&size, pane, 0);

        assert_eq!(point(400, 0, top_right), Point::new(Line(0), Column(0)));
        assert_eq!(point(457, 123, top_right), Point::new(Line(6), Column(5)));
        assert_eq!(point(57, 423, bottom_left), Point::new(Line(6), Column(5)));
        assert_eq!(point(457, 423, bottom_right), Point::new(Line(6), Column(5)));
        assert_eq!(point(799, 599, bottom_right), Point::new(Line(14), Column(39)));

        // The closest cell is used for positions outside of the pane.
        assert_eq!(point(0, 0, bottom_right), Point::new(Line(0), Column(0)));
        assert_eq!(point(57, 423, bottom_right), Point::new(Line(6), Column(0)));
        assert_eq!(point(457, 123, bottom_right), Point::new(Line(0), Column(5)));
    }

    #[test]
    fn mouse_point_respects_padding_and_scrollback_of_pane() {
        let size = SizeInfo::new(400., 300., 10., 20., 15., 25., false);
        let pane = Rect::new(400, 300, 400, 300);

        // The padding is part of the pane.
        assert_eq!(mouse(400, 300).point(&size, pane, 0), Point::new(Line(0), Column(0)));
        assert_eq!(mouse(414, 324).point(&size, pane, 0), Point::new(Line(0), Column(0)));
        assert_eq!(mouse(425, 345).point(&size, pane, 0), Point::new(Line(1), Column(1)));
        assert_eq!(mouse(799, 599).point(&size, pane, 0), Point::new(Line(11), Column(36)));

        assert_eq!(mouse(425, 345).point(&size, pane, 3), Point::new(Line(-2), Column(1)));
    }

    #[test]
    fn cycling_follows_order_and_wraps_around() {
        let windows = [7, 3, 9];

        assert_eq!(cycle_neighbor(&windows, 7, CycleDirection::Next), Some(3));
        assert_eq!(cycle_neighbor(&windows, 3, CycleDirection::Next), Some(9));
        assert_eq!(cycle_neighbor(&windows, 9, CycleDirection::Next), Some(7));

        assert_eq!(cycle_neighbor(&windows, 7, CycleDirection::Previous), Some(9));
        assert_eq!(cycle_neighbor(&windows, 9, CycleDirection::Previous), Some(3));
        assert_eq!(cycle_neighbor(&windows, 3, CycleDirection::Previous), Some(7));
    }

    #[test]
    fn two_windows_toggle_in_both_directions() {
        let windows = [1, 2];

        for direction in [CycleDirection::Next, CycleDirection::Previous] {
            assert_eq!(cycle_neighbor(&windows, 1, direction), Some(2));
            assert_eq!(cycle_neighbor(&windows, 2, direction), Some(1));
        }
    }

    #[test]
    fn cycling_requires_another_window() {
        for direction in [CycleDirection::Next, CycleDirection::Previous] {
            assert_eq!(cycle_neighbor(&[1], 1, direction), None);
            assert_eq!(cycle_neighbor::<u8>(&[], 1, direction), None);

            // Windows which have been closed already have no neighbors.
            assert_eq!(cycle_neighbor(&[1, 2, 3], 4, direction), None);
        }
    }
}
