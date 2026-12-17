//! Terminal window context.

use std::error::Error;
use std::fs::File;
use std::io::Write;
use std::mem;
use std::rc::Rc;
use std::time::Instant;

use glutin::config::Config as GlutinConfig;
use glutin::display::GetGlDisplay;
#[cfg(all(feature = "x11", not(any(target_os = "macos", windows))))]
use glutin::platform::x11::X11GlConfigExt;
use log::error;
use serde_json as json;
use winit::event::{ElementState, Event as WinitEvent, Modifiers, WindowEvent};
use winit::event_loop::{ActiveEventLoop, EventLoopProxy};
use winit::raw_window_handle::HasDisplayHandle;
use winit::window::WindowId;

use alacritty_terminal::event::Event as TerminalEvent;
use alacritty_terminal::event_loop::Notifier;
use alacritty_terminal::grid::{Dimensions, Scroll};
use alacritty_terminal::index::Direction;
use alacritty_terminal::term::test::TermSize;
use alacritty_terminal::term::{Term, TermMode};

use crate::batch::{self, Batch, BatchHandler};
use crate::cli::{ParsedOptions, WindowOptions};
use crate::clipboard::Clipboard;
use crate::config::UiConfig;
use crate::display::Display;
use crate::display::window::{ImeInhibitor, Window};
use crate::event::{
    self, ActionContext, ClickState, Event, EventProxy, Mouse, SearchState, TouchPurpose,
};
use crate::input::ActionContext as _;
#[cfg(unix)]
use crate::logging::LOG_TARGET_IPC_CONFIG;
use crate::message_bar::MessageBuffer;
use crate::pane::{Pane, PaneId, PaneOp, Panes, Removal, pane_is_focused};
use crate::scheduler::Scheduler;
use crate::{input, renderer};

/// Input processor for the terminal of a pane.
type PaneProcessor<'a> = input::Processor<EventProxy, ActionContext<'a, Notifier, EventProxy>>;

/// Event context for one individual Alacritty window.
pub struct WindowContext {
    // NOTE: The panes must be the first field, so dropping the window still requests the shutdown
    // of its PTYs before the display is destroyed.
    panes: Panes<Pane>,
    pane_ops: Vec<PaneOp>,
    focused: bool,
    pub message_buffer: MessageBuffer,
    pub display: Display,
    pub dirty: bool,
    event_queue: Vec<WinitEvent<Event>>,
    prev_bell_cmd: Option<Instant>,
    modifiers: Modifiers,
    mouse: Mouse,
    touch: TouchPurpose,
    occluded: bool,
    preserve_title: bool,
    window_config: ParsedOptions,
    config: Rc<UiConfig>,
}

impl WindowContext {
    /// Create initial window context that does bootstrapping the graphics API we're going to use.
    pub fn initial(
        event_loop: &ActiveEventLoop,
        proxy: EventLoopProxy<Event>,
        config: Rc<UiConfig>,
        mut options: WindowOptions,
    ) -> Result<Self, Box<dyn Error>> {
        let raw_display_handle = event_loop.display_handle().unwrap().as_raw();

        let mut identity = config.window.identity.clone();
        options.window_identity.override_identity_config(&mut identity);

        // Windows has different order of GL platform initialization compared to any other platform;
        // it requires the window first.
        #[cfg(windows)]
        let window = Window::new(event_loop, &config, &identity, &mut options)?;
        #[cfg(windows)]
        let raw_window_handle = Some(window.raw_window_handle());

        #[cfg(not(windows))]
        let raw_window_handle = None;

        let gl_display = renderer::platform::create_gl_display(
            raw_display_handle,
            raw_window_handle,
            config.debug.prefer_egl,
        )?;
        let gl_config = renderer::platform::pick_gl_config(&gl_display, raw_window_handle)?;

        #[cfg(not(windows))]
        let window = Window::new(
            event_loop,
            &config,
            &identity,
            &mut options,
            #[cfg(all(feature = "x11", not(any(target_os = "macos", windows))))]
            gl_config.x11_visual(),
        )?;

        // Create context.
        let gl_context =
            renderer::platform::create_gl_context(&gl_display, &gl_config, raw_window_handle)?;

        let display = Display::new(window, gl_context, &config, false)?;

        Self::new(display, config, options, proxy)
    }

    /// Create additional context with the graphics platform other windows are using.
    pub fn additional(
        gl_config: &GlutinConfig,
        event_loop: &ActiveEventLoop,
        proxy: EventLoopProxy<Event>,
        config: Rc<UiConfig>,
        mut options: WindowOptions,
        config_overrides: ParsedOptions,
    ) -> Result<Self, Box<dyn Error>> {
        let gl_display = gl_config.display();

        let mut identity = config.window.identity.clone();
        options.window_identity.override_identity_config(&mut identity);

        // Check if new window will be opened as a tab.
        // This must be done before `Window::new()`, which unsets `window_tabbing_id`.
        #[cfg(target_os = "macos")]
        let tabbed = options.window_tabbing_id.is_some();
        #[cfg(not(target_os = "macos"))]
        let tabbed = false;

        let window = Window::new(
            event_loop,
            &config,
            &identity,
            &mut options,
            #[cfg(all(feature = "x11", not(any(target_os = "macos", windows))))]
            gl_config.x11_visual(),
        )?;

        // Create context.
        let raw_window_handle = window.raw_window_handle();
        let gl_context =
            renderer::platform::create_gl_context(&gl_display, gl_config, Some(raw_window_handle))?;

        let display = Display::new(window, gl_context, &config, tabbed)?;

        let mut window_context = Self::new(display, config, options, proxy)?;

        // Set the config overrides at startup.
        //
        // These are already applied to `config`, so no update is necessary.
        window_context.window_config = config_overrides;

        Ok(window_context)
    }

    /// Create a new terminal window context.
    fn new(
        display: Display,
        config: Rc<UiConfig>,
        options: WindowOptions,
        proxy: EventLoopProxy<Event>,
    ) -> Result<Self, Box<dyn Error>> {
        let mut pty_config = config.pty_config();
        options.terminal_options.override_pty_config(&mut pty_config);

        let preserve_title = options.window_identity.title.is_some();

        // Create the terminal of the window's initial pane.
        let pane = Pane::new(&config, &pty_config, &display.size_info, display.window.id(), proxy)?;

        // Create context for the Alacritty window.
        Ok(WindowContext {
            preserve_title,
            panes: Panes::from_pane(pane),
            display,
            config,
            prev_bell_cmd: Default::default(),
            message_buffer: Default::default(),
            window_config: Default::default(),
            event_queue: Default::default(),
            pane_ops: Default::default(),
            focused: Default::default(),
            modifiers: Default::default(),
            occluded: Default::default(),
            mouse: Default::default(),
            touch: Default::default(),
            dirty: Default::default(),
        })
    }

    /// Update the terminal window to the latest config.
    pub fn update_config(&mut self, new_config: Rc<UiConfig>) {
        let old_config = mem::replace(&mut self.config, new_config);

        // Apply ipc config if there are overrides.
        self.config = self.window_config.override_config_rc(self.config.clone());

        self.display.update_config(&self.config);
        for (_, pane) in self.panes.iter() {
            pane.terminal.lock().set_options(self.config.term_options());
        }

        // Reload cursor if its thickness has changed.
        if (old_config.cursor.thickness() - self.config.cursor.thickness()).abs() > f32::EPSILON {
            self.display.pending_update.set_cursor_dirty();
        }

        if old_config.font != self.config.font {
            let scale_factor = self.display.window.scale_factor as f32;
            // Do not update font size if it has been changed at runtime.
            if self.display.font_size == old_config.font.size().scale(scale_factor) {
                self.display.font_size = self.config.font.size().scale(scale_factor);
            }

            let font = self.config.font.clone().with_size(self.display.font_size);
            self.display.pending_update.set_font(font);
        }

        // Always reload the theme to account for auto-theme switching.
        self.display.window.set_theme(self.config.window.theme());

        // Update display if either padding options or resize increments were changed.
        let window_config = &old_config.window;
        if window_config.padding(1.) != self.config.window.padding(1.)
            || window_config.dynamic_padding != self.config.window.dynamic_padding
            || window_config.resize_increments != self.config.window.resize_increments
        {
            self.display.pending_update.dirty = true;
        }

        // Update title on config reload according to the following table.
        //
        // │cli │ dynamic_title │ current_title == old_config ││ set_title │
        // │ Y  │       _       │              _              ││     N     │
        // │ N  │       Y       │              Y              ││     Y     │
        // │ N  │       Y       │              N              ││     N     │
        // │ N  │       N       │              _              ││     Y     │
        if !self.preserve_title
            && (!self.config.window.dynamic_title
                || self.display.window.title() == old_config.window.identity.title)
        {
            self.display.window.set_title(self.config.window.identity.title.clone());
        }

        let opaque = self.config.window_opacity() >= 1.;

        // Disable shadows for transparent windows on macOS.
        #[cfg(target_os = "macos")]
        self.display.window.set_has_shadow(opaque);

        #[cfg(target_os = "macos")]
        self.display.window.set_option_as_alt(self.config.window.option_as_alt());

        // Change opacity and blur state.
        self.display.window.set_transparent(!opaque);
        self.display.window.set_blur(self.config.window.blur);

        // Update hint keys.
        self.display.hint_state.update_alphabet(self.config.hints.alphabet());

        // Update cursor blinking.
        let window_id = self.display.window.id();
        for (pane_id, _) in self.panes.iter() {
            let event_type = TerminalEvent::CursorBlinkingChange.into();
            let event = Event::for_pane(event_type, window_id, pane_id);
            self.event_queue.push(event.into());
        }

        self.dirty = true;
    }

    /// Get reference to the window's configuration.
    #[cfg(unix)]
    pub fn config(&self) -> &UiConfig {
        &self.config
    }

    /// Clear the window config overrides.
    #[cfg(unix)]
    pub fn reset_window_config(&mut self, config: Rc<UiConfig>) {
        // Clear previous window errors.
        self.message_buffer.remove_target(LOG_TARGET_IPC_CONFIG);

        self.window_config.clear();

        // Reload current config to pull new IPC config.
        self.update_config(config);
    }

    /// Add new window config overrides.
    #[cfg(unix)]
    pub fn add_window_config(&mut self, config: Rc<UiConfig>, options: &ParsedOptions) {
        // Clear previous window errors.
        self.message_buffer.remove_target(LOG_TARGET_IPC_CONFIG);

        self.window_config.extend_from_slice(options);

        // Reload current config to pull new IPC config.
        self.update_config(config);
    }

    /// Draw the window.
    pub fn draw(&mut self, scheduler: &mut Scheduler) {
        self.display.window.requested_redraw = false;

        if self.occluded {
            return;
        }

        self.dirty = false;

        // Force the display to process any pending display update.
        self.display.process_renderer_update();

        // Request immediate re-draw if visual bell animation is not finished yet.
        if !self.display.visual_bell.completed() {
            // We can get an OS redraw which bypasses alacritty's frame throttling, thus
            // marking the window as dirty when we don't have frame yet.
            if self.display.window.has_frame {
                self.display.window.request_redraw();
            } else {
                self.dirty = true;
            }
        }

        // Ensure the terminal has the size of the display, which is assumed while drawing.
        let pane = self.panes.active_mut();
        pane.resize(&self.display.size_info);

        // Redraw the window.
        let terminal = pane.terminal.lock();
        self.display.draw(
            terminal,
            scheduler,
            &self.message_buffer,
            &self.config,
            &mut pane.search_state,
        );
    }

    /// Process events for this terminal window.
    pub fn handle_event(
        &mut self,
        #[cfg(target_os = "macos")] event_loop: &ActiveEventLoop,
        event_proxy: &EventLoopProxy<Event>,
        clipboard: &mut Clipboard,
        scheduler: &mut Scheduler,
        event: WinitEvent<Event>,
    ) {
        match event {
            WinitEvent::AboutToWait
            | WinitEvent::WindowEvent { event: WindowEvent::RedrawRequested, .. } => {
                // Skip further event handling with no staged updates.
                if self.event_queue.is_empty() {
                    return;
                }

                // Continue to process all pending events.
            },
            event => {
                self.event_queue.push(event);
                return;
            },
        }

        // Don't call `request_redraw` when event is `RedrawRequested` since the `dirty` flag
        // represents the current frame, but redraw is for the next frame.
        let request_redraw =
            !matches!(event, WinitEvent::WindowEvent { event: WindowEvent::RedrawRequested, .. });

        self.process_events(
            #[cfg(target_os = "macos")]
            event_loop,
            event_proxy,
            clipboard,
            scheduler,
            request_redraw,
        );
    }

    /// Process all pending events and update the display.
    fn process_events(
        &mut self,
        #[cfg(target_os = "macos")] event_loop: &ActiveEventLoop,
        event_proxy: &EventLoopProxy<Event>,
        clipboard: &mut Clipboard,
        scheduler: &mut Scheduler,
        request_redraw: bool,
    ) {
        let old_focused = self.focused;

        // Handle the events in the order they were received, batching successive events for the
        // same pane to ensure only the terminal of that one pane is locked at any time.
        //
        // The last batch is always the one of the active pane, even if it is empty, since its
        // terminal has to stay locked for updating the display.
        let events = mem::take(&mut self.event_queue);
        let mut handler = EventHandler {
            old_is_searching: self.panes.active().search_state.history_index.is_some(),
            display_updated: false,
            window: self,
            #[cfg(target_os = "macos")]
            event_loop,
            event_proxy,
            clipboard,
            scheduler,
        };
        batch::handle_batches(&mut handler, events);
        let display_updated = handler.display_updated;

        // Apply the new size to the panes which aren't visible, since all panes share the display.
        if display_updated {
            self.sync_pane_sizes();
        }

        // Ensure a focus change of the window never leaves any other pane focused.
        if self.focused != old_focused {
            self.sync_focus();
        }

        if self.dirty && self.display.window.has_frame && !self.occluded && request_redraw {
            self.display.window.request_redraw();
        }
    }

    /// ID of this terminal context.
    pub fn id(&self) -> WindowId {
        self.display.window.id()
    }

    /// Check if the pane with the supplied ID is the one displayed by this window.
    pub fn is_active_pane(&self, pane_id: PaneId) -> bool {
        self.panes.is_active(pane_id)
    }

    /// Remember that the shell of a pane has exited.
    pub fn mark_pane_exited(&mut self, pane_id: PaneId) {
        if let Some(pane) = self.panes.get_mut(pane_id) {
            pane.mark_exited();
        }
    }

    /// Handle the exit of a pane's terminal.
    ///
    /// The pane is removed from the window, unless it is the last one or the user asked to hold
    /// the window. Exits of panes which have been closed already are ignored.
    ///
    /// Returns `true` if the last pane has exited and the entire window must be closed instead.
    #[must_use]
    pub fn handle_pane_exit(
        &mut self,
        #[cfg(target_os = "macos")] event_loop: &ActiveEventLoop,
        event_proxy: &EventLoopProxy<Event>,
        clipboard: &mut Clipboard,
        scheduler: &mut Scheduler,
        pane_id: PaneId,
    ) -> bool {
        self.mark_pane_exited(pane_id);

        // Don't remove the pane when its terminal exits if user asked to hold the window.
        if self.display.window.hold {
            return false;
        }

        // Handle all input received by the active pane before it is replaced, to ensure another
        // pane never receives input which wasn't meant for it.
        if self.panes.is_active(pane_id) && self.panes.len() > 1 {
            self.handle_event(
                #[cfg(target_os = "macos")]
                event_loop,
                event_proxy,
                clipboard,
                scheduler,
                WinitEvent::AboutToWait,
            );
        }

        let mut handler = EventHandler {
            old_is_searching: false,
            display_updated: false,
            window: self,
            #[cfg(target_os = "macos")]
            event_loop,
            event_proxy,
            clipboard,
            scheduler,
        };
        let removal = handler.remove_pane(pane_id);

        // Update the display, since a different pane might be active now.
        if let Removal::Removed(()) = removal {
            self.process_events(
                #[cfg(target_os = "macos")]
                event_loop,
                event_proxy,
                clipboard,
                scheduler,
                true,
            );
        }

        removal.closes_window()
    }

    /// Update the focus of all terminals, ensuring only the active pane can be focused.
    fn sync_focus(&mut self) {
        for (pane_id, pane) in self.panes.iter() {
            let is_focused = pane_is_focused(self.focused, self.panes.is_active(pane_id));
            pane.terminal.lock().is_focused = is_focused;
        }
    }

    /// Resize all terminals to the size of the display.
    fn sync_pane_sizes(&mut self) {
        for (_, pane) in self.panes.iter_mut() {
            pane.resize(&self.display.size_info);
        }
    }

    /// Write the ref test results to the disk.
    pub fn write_ref_test_results(&self) {
        // Dump grid state.
        let mut grid = self.panes.active().terminal.lock().grid().clone();
        grid.initialize_all();
        grid.truncate();

        let serialized_grid = json::to_string(&grid).expect("serialize grid");

        let size_info = &self.display.size_info;
        let size = TermSize::new(size_info.columns(), size_info.screen_lines());
        let serialized_size = json::to_string(&size).expect("serialize size");

        let serialized_config = format!("{{\"history_size\":{}}}", grid.history_size());

        File::create("./grid.json")
            .and_then(|mut f| f.write_all(serialized_grid.as_bytes()))
            .expect("write grid.json");

        File::create("./size.json")
            .and_then(|mut f| f.write_all(serialized_size.as_bytes()))
            .expect("write size.json");

        File::create("./config.json")
            .and_then(|mut f| f.write_all(serialized_config.as_bytes()))
            .expect("write config.json");
    }

    /// Update the display after handling the events of the active pane.
    ///
    /// Returns `true` if pending changes were submitted to the display.
    fn update_display(
        ctx: &mut ActionContext<'_, Notifier, EventProxy>,
        old_is_searching: bool,
    ) -> bool {
        // Process DisplayUpdate events.
        let display_updated = ctx.display.pending_update.dirty;
        if display_updated {
            Self::submit_display_update(
                ctx.terminal,
                ctx.display,
                ctx.notifier,
                ctx.message_buffer,
                ctx.search_state,
                old_is_searching,
                ctx.config,
            );
            *ctx.dirty = true;
        }

        if *ctx.dirty || ctx.mouse.hint_highlight_dirty {
            *ctx.dirty |= ctx.display.update_highlighted_hints(
                ctx.terminal,
                ctx.config,
                ctx.mouse,
                ctx.modifiers.state(),
            );
            ctx.mouse.hint_highlight_dirty = false;
        }

        display_updated
    }

    /// Submit the pending changes to the `Display`.
    fn submit_display_update(
        terminal: &mut Term<EventProxy>,
        display: &mut Display,
        notifier: &mut Notifier,
        message_buffer: &MessageBuffer,
        search_state: &mut SearchState,
        old_is_searching: bool,
        config: &UiConfig,
    ) {
        // Compute cursor positions before resize.
        let num_lines = terminal.screen_lines();
        let cursor_at_bottom = terminal.grid().cursor.point.line + 1 == num_lines;
        let origin_at_bottom = if terminal.mode().contains(TermMode::VI) {
            terminal.vi_mode_cursor.point.line == num_lines - 1
        } else {
            search_state.direction == Direction::Left
        };

        display.handle_update(terminal, notifier, message_buffer, search_state, config);

        let new_is_searching = search_state.history_index.is_some();
        if !old_is_searching && new_is_searching {
            // Scroll on search start to make sure origin is visible with minimal viewport motion.
            let display_offset = terminal.grid().display_offset();
            if display_offset == 0 && cursor_at_bottom && !origin_at_bottom {
                terminal.scroll_display(Scroll::Delta(1));
            } else if display_offset != 0 && origin_at_bottom {
                terminal.scroll_display(Scroll::Delta(-1));
            }
        }
    }
}

/// Window with the state required for handling its events.
struct EventHandler<'a> {
    window: &'a mut WindowContext,
    #[cfg(target_os = "macos")]
    event_loop: &'a ActiveEventLoop,
    event_proxy: &'a EventLoopProxy<Event>,
    clipboard: &'a mut Clipboard,
    scheduler: &'a mut Scheduler,

    /// Whether the search of the active pane was active before its events were handled.
    old_is_searching: bool,

    /// Whether pending changes were submitted to the display.
    display_updated: bool,
}

impl EventHandler<'_> {
    /// Run a function with the terminal of a pane locked.
    ///
    /// Returns `None` if no pane with this ID exists.
    fn with_pane<R>(
        &mut self,
        pane_id: PaneId,
        f: impl FnOnce(&mut PaneProcessor<'_>) -> R,
    ) -> Option<R> {
        let window = &mut *self.window;
        let is_active_pane = window.panes.is_active(pane_id);
        let pane = window.panes.get_mut(pane_id)?;

        let mut terminal = pane.terminal.lock();

        let context = ActionContext {
            pane_id,
            is_active_pane,
            cursor_blink_timed_out: &mut pane.cursor_blink_timed_out,
            prev_bell_cmd: &mut window.prev_bell_cmd,
            message_buffer: &mut window.message_buffer,
            inline_search_state: &mut pane.inline_search_state,
            search_state: &mut pane.search_state,
            window_focused: &mut window.focused,
            modifiers: &mut window.modifiers,
            pane_ops: &mut window.pane_ops,
            notifier: &mut pane.notifier,
            display: &mut window.display,
            title: &mut pane.title,
            mouse: &mut window.mouse,
            touch: &mut window.touch,
            dirty: &mut window.dirty,
            occluded: &mut window.occluded,
            terminal: &mut terminal,
            #[cfg(not(windows))]
            master_fd: pane.master_fd,
            #[cfg(not(windows))]
            shell_pid: pane.shell_pid,
            #[cfg(not(windows))]
            child_exited: pane.child_exited,
            preserve_title: window.preserve_title,
            config: &window.config,
            event_proxy: self.event_proxy,
            #[cfg(target_os = "macos")]
            event_loop: self.event_loop,
            clipboard: &mut *self.clipboard,
            scheduler: &mut *self.scheduler,
        };
        let mut processor = input::Processor::new(context);

        Some(f(&mut processor))
    }

    /// Apply the pane operations requested while handling events.
    ///
    /// No terminal may be locked while calling this.
    fn apply_pane_ops(&mut self) {
        for pane_op in mem::take(&mut self.window.pane_ops) {
            match pane_op {
                PaneOp::Create => self.create_pane(),
                PaneOp::FocusNext => {
                    if let Some(pane_id) = self.window.panes.next_pane() {
                        self.activate_pane(pane_id);
                    }
                },
                PaneOp::FocusPrevious => {
                    if let Some(pane_id) = self.window.panes.previous_pane() {
                        self.activate_pane(pane_id);
                    }
                },
                PaneOp::Close(pane_id) => {
                    // Closing the last pane closes its window.
                    if self.remove_pane(pane_id).closes_window() {
                        event::close_window(&mut self.window.display.window, self.event_proxy);
                    }
                },
            }
        }
    }

    /// Create a new pane running the user's shell and make it the active one.
    fn create_pane(&mut self) {
        let window = &mut *self.window;

        // Ref tests only record the terminal of a single pane.
        if window.config.debug.ref_test {
            return;
        }

        // Always use the configured shell, since the window's command is only meant to run once.
        let mut pty_config = window.config.pty_config();
        pty_config.drain_on_exit = window.display.window.hold;

        // Start the shell in the working directory of the active pane.
        #[cfg(not(windows))]
        if let Some(working_directory) = window.panes.active().working_directory() {
            if working_directory.is_dir() {
                pty_config.working_directory = Some(working_directory);
            }
        }

        let pane = Pane::new(
            &window.config,
            &pty_config,
            &window.display.size_info,
            window.display.window.id(),
            self.event_proxy.clone(),
        );

        match pane {
            Ok(pane) => {
                let pane_id = window.panes.add(pane);
                self.activate_pane(pane_id);
            },
            Err(err) => error!("Could not create pane: {err:?}"),
        }
    }

    /// Remove a pane from the window, shutting down its PTY.
    ///
    /// The last remaining pane is never removed, since the entire window must be closed instead.
    /// Panes which have been closed already are ignored.
    #[must_use]
    fn remove_pane(&mut self, pane_id: PaneId) -> Removal<()> {
        // Switch to the pane taking over before the active pane is gone.
        if self.window.panes.is_active(pane_id) {
            if let Some(successor) = self.window.panes.successor() {
                self.activate_pane(successor);
            }
        }

        match self.window.panes.remove(pane_id) {
            Removal::Removed(pane) => {
                // Unschedule pending events of the pane.
                self.scheduler.unschedule_pane(pane_id);

                // Shutdown the PTY of the pane.
                drop(pane);

                Removal::Removed(())
            },
            Removal::LastPane => Removal::LastPane,
            Removal::Missing => Removal::Missing,
        }
    }

    /// Change the active pane.
    ///
    /// This is the only place where the active pane of a window is changed, since the window and
    /// its display hold state which is only valid for the terminal of the active pane.
    ///
    /// No terminal may be locked while calling this.
    fn activate_pane(&mut self, pane_id: PaneId) {
        let old_pane_id = self.window.panes.active_id();
        if pane_id == old_pane_id || !self.window.panes.contains(pane_id) {
            return;
        }

        let window_focused = self.window.focused;

        // Leave the old pane.
        self.with_pane(old_pane_id, |processor| {
            // The search bar is shared by all panes, so searches never stay active in background.
            //
            // The pane isn't necessarily left by the user, so the focused match is not selected.
            if processor.ctx.search_active() {
                processor.ctx.abort_search();
            }
            processor.ctx.inline_search_state.char_pending = false;

            if window_focused {
                processor.on_focus_change(false);
            }
        });

        // Stop cursor blinking, delayed search and selection scrolling of the old pane.
        self.scheduler.unschedule_pane(old_pane_id);

        let window = &mut *self.window;
        window.panes.set_active(pane_id);
        window.sync_focus();

        // Reset all state which is only valid for the terminal of the old pane.
        window.display.reset_terminal_state();
        window.mouse.left_button_state = ElementState::Released;
        window.mouse.middle_button_state = ElementState::Released;
        window.mouse.right_button_state = ElementState::Released;
        window.mouse.click_state = ClickState::None;
        window.mouse.hint_highlight_dirty = true;

        // Ensure the new pane has the size of the display, which is shared by all panes.
        window.panes.active_mut().resize(&window.display.size_info);

        // Show the title of the new pane.
        if !window.preserve_title && window.config.window.dynamic_title {
            let title = match &window.panes.active().title {
                Some(title) => title.clone(),
                None => window.config.window.identity.title.clone(),
            };
            window.display.window.set_title(title);
        }

        // Enter the new pane.
        self.with_pane(pane_id, |processor| {
            if window_focused {
                processor.on_focus_change(true);
            }

            // We don't want IME in Vi mode.
            let vi_mode = processor.ctx.terminal.mode().contains(TermMode::VI);
            processor.ctx.display.window.set_ime_inhibitor(ImeInhibitor::VI, vi_mode);

            processor.ctx.update_cursor_blinking();
            processor.reset_mouse_cursor();
        });

        // The new pane never has an active search.
        self.old_is_searching = false;

        self.window.dirty = true;
    }
}

impl BatchHandler<WinitEvent<Event>> for EventHandler<'_> {
    fn active_pane(&self) -> PaneId {
        self.window.panes.active_id()
    }

    fn has_pane(&self, pane_id: PaneId) -> bool {
        self.window.panes.contains(pane_id)
    }

    fn handle_batch(&mut self, batch: &mut Batch<'_, WinitEvent<Event>>) {
        let old_is_searching = self.old_is_searching;

        let display_updated = self.with_pane(batch.pane_id(), |processor| {
            while let Some(event) = batch.next_event() {
                processor.handle_event(event);

                // Pane operations must be applied before any other event is handled, which
                // requires unlocking the terminal first.
                if !processor.ctx.pane_ops.is_empty() {
                    batch.interrupt();
                }
            }

            // Keep the terminal of the last batch locked for updating the display.
            batch.is_last() && WindowContext::update_display(&mut processor.ctx, old_is_searching)
        });

        self.display_updated |= display_updated.unwrap_or(false);

        self.apply_pane_ops();
    }
}
