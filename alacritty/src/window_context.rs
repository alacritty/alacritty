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
use winit::event::{Event as WinitEvent, Modifiers, MouseButton, WindowEvent};
use winit::event_loop::{ActiveEventLoop, EventLoopProxy};
use winit::raw_window_handle::HasDisplayHandle;
use winit::window::WindowId;

use alacritty_terminal::event::Event as TerminalEvent;
use alacritty_terminal::event_loop::Notifier;
use alacritty_terminal::grid::{Dimensions, Scroll};
use alacritty_terminal::index::Direction;
use alacritty_terminal::term::test::TermSize;
use alacritty_terminal::term::{Term, TermMode};

use crate::batch;
use crate::cli::{ParsedOptions, WindowOptions};
use crate::clipboard::Clipboard;
use crate::config::UiConfig;
use crate::display::window::{ImeInhibitor, Window};
use crate::display::{Display, PaneView, new_pane_size_info, pane_is_drawn, pane_size_info};
use crate::event::{self, ActionContext, Event, EventProxy, Mouse, SearchState, TouchPurpose};
use crate::input::ActionContext as _;
use crate::layout::{Geometry, Layout, MinSize, Rect};
#[cfg(unix)]
use crate::logging::LOG_TARGET_IPC_CONFIG;
use crate::message_bar::{Message, MessageBuffer};
use crate::pane::{Pane, PaneId, PaneOp, Panes, pane_is_focused, pane_message};
use crate::pane_host::{self, HandleEvent, PaneHost};
use crate::scheduler::{Scheduler, TimerId, Topic};
use crate::{input, renderer};

/// Input processor for the terminal of a pane.
type PaneProcessor<'a> = input::Processor<EventProxy, ActionContext<'a, Notifier, EventProxy>>;

/// Event context for one individual Alacritty window.
pub struct WindowContext {
    // NOTE: The panes must be the first field, so dropping the window still requests the shutdown
    // of its PTYs before the display is destroyed.
    panes: Panes<Pane>,

    /// Arrangement of the panes, which always contains exactly the panes of the window.
    layout: Layout,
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

        let message_buffer = MessageBuffer::default();

        // Create the terminal of the window's initial pane, which fills the entire window.
        let pane_id = PaneId::next();
        let rect = display.pane_area();
        let size_info = pane_size_info(rect, &display.grid_metrics(), None, false);
        let window_id = display.window.id();
        let pane = Pane::new(pane_id, &config, &pty_config, rect, &size_info, window_id, proxy)?;

        // Create context for the Alacritty window.
        Ok(WindowContext {
            preserve_title,
            panes: Panes::new(pane_id, pane),
            layout: Layout::new(pane_id),
            message_buffer,
            display,
            config,
            prev_bell_cmd: Default::default(),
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
        for (_, pane) in self.panes.iter_mut() {
            pane.view.update_config(&self.config);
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

        // Check the visual bell of every pane, since this also finishes their animations.
        let mut bell_completed = true;
        for (_, pane) in self.panes.iter_mut() {
            bell_completed &= pane.view.visual_bell.completed();
        }

        // Request immediate re-draw if the visual bell animation of any pane is not finished yet.
        if !bell_completed {
            // We can get an OS redraw which bypasses alacritty's frame throttling, thus
            // marking the window as dirty when we don't have frame yet.
            if self.display.window.has_frame {
                self.display.window.request_redraw();
            } else {
                self.dirty = true;
            }
        }

        // Redraw the window.
        let is_split = self.layout.is_split();
        self.display.begin_frame(&self.config, is_split);

        // Draw the panes one after another, so only the terminal of a single pane is locked at
        // any time and none of them while drawing.
        let active_id = self.panes.active_id();
        for (pane_id, tile) in self.layout.tiles(self.display.pane_area()) {
            let pane = match self.panes.get_mut(pane_id) {
                Some(pane) => pane,
                None => continue,
            };
            let Pane { terminal, view, search_state, notifier, .. } = pane;
            let is_active = pane_id == active_id;

            // Skip panes without any pixel of their own, which would be drawn over other panes.
            // They stay damaged, so nothing of this frame is reused once they are drawn.
            if !pane_is_drawn(is_split, tile) {
                view.mark_undrawn();
                continue;
            }

            let frame = {
                let mut terminal = terminal.lock();

                // Ensure the terminal has the size of its pane, which is assumed while drawing.
                view.sync_size(&mut terminal, notifier);

                // Release the terminal as early as possible to free its lock.
                let config = &self.config;
                self.display.collect_pane(&mut terminal, view, search_state, config, is_active)
            };

            let message = pane_message(&self.message_buffer, is_active);
            self.display.draw_pane(frame, view, search_state, message, &self.config, is_active);
        }

        // Show which pane has the focus.
        if is_split {
            self.display.draw_pane_frames(&self.layout, active_id, &self.config);
        }

        let mut views: Vec<_> = self.panes.iter_mut().map(|(_, pane)| &mut pane.view).collect();
        self.display.end_frame(scheduler, &mut views);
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
        let mut handler = self.event_handler(
            #[cfg(target_os = "macos")]
            event_loop,
            event_proxy,
            clipboard,
            scheduler,
        );
        handler.process_events(request_redraw);
    }

    /// Borrow the window with the state required for handling its events.
    fn event_handler<'a>(
        &'a mut self,
        #[cfg(target_os = "macos")] event_loop: &'a ActiveEventLoop,
        event_proxy: &'a EventLoopProxy<Event>,
        clipboard: &'a mut Clipboard,
        scheduler: &'a mut Scheduler,
    ) -> EventHandler<'a> {
        EventHandler {
            old_is_searching: false,
            display_updated: false,
            window: self,
            #[cfg(target_os = "macos")]
            event_loop,
            event_proxy,
            clipboard,
            scheduler,
        }
    }

    /// ID of this terminal context.
    pub fn id(&self) -> WindowId {
        self.display.window.id()
    }

    /// Check if the pane with the supplied ID is displayed by this window.
    pub fn has_pane(&self, pane_id: PaneId) -> bool {
        self.panes.contains(pane_id)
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

        let mut handler = self.event_handler(
            #[cfg(target_os = "macos")]
            event_loop,
            event_proxy,
            clipboard,
            scheduler,
        );
        pane_host::pane_exited(&mut handler, pane_id)
    }

    /// Update the focus of all terminals, ensuring only the active pane can be focused.
    fn sync_focus(&mut self) {
        for (pane_id, pane) in self.panes.iter() {
            let is_focused = pane_is_focused(self.focused, self.panes.is_active(pane_id));
            pane.terminal.lock().is_focused = is_focused;
        }
    }

    /// Move and resize all panes after a change to the window, its layout or its active pane.
    ///
    /// Every pane gets the rectangle the layout assigns to it. This locks the terminals of all
    /// panes one after another, so it must not be called while one of them is locked.
    ///
    /// Returns the panes with a different size.
    fn update_pane_views(&mut self) -> Vec<PaneId> {
        self.update_pane_views_for(self.panes.active_id())
    }

    /// Move and resize all panes, with the supplied pane showing the window's message bar.
    ///
    /// This is the active pane, unless a different pane is about to become the active one.
    ///
    /// Returns the panes with a different size.
    fn update_pane_views_for(&mut self, message_pane: PaneId) -> Vec<PaneId> {
        let metrics = self.display.grid_metrics();

        let mut resized = Vec::new();
        for (pane_id, rect) in self.display.pane_rects(&self.layout) {
            let pane = match self.panes.get_mut(pane_id) {
                Some(pane) => pane,
                None => continue,
            };

            // Redraw panes which have only been moved.
            self.dirty |= pane.view.rect() != rect;

            let message = pane_message(&self.message_buffer, pane_id == message_pane);
            if pane.update_view(rect, &metrics, message) {
                resized.push(pane_id);
            }
        }

        if !resized.is_empty() {
            self.display.queue_renderer_resize();
            self.dirty = true;
        }

        resized
    }

    /// Move and resize all panes after a change to the layout.
    ///
    /// All state referring to the cells of a resized terminal is cleared, since none of them
    /// is at the same position anymore.
    ///
    /// The supplied pane is the one which is active once the change to the layout is complete,
    /// so the message bar is moved to it right away.
    fn update_layout(&mut self, scheduler: &mut Scheduler, message_pane: PaneId) {
        let window_id = self.display.window.id();
        let active_id = self.panes.active_id();

        for pane_id in self.update_pane_views_for(message_pane) {
            if let Some(pane) = self.panes.get_mut(pane_id) {
                pane.view.vi_highlighted_hint = None;
            }

            if pane_id == active_id {
                self.display.clear_hints();
                self.mouse.reset_grid_state();

                let timer_id = TimerId::for_pane(Topic::SelectionScrolling, window_id, pane_id);
                scheduler.unschedule(timer_id);
            }
        }

        // Nothing of the previous frame can be reused once the panes have moved.
        self.display.damage_all_panes();
        self.dirty = true;
    }

    /// Write the ref test results to the disk.
    pub fn write_ref_test_results(&self) {
        // Dump grid state.
        let mut grid = self.panes.active().terminal.lock().grid().clone();
        grid.initialize_all();
        grid.truncate();

        let serialized_grid = json::to_string(&grid).expect("serialize grid");

        let size_info = self.panes.active().view.size_info();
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
            // The pane's rectangle depends on the size of the window, which is updated first.
            let (layout, pane_id) = (ctx.layout, ctx.pane_id);
            let pane_rect = |display: &Display| display.pane_rect(layout, pane_id);

            Self::submit_display_update(
                ctx.terminal,
                ctx.display,
                ctx.view,
                ctx.notifier,
                pane_message(ctx.message_buffer, ctx.is_active_pane),
                ctx.search_state,
                old_is_searching,
                ctx.config,
                pane_rect,
            );
            *ctx.dirty = true;
        }

        if *ctx.dirty || ctx.mouse.hint_highlight_dirty {
            *ctx.dirty |= ctx.display.update_highlighted_hints(
                ctx.view,
                ctx.terminal,
                ctx.config,
                ctx.mouse,
                ctx.modifiers.state(),
            );
            ctx.mouse.hint_highlight_dirty = false;
        }

        display_updated
    }

    /// Submit the pending changes to the `Display` and the active pane.
    ///
    /// The message is the one shown by the pane and `pane_rect` looks up the rectangle the
    /// layout assigns to it. All other panes have to be updated once the terminal of the active
    /// pane is unlocked.
    #[allow(clippy::too_many_arguments)]
    fn submit_display_update(
        terminal: &mut Term<EventProxy>,
        display: &mut Display,
        view: &mut PaneView,
        notifier: &mut Notifier,
        message: Option<&Message>,
        search_state: &mut SearchState,
        old_is_searching: bool,
        config: &UiConfig,
        pane_rect: impl Fn(&Display) -> Option<Rect>,
    ) {
        // Compute cursor positions before resize.
        let num_lines = terminal.screen_lines();
        let cursor_at_bottom = terminal.grid().cursor.point.line + 1 == num_lines;
        let origin_at_bottom = if terminal.mode().contains(TermMode::VI) {
            terminal.vi_mode_cursor.point.line == num_lines - 1
        } else {
            search_state.direction == Direction::Left
        };

        display.handle_update(config);

        let rect = pane_rect(display).unwrap_or_else(|| view.rect());
        let metrics = display.grid_metrics();
        if view.update(terminal, notifier, rect, &metrics, message, search_state) {
            display.queue_renderer_resize();
        }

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
            layout: &window.layout,
            window_focused: &mut window.focused,
            modifiers: &mut window.modifiers,
            pane_ops: &mut window.pane_ops,
            notifier: &mut pane.notifier,
            display: &mut window.display,
            view: &mut pane.view,
            title: &mut pane.title,
            mouse: &mut window.mouse,
            touch: &mut window.touch,
            dirty: &mut window.dirty,
            occluded: &mut window.occluded,
            terminal: &mut terminal,
            #[cfg(not(windows))]
            child: &pane.child,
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

    /// Process all pending events and update the display.
    fn process_events(&mut self, request_redraw: bool) {
        let old_focused = self.window.focused;

        self.old_is_searching = self.window.panes.active().search_state.history_index.is_some();
        self.display_updated = false;

        // Handle the events in the order they were received, batching successive events for the
        // same pane to ensure only the terminal of that one pane is locked at any time.
        //
        // The last batch is always the one of the active pane, even if it is empty, since its
        // terminal has to stay locked for updating the display.
        let events = mem::take(&mut self.window.event_queue);
        batch::handle_batches(self, events);

        let window = &mut *self.window;

        // Apply the changes of the window to all other panes.
        if self.display_updated {
            window.update_pane_views();
        }

        // Ensure a focus change of the window never leaves any other pane focused.
        if window.focused != old_focused {
            window.sync_focus();
        }

        if window.dirty && window.display.window.has_frame && !window.occluded && request_redraw {
            window.display.window.request_redraw();
        }
    }
}

impl PaneHost for EventHandler<'_> {
    type Event = WinitEvent<Event>;

    fn active_pane(&self) -> PaneId {
        self.window.panes.active_id()
    }

    fn has_pane(&self, pane_id: PaneId) -> bool {
        self.window.panes.contains(pane_id)
    }

    fn pane_count(&self) -> usize {
        self.window.panes.len()
    }

    fn layout(&self) -> &Layout {
        &self.window.layout
    }

    fn layout_mut(&mut self) -> &mut Layout {
        &mut self.window.layout
    }

    fn geometry(&self) -> Geometry {
        let display = &self.window.display;
        let metrics = display.grid_metrics();

        Geometry {
            area: display.pane_area(),
            frame: display.pane_frame(),
            min_size: MinSize::new(
                metrics.cell_width,
                metrics.cell_height,
                metrics.padding_x,
                metrics.padding_y,
            ),
        }
    }

    fn hold(&self) -> bool {
        self.window.display.window.hold
    }

    fn ref_test(&self) -> bool {
        self.window.config.debug.ref_test
    }

    fn handle_events(
        &mut self,
        pane_id: PaneId,
        handle: &mut dyn FnMut(&mut HandleEvent<'_, WinitEvent<Event>>) -> bool,
    ) {
        let old_is_searching = self.old_is_searching;

        let display_updated = self.with_pane(pane_id, |processor| {
            let update_display = handle(&mut |event| {
                processor.handle_event(event);
                !processor.ctx.pane_ops.is_empty()
            });

            update_display && WindowContext::update_display(&mut processor.ctx, old_is_searching)
        });

        self.display_updated |= display_updated.unwrap_or(false);
    }

    fn take_pane_ops(&mut self) -> Vec<PaneOp> {
        mem::take(&mut self.window.pane_ops)
    }

    fn flush_events(&mut self) {
        if !self.window.event_queue.is_empty() {
            self.process_events(true);
        }
    }

    fn update_display(&mut self) {
        self.process_events(true);
    }

    /// Create a new pane running the user's shell.
    fn spawn_pane(&mut self, pane_id: PaneId) -> bool {
        let window = &mut *self.window;

        // Always use the configured shell, since the window's command is only meant to run once.
        let mut pty_config = window.config.pty_config();
        pty_config.drain_on_exit = window.display.window.hold;

        // Start the shell in the working directory of the active pane.
        #[cfg(not(windows))]
        if let Some(working_directory) = window.panes.active().child.working_directory() {
            if working_directory.is_dir() {
                pty_config.working_directory = Some(working_directory);
            }
        }

        // Start the shell with the size the layout has assigned to its pane.
        let rect = match window.display.pane_rect(&window.layout, pane_id) {
            Some(rect) => rect,
            None => return false,
        };

        // The pane is the active one once it was created, so it shows the message bar.
        let metrics = window.display.grid_metrics();
        let size_info = new_pane_size_info(rect, &metrics, window.message_buffer.message());

        let pane = Pane::new(
            pane_id,
            &window.config,
            &pty_config,
            rect,
            &size_info,
            window.display.window.id(),
            self.event_proxy.clone(),
        );

        match pane {
            Ok(pane) => {
                window.panes.insert(pane_id, pane);
                true
            },
            Err(err) => {
                error!("Could not create pane: {err:?}");
                false
            },
        }
    }

    fn update_panes(&mut self, next_active: PaneId) {
        self.window.update_layout(self.scheduler, next_active);

        // The pointer is above different cells of the active pane without having moved. This
        // is the only update of the mouse for a pane which fills its window again, since the
        // mouse of a window which isn't split only follows the motion of the pointer.
        let active_id = self.window.panes.active_id();
        self.with_pane(active_id, |processor| processor.sync_pointer());
    }

    fn release_mouse_buttons(&mut self, pane_id: PaneId, copy_selection: bool) {
        // The mouse of the window always belongs to its active pane.
        if !self.window.panes.is_active(pane_id) {
            return;
        }

        self.with_pane(pane_id, |processor| processor.release_mouse_buttons(copy_selection));
    }

    fn press_focused_pane(&mut self, pane_id: PaneId) -> bool {
        // The mouse of the window always belongs to its active pane.
        if !self.window.panes.is_active(pane_id) {
            return false;
        }

        self.with_pane(pane_id, |processor| processor.focus_press()).unwrap_or(false)
    }

    fn ignore_left_release(&mut self) {
        self.window.mouse.ignore_next_release(MouseButton::Left);
    }

    fn block_hint_launcher(&mut self, until_motion: bool) {
        self.window.mouse.hold_back_hint_launcher(until_motion);
    }

    fn abort_search(&mut self, pane_id: PaneId) {
        self.with_pane(pane_id, |processor| {
            if processor.ctx.search_active() {
                processor.ctx.abort_search();
            }
        });
    }

    fn leave_pane(&mut self, pane_id: PaneId) {
        let window_focused = self.window.focused;

        self.with_pane(pane_id, |processor| {
            processor.ctx.inline_search_state.char_pending = false;

            if window_focused {
                processor.on_focus_change(false);
            }
        });

        // Stop cursor blinking, delayed search and selection scrolling of the pane.
        self.scheduler.unschedule_pane(pane_id);

        // Show the cursor of the pane and nothing which requires the focus.
        if let Some(pane) = self.window.panes.get_mut(pane_id) {
            pane.view.reset();
        }
    }

    fn enter_pane(&mut self, pane_id: PaneId) {
        let window = &mut *self.window;
        let window_focused = window.focused;

        if !window.panes.set_active(pane_id) {
            return;
        }
        window.sync_focus();

        // Reset all state which is only valid for the terminal of the old pane.
        window.display.reset_terminal_state();
        window.panes.active_mut().view.reset();
        window.mouse.reset_grid_state();
        window.touch.invalidate(None);

        // Move the message bar to the new pane.
        window.update_pane_views();

        // Show the title of the new pane.
        if !window.preserve_title && window.config.window.dynamic_title {
            let title = match &window.panes.active().title {
                Some(title) => title.clone(),
                None => window.config.window.identity.title.clone(),
            };
            window.display.window.set_title(title);
        }

        self.with_pane(pane_id, |processor| {
            if window_focused {
                processor.on_focus_change(true);
            }

            // We don't want IME in Vi mode.
            let vi_mode = processor.ctx.terminal.mode().contains(TermMode::VI);
            processor.ctx.display.window.set_ime_inhibitor(ImeInhibitor::VI, vi_mode);

            processor.ctx.update_cursor_blinking();

            // The pointer is above a different terminal without having moved.
            processor.sync_pointer();
        });

        // The new pane never has an active search.
        self.old_is_searching = false;

        self.window.dirty = true;
    }

    /// Remove a pane from the window, shutting down its PTY.
    fn remove_pane(&mut self, pane_id: PaneId) {
        if let Some(pane) = self.window.panes.remove(pane_id) {
            // Unschedule pending events of the pane.
            self.scheduler.unschedule_pane(pane_id);

            // Shutdown the PTY of the pane.
            drop(pane);
        }
    }

    fn close_window(&mut self) {
        event::close_window(&mut self.window.display.window, self.event_proxy);
    }
}
