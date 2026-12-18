//! Changes to the panes of a window.
//!
//! The functions of this module decide what happens to the panes of a window and in which order,
//! while the window itself only supplies the individual steps through [`PaneHost`].

use log::info;

use crate::batch::{Batch, BatchHandler, PaneEvent};
use crate::layout::{Geometry, Layout, SplitDirection};
use crate::pane::{PaneId, PaneOp, Removal};

/// Function handling a single event of a pane.
///
/// Returns `true` if pane operations are pending once the event was handled.
pub type HandleEvent<'a, E> = dyn FnMut(E) -> bool + 'a;

/// Window hosting panes.
pub trait PaneHost {
    /// Event handled by the panes of the window.
    type Event;

    /// ID of the active pane.
    fn active_pane(&self) -> PaneId;

    /// Check if a pane with this ID exists.
    fn has_pane(&self, pane_id: PaneId) -> bool;

    /// Number of panes, which always matches the layout.
    fn pane_count(&self) -> usize;

    /// Layout of the window's panes, which is the only authority for their order.
    fn layout(&self) -> &Layout;

    /// Layout of the window's panes.
    ///
    /// Every change to the layout must be followed by [`Self::update_panes`].
    fn layout_mut(&mut self) -> &mut Layout;

    /// Area and sizes the panes are laid out with.
    fn geometry(&self) -> Geometry;

    /// Check if panes are kept once their shell has exited.
    fn hold(&self) -> bool;

    /// Check if the window is recording a ref test, which is limited to a single pane.
    fn ref_test(&self) -> bool;

    /// Handle events with the terminal of a pane locked.
    ///
    /// Unless the pane is missing, `handle` is called once with the function handling the
    /// individual events. If `handle` returns `true`, the display must be updated before the
    /// terminal is unlocked.
    fn handle_events(
        &mut self,
        pane_id: PaneId,
        handle: &mut dyn FnMut(&mut HandleEvent<'_, Self::Event>) -> bool,
    );

    /// Take the pane operations requested while handling events.
    fn take_pane_ops(&mut self) -> Vec<PaneOp>;

    /// Handle all events received by the window so far, if there are any.
    fn flush_events(&mut self);

    /// Update the display, after handling all events received by the window so far.
    fn update_display(&mut self);

    /// Spawn the shell of a new pane without making it the active one.
    ///
    /// The pane must be part of the layout already, so it is created with its final size.
    ///
    /// Returns `false` if the pane could not be created.
    fn spawn_pane(&mut self, pane_id: PaneId) -> bool;

    /// Move and resize all panes after a change to the layout.
    ///
    /// `next_active` is the pane which is active once the change to the panes is complete, so
    /// everything shown by the active pane makes room in the right pane from the start.
    fn update_panes(&mut self, next_active: PaneId);

    /// Release the mouse buttons held above a pane, with `pane_id` being the active pane.
    ///
    /// The terminal of the pane is told about the release, since it never sees the one of the
    /// user once it isn't the active pane anymore or its cells have moved. The selection of a
    /// drag is only copied if `copy_selection` is set.
    fn release_mouse_buttons(&mut self, pane_id: PaneId, copy_selection: bool);

    /// Handle the press of the left mouse button which has made a pane the active one.
    ///
    /// The old pane has never seen the press, so it is the first input of the mouse for the
    /// new one.
    ///
    /// Returns `false` if the press wasn't handled, since the pointer isn't above the pane.
    fn press_focused_pane(&mut self, pane_id: PaneId) -> bool;

    /// Ignore the next release of the left mouse button, since no pane has handled its press.
    fn ignore_left_release(&mut self);

    /// Launch no hint with the mouse for a moment, since the user hasn't aimed at what is
    /// below the pointer now.
    ///
    /// With `until_motion` set, no hint is launched before the pointer has moved either.
    fn block_hint_launcher(&mut self, until_motion: bool);

    /// Stop the search of a pane without the user asking for it.
    ///
    /// Other than cancelling the search, this must neither select the focused match nor write to
    /// the clipboard.
    fn abort_search(&mut self, pane_id: PaneId);

    /// Remove the focus from the active pane and stop its timers.
    fn leave_pane(&mut self, pane_id: PaneId);

    /// Make a pane the active one and give it the focus.
    fn enter_pane(&mut self, pane_id: PaneId);

    /// Drop a pane which is neither the active one nor part of the layout anymore.
    fn remove_pane(&mut self, pane_id: PaneId);

    /// Request closing the window with all of its panes.
    fn close_window(&mut self);
}

impl<H: PaneHost> BatchHandler<H::Event> for H
where
    H::Event: PaneEvent,
{
    fn active_pane(&self) -> PaneId {
        PaneHost::active_pane(self)
    }

    fn has_pane(&self, pane_id: PaneId) -> bool {
        PaneHost::has_pane(self, pane_id)
    }

    fn handle_batch(&mut self, batch: &mut Batch<'_, H::Event>) {
        self.handle_events(batch.pane_id(), &mut |handle_event| {
            while let Some(event) = batch.next_event() {
                // Pane operations must be applied before any other event is handled, which
                // requires unlocking the terminal first.
                if handle_event(event) {
                    batch.interrupt();
                }
            }

            // Keep the terminal of the last batch locked for updating the display.
            batch.is_last()
        });

        apply_pane_ops(self);
    }
}

/// Reason for a change to the panes of a window.
#[derive(Debug, Copy, Clone, PartialEq, Eq)]
pub enum Cause {
    /// Pane operation requested by the user.
    User,

    /// Exit of a pane's terminal.
    Exit,
}

impl Cause {
    /// Check if the selection of a drag which is ended by the change is copied.
    ///
    /// Ending a drag writes to the clipboard like the release of its mouse button, which is
    /// limited to changes requested by the user.
    fn copies_selection(self) -> bool {
        self == Self::User
    }
}

/// Apply the pane operations requested while handling events.
///
/// No terminal may be locked while calling this.
pub fn apply_pane_ops<H: PaneHost>(host: &mut H) {
    // A press which is handled by the pane it has focused requests pane operations like every
    // other input, which must be applied before the next event as well.
    loop {
        let pane_ops = host.take_pane_ops();
        if pane_ops.is_empty() {
            break;
        }

        for pane_op in pane_ops {
            apply_pane_op(host, pane_op);
            assert_panes_match_layout(host);
        }
    }
}

/// Apply a single pane operation.
fn apply_pane_op<H: PaneHost>(host: &mut H, pane_op: PaneOp) {
    match pane_op {
        PaneOp::Create => split_pane(host, None),
        PaneOp::Split(direction) => split_pane(host, Some(direction)),
        PaneOp::FocusNext => {
            if let Some(pane_id) = host.layout().next(host.active_pane()) {
                activate_pane(host, pane_id, Cause::User);
            }
        },
        PaneOp::FocusPrevious => {
            if let Some(pane_id) = host.layout().previous(host.active_pane()) {
                activate_pane(host, pane_id, Cause::User);
            }
        },
        PaneOp::Focus { pane_id, deliver_press } => focus_pane(host, pane_id, deliver_press),
        PaneOp::Close(pane_id) => {
            // Closing the last pane closes its window.
            if close_pane(host, pane_id, Cause::User).closes_window() {
                host.close_window();
            }
        },
    }
}

/// Ensure the layout arranges exactly the panes of the window.
///
/// The panes are drawn in the order of the layout, so a pane without a tile would never be
/// drawn, while a tile without a pane would stay empty.
fn assert_panes_match_layout<H: PaneHost>(host: &H) {
    debug_assert_eq!(
        host.layout().len(),
        host.pane_count(),
        "layout and panes of the window differ"
    );
}

/// Split the active pane, placing a new pane next to it which becomes the active one.
///
/// Without a direction, the pane is split along its longer side. Nothing is changed if the
/// pane is too small for being split or the new pane can't be created.
///
/// No terminal may be locked while calling this.
pub fn split_pane<H: PaneHost>(host: &mut H, direction: Option<SplitDirection>) {
    // Ref tests only record the terminal of a single pane.
    if host.ref_test() {
        return;
    }

    let target = host.active_pane();
    let Geometry { area, frame, min_size } = host.geometry();

    let tile = host.layout().tile(area, target);
    let direction = match direction.or_else(|| tile.map(SplitDirection::for_tile)) {
        Some(direction) => direction,
        None => return,
    };

    // Refuse the split before a shell is spawned for it.
    if !host.layout().can_split(target, direction, area, frame, min_size) {
        info!("Pane is too small for being split");
        return;
    }

    // Add the pane to the layout first, so it is created with its final size.
    let pane_id = PaneId::next();
    let old_layout = host.layout().clone();
    if host.layout_mut().split(target, pane_id, direction).is_err() {
        return;
    }

    if !host.spawn_pane(pane_id) {
        *host.layout_mut() = old_layout;
        return;
    }

    // End the drags of the pane before its cells are moved.
    host.release_mouse_buttons(target, Cause::User.copies_selection());

    // Stop the search of the pane, which it loses with the focus, so it isn't resized twice.
    host.abort_search(target);

    // Make room for the new pane, which is the active one once the split is complete.
    host.update_panes(pane_id);

    activate_pane(host, pane_id, Cause::User);
}

/// Change the active pane.
///
/// This is the only place where the active pane of a window is changed, since the window and its
/// display hold state which is only valid for the terminal of the active pane.
///
/// No terminal may be locked while calling this.
pub fn activate_pane<H: PaneHost>(host: &mut H, pane_id: PaneId, cause: Cause) {
    let old_pane_id = host.active_pane();
    if pane_id == old_pane_id || !host.has_pane(pane_id) {
        return;
    }

    // Release the buttons held above the old pane while it still receives the input of the
    // mouse, since the release of the user is never meant for it afterwards.
    host.release_mouse_buttons(old_pane_id, cause.copies_selection());

    // Only the active pane accepts input for its search, so searches never stay active in
    // background.
    //
    // The pane isn't necessarily left by the user, so the focused match is not selected.
    host.abort_search(old_pane_id);

    host.leave_pane(old_pane_id);
    host.enter_pane(pane_id);
}

/// Make the pane below the pointer the active one for a press of the left mouse button.
///
/// The press is handled by the pane once it is the active one if `deliver_press` is set, while
/// the pane it has taken the focus from never sees it.
///
/// No terminal may be locked while calling this.
pub fn focus_pane<H: PaneHost>(host: &mut H, pane_id: PaneId, deliver_press: bool) {
    let old_pane_id = host.active_pane();
    activate_pane(host, pane_id, Cause::User);

    // The user had no way of telling what is below the pointer in a pane which wasn't the
    // active one, whether the pane handles the press or not. The clicks right after the one
    // which has changed the focus aren't aimed at a hint either.
    if host.active_pane() != old_pane_id {
        host.block_hint_launcher(false);
    }

    // Only the pane below the pointer handles the press, which requires it to be the active
    // one by now.
    let delivered =
        deliver_press && host.active_pane() == pane_id && host.press_focused_pane(pane_id);

    // The release of a press which no pane has handled isn't meant for any pane either.
    if !delivered {
        host.ignore_left_release();
    }
}

/// Close a pane, handing its area to the panes it was sharing it with.
///
/// The last remaining pane is never removed, since the entire window must be closed instead.
/// Panes which have been closed already are ignored, like a pane which is still the active one
/// after asking the window to switch to another pane.
///
/// No terminal may be locked while calling this.
#[must_use]
pub fn close_pane<H: PaneHost>(host: &mut H, pane_id: PaneId, cause: Cause) -> Removal<()> {
    if !host.has_pane(pane_id) || !host.layout().contains(pane_id) {
        return Removal::Missing;
    }

    let successor = match host.layout().successor(pane_id) {
        Some(successor) => successor,
        None => return Removal::LastPane,
    };

    // Switch to the pane taking over before the active pane is gone.
    if host.active_pane() == pane_id {
        activate_pane(host, successor, cause);

        // Never remove a pane which is still the active one, since its window would be left
        // with an active pane the layout doesn't know about.
        if host.active_pane() == pane_id {
            return Removal::Missing;
        }
    }

    let active_pane = host.active_pane();
    let Geometry { area, frame, .. } = host.geometry();
    let old_rect = host.layout().rect(area, frame, active_pane);

    if host.layout_mut().remove(pane_id).is_err() {
        return Removal::Missing;
    }

    // End the drags of the active pane before its cells are moved.
    if host.layout().rect(area, frame, active_pane) != old_rect {
        host.release_mouse_buttons(active_pane, cause.copies_selection());
    }

    host.remove_pane(pane_id);

    // Hand the area of the pane to the remaining ones.
    host.update_panes(active_pane);

    Removal::Removed(())
}

/// Handle the exit of a pane's terminal.
///
/// The pane is closed, unless it is the last one or the user asked to hold the window. Exits of
/// panes which have been closed already are ignored.
///
/// Returns `true` if the last pane has exited and the entire window must be closed instead.
#[must_use]
pub fn pane_exited<H: PaneHost>(host: &mut H, pane_id: PaneId) -> bool {
    // Don't remove the pane when its terminal exits if user asked to hold the window.
    if host.hold() {
        return false;
    }

    // Handle all input received before the exit while the panes are still where the user has
    // seen them, to ensure no pane ever receives input which was aimed at another one. The
    // window of a single pane isn't changed by its exit, so its input is left to it.
    if host.layout().successor(pane_id).is_some() {
        host.flush_events();
    }

    // The input might have closed the pane or any other one, so nothing which was true before
    // it was handled is relied on.
    let removal = close_pane(host, pane_id, Cause::Exit);

    if let Removal::Removed(()) = removal {
        // The pointer is above different cells or even a different pane without the user
        // having moved it there, so a click isn't aimed at the hint which is below it now.
        host.block_hint_launcher(true);

        // Update the display, since a different pane might be active now.
        host.update_display();
    }

    assert_panes_match_layout(host);

    removal.closes_window()
}

#[cfg(test)]
mod tests {
    use super::*;

    use std::collections::{HashMap, HashSet};
    use std::mem;

    use crate::batch::{self, Route};
    use crate::layout::{MinSize, Rect};
    use crate::pane::Panes;

    /// Area covered by the panes of the window.
    const AREA: Rect = Rect { x: 0, y: 0, width: 800, height: 600 };

    /// Thickness of the frame around the panes of the window.
    const FRAME: u32 = 2;

    /// Step performed by the window.
    #[derive(Debug, Copy, Clone, PartialEq, Eq)]
    enum Call {
        /// Event handled by a pane.
        Event(PaneId, &'static str),

        /// Display updated with the terminal of a pane locked.
        LockedDisplayUpdate(PaneId),

        FlushEvents,
        UpdateDisplay,
        SpawnPane(PaneId),
        UpdatePanes,

        /// Buttons held above a pane released, with the selection being copied or not.
        ReleaseButtons(PaneId, bool),

        AbortSearch(PaneId),
        LeavePane(PaneId),
        EnterPane(PaneId),
        RemovePane(PaneId),
        CloseWindow,

        /// Press of the left mouse button handled by the pane it has focused.
        PressPane(PaneId),

        IgnoreLeftRelease,
    }

    /// Pane operation requested by an event.
    #[derive(Debug, Copy, Clone, PartialEq, Eq)]
    enum Request {
        None,
        Op(PaneOp),

        /// Close the pane handling the event.
        ClosePane,

        /// Release the mouse buttons held above the pane handling the event.
        ReleaseButtons,
    }

    #[derive(Debug, Copy, Clone)]
    struct TestEvent {
        name: &'static str,
        route: Route,
        request: Request,
    }

    impl PaneEvent for TestEvent {
        fn route(&self) -> Route {
            self.route
        }
    }

    /// Input of the window, like a pressed key.
    fn key(name: &'static str) -> TestEvent {
        TestEvent { name, route: Route::Active, request: Request::None }
    }

    /// Input of the window triggering a binding for a pane operation.
    fn binding(name: &'static str, request: Request) -> TestEvent {
        TestEvent { name, route: Route::Active, request }
    }

    /// Release of the mouse buttons by the user.
    fn release(name: &'static str) -> TestEvent {
        TestEvent { name, route: Route::Active, request: Request::ReleaseButtons }
    }

    /// Event emitted by the terminal of a pane.
    fn pane_event(pane_id: PaneId, name: &'static str) -> TestEvent {
        TestEvent { name, route: Route::Pane(pane_id), request: Request::None }
    }

    /// Window recording the steps it was asked to perform.
    struct TestWindow {
        panes: Panes<()>,
        layout: Layout,
        geometry: Geometry,
        hold: bool,
        ref_test: bool,
        spawn_fails: bool,
        pane_ops: Vec<PaneOp>,

        /// Whether spawned panes are lost by the window.
        loses_spawned_panes: bool,

        /// Whether the window refuses to change its active pane.
        keeps_active_pane: bool,

        /// Whether panes are kept by the window when it is asked to remove them.
        keeps_removed_panes: bool,

        /// Pane with a mouse button held above it.
        held_buttons: Option<PaneId>,

        /// Whether the pointer isn't above the pane which was focused by a press anymore.
        pointer_left_pane: bool,

        /// Pane operation requested by a pane handling the press which has focused it.
        press_request: Option<PaneOp>,

        /// Requests for launching no hint for a moment, with `true` for the ones which last
        /// until the pointer has moved.
        hint_launcher_blocks: Vec<bool>,

        /// Pane with an active search, which reserves a line of its terminal.
        searching: Option<PaneId>,

        /// Panes which were supplied as the active one for updating the panes.
        updated_for: Vec<PaneId>,

        /// Rectangles the panes were moved to last.
        rects: HashMap<PaneId, Rect>,

        /// Rectangles the panes were spawned with.
        spawn_rects: HashMap<PaneId, Rect>,

        /// Events received by the window which haven't been handled yet.
        queue: Vec<TestEvent>,

        /// Pane with its terminal locked.
        locked: Option<PaneId>,

        calls: Vec<Call>,
    }

    impl TestWindow {
        /// Create a window with the first of its panes being active.
        ///
        /// The panes are placed side by side, so their visual order is the one of their IDs.
        fn new<const N: usize>() -> (Self, [PaneId; N]) {
            let ids = [(); N].map(|_| PaneId::next());

            let mut panes = Panes::new(ids[0], ());
            let mut layout = Layout::new(ids[0]);
            for pair in ids.windows(2) {
                panes.insert(pair[1], ());
                layout.split(pair[0], pair[1], SplitDirection::Right).unwrap();
            }

            let geometry =
                Geometry { area: AREA, frame: FRAME, min_size: MinSize { width: 100, height: 60 } };

            let mut window = Self {
                panes,
                layout,
                geometry,
                hold: false,
                ref_test: false,
                spawn_fails: false,
                pane_ops: Vec::new(),
                loses_spawned_panes: false,
                keeps_active_pane: false,
                keeps_removed_panes: false,
                held_buttons: None,
                pointer_left_pane: false,
                press_request: None,
                hint_launcher_blocks: Vec::new(),
                searching: None,
                updated_for: Vec::new(),
                rects: HashMap::new(),
                spawn_rects: HashMap::new(),
                queue: Vec::new(),
                locked: None,
                calls: Vec::new(),
            };
            window.move_panes();

            (window, ids)
        }

        /// Move all panes to the rectangles assigned by the layout.
        fn move_panes(&mut self) {
            let Geometry { area, frame, .. } = self.geometry;
            let old_rects = mem::take(&mut self.rects);
            self.rects = self.layout.rects(area, frame).into_iter().collect();

            // A button is released at the cell it was pressed at, or dragged to.
            if let Some(pane_id) = self.held_buttons {
                let (old, new) = (old_rects.get(&pane_id), self.rects.get(&pane_id));
                assert!(old.is_none() || old == new, "pane moved with held buttons");
            }

            // The layout always arranges exactly the panes of the window.
            if !self.loses_spawned_panes && !self.keeps_removed_panes {
                let arranged: HashSet<_> = self.rects.keys().copied().collect();
                let existing: HashSet<_> = self.panes.iter().map(|(id, _)| id).collect();
                assert_eq!(arranged, existing);
            }
        }

        /// Handle events like the window does for every wakeup of its event loop.
        fn handle(&mut self, events: Vec<TestEvent>) {
            batch::handle_batches(self, events);

            assert_eq!(self.locked, None);
            assert_eq!(self.pane_ops, []);
        }

        /// Record a change to the panes, which is never allowed while a terminal is locked.
        fn change(&mut self, call: Call) {
            assert_eq!(self.locked, None, "{call:?} with locked terminal");
            self.calls.push(call);
        }

        /// Events with the pane they were handled by.
        fn handled(&self) -> Vec<(PaneId, &'static str)> {
            self.calls
                .iter()
                .filter_map(|call| match call {
                    Call::Event(pane_id, name) => Some((*pane_id, *name)),
                    _ => None,
                })
                .collect()
        }

        /// Position of a step, which must have been performed exactly once.
        fn position(&self, call: Call) -> usize {
            let positions: Vec<_> =
                self.calls.iter().enumerate().filter(|(_, c)| **c == call).collect();
            assert_eq!(positions.len(), 1, "{call:?} in {:?}", self.calls);
            positions[0].0
        }

        /// Panes in visual order.
        fn pane_ids(&self) -> Vec<PaneId> {
            assert_eq!(self.layout.len(), self.panes.len());
            self.layout.panes()
        }

        /// Apply pane operations like the window does after handling the events of a pane.
        fn apply(&mut self, pane_ops: Vec<PaneOp>) {
            self.pane_ops = pane_ops;
            apply_pane_ops(self);
        }
    }

    impl PaneHost for TestWindow {
        type Event = TestEvent;

        fn active_pane(&self) -> PaneId {
            self.panes.active_id()
        }

        fn has_pane(&self, pane_id: PaneId) -> bool {
            self.panes.contains(pane_id)
        }

        fn pane_count(&self) -> usize {
            self.panes.len()
        }

        fn layout(&self) -> &Layout {
            &self.layout
        }

        fn layout_mut(&mut self) -> &mut Layout {
            // The layout decides about the sizes of the terminals.
            assert_eq!(self.locked, None, "layout changed with locked terminal");
            &mut self.layout
        }

        fn geometry(&self) -> Geometry {
            self.geometry
        }

        fn hold(&self) -> bool {
            self.hold
        }

        fn ref_test(&self) -> bool {
            self.ref_test
        }

        fn handle_events(
            &mut self,
            pane_id: PaneId,
            handle: &mut dyn FnMut(&mut HandleEvent<'_, TestEvent>) -> bool,
        ) {
            if !self.panes.contains(pane_id) {
                return;
            }

            // Only the terminal of one pane is locked at any time.
            assert_eq!(self.locked, None);
            self.locked = Some(pane_id);

            let is_active = self.panes.is_active(pane_id);
            let calls = &mut self.calls;
            let pane_ops = &mut self.pane_ops;
            let held_buttons = &mut self.held_buttons;
            let update_display = handle(&mut |event: TestEvent| {
                // Events are only handled by the pane they are addressed to.
                match event.route {
                    Route::Pane(event_pane) => assert_eq!(event_pane, pane_id),
                    Route::Active => assert!(is_active, "{} handled by inactive pane", event.name),
                    Route::Discard => panic!("handled discarded event {}", event.name),
                }

                // No event is handled while pane operations are pending.
                assert_eq!(*pane_ops, [], "{} handled with pending pane operations", event.name);

                calls.push(Call::Event(pane_id, event.name));

                match event.request {
                    Request::None => (),
                    Request::Op(pane_op) => pane_ops.push(pane_op),
                    Request::ClosePane => pane_ops.push(PaneOp::Close(pane_id)),
                    // Buttons are only released for the pane which has seen their press.
                    Request::ReleaseButtons if *held_buttons == Some(pane_id) => {
                        *held_buttons = None;
                    },
                    Request::ReleaseButtons => (),
                }

                !pane_ops.is_empty()
            });

            if update_display {
                self.calls.push(Call::LockedDisplayUpdate(pane_id));
            }

            self.locked = None;
        }

        fn take_pane_ops(&mut self) -> Vec<PaneOp> {
            mem::take(&mut self.pane_ops)
        }

        fn flush_events(&mut self) {
            self.change(Call::FlushEvents);

            let events = mem::take(&mut self.queue);
            if !events.is_empty() {
                self.handle(events);
            }
        }

        fn update_display(&mut self) {
            self.change(Call::UpdateDisplay);
        }

        fn spawn_pane(&mut self, pane_id: PaneId) -> bool {
            assert_eq!(self.locked, None, "pane spawned with locked terminal");

            // The shell is started with the size the layout has assigned to its pane.
            let Geometry { area, frame, .. } = self.geometry;
            let rect = self.layout.rect(area, frame, pane_id).expect("spawned pane has no tile");

            if self.spawn_fails {
                return false;
            }

            if !self.loses_spawned_panes {
                self.panes.insert(pane_id, ());
            }
            self.spawn_rects.insert(pane_id, rect);
            self.change(Call::SpawnPane(pane_id));

            true
        }

        fn update_panes(&mut self, next_active: PaneId) {
            // Only the active pane has a search, so a pane which is about to lose the focus
            // must not be sized with the line of its search.
            let searching = self.searching;
            assert!(searching.is_none_or(|pane_id| pane_id == next_active), "sized with search");

            self.change(Call::UpdatePanes);
            self.updated_for.push(next_active);
            self.move_panes();
        }

        fn release_mouse_buttons(&mut self, pane_id: PaneId, copy_selection: bool) {
            assert_eq!(self.locked, None, "buttons released with locked terminal");

            // The mouse of the window always belongs to its active pane.
            assert!(self.panes.is_active(pane_id), "released buttons of inactive pane");

            if self.held_buttons == Some(pane_id) {
                self.held_buttons = None;
                self.change(Call::ReleaseButtons(pane_id, copy_selection));
            }
        }

        fn press_focused_pane(&mut self, pane_id: PaneId) -> bool {
            assert_eq!(self.locked, None, "pane pressed with locked terminal");

            // Only the active pane receives the input of the mouse.
            assert!(self.panes.is_active(pane_id), "pressed inactive pane");

            // No button is pressed above a pane while another one still holds it.
            assert!(self.held_buttons.is_none_or(|held| held == pane_id), "pressed twice");

            if self.pointer_left_pane {
                return false;
            }

            self.held_buttons = Some(pane_id);
            self.pane_ops.extend(self.press_request.take());
            self.change(Call::PressPane(pane_id));

            true
        }

        fn ignore_left_release(&mut self) {
            self.change(Call::IgnoreLeftRelease);
        }

        fn block_hint_launcher(&mut self, until_motion: bool) {
            assert_eq!(self.locked, None, "hint launcher blocked with locked terminal");
            self.hint_launcher_blocks.push(until_motion);
        }

        fn abort_search(&mut self, pane_id: PaneId) {
            assert!(self.panes.is_active(pane_id));

            if self.searching == Some(pane_id) {
                self.searching = None;
            }
            self.change(Call::AbortSearch(pane_id));
        }

        fn leave_pane(&mut self, pane_id: PaneId) {
            assert!(self.panes.is_active(pane_id));

            // The release of the user is never seen by a pane which isn't active anymore.
            assert_ne!(self.held_buttons, Some(pane_id), "left pane with held buttons");

            self.change(Call::LeavePane(pane_id));
        }

        fn enter_pane(&mut self, pane_id: PaneId) {
            if self.keeps_active_pane {
                return;
            }

            assert!(self.panes.set_active(pane_id));
            self.change(Call::EnterPane(pane_id));
        }

        fn remove_pane(&mut self, pane_id: PaneId) {
            // The window must have switched to another pane before the active one is removed.
            assert!(!self.panes.is_active(pane_id), "removed active pane");
            assert!(!self.layout.contains(pane_id), "removed pane with tile");

            if !self.keeps_removed_panes {
                assert_eq!(self.panes.remove(pane_id), Some(()));
            }
            self.change(Call::RemovePane(pane_id));
        }

        fn close_window(&mut self) {
            self.change(Call::CloseWindow);
        }
    }

    #[test]
    fn activation_leaves_old_pane_before_entering_new_one() {
        let (mut window, [a, b, _]) = TestWindow::new();

        activate_pane(&mut window, b, Cause::User);

        assert_eq!(window.calls, [Call::AbortSearch(a), Call::LeavePane(a), Call::EnterPane(b)]);
        assert_eq!(PaneHost::active_pane(&window), b);
    }

    #[test]
    fn leaving_pane_aborts_its_search() {
        let (mut window, [a, b]) = TestWindow::new();

        activate_pane(&mut window, b, Cause::User);

        // The search is stopped through the path which neither selects nor copies anything, while
        // the old pane is still the active one.
        assert_eq!(window.calls[0], Call::AbortSearch(a));
        assert!(window.position(Call::AbortSearch(a)) < window.position(Call::EnterPane(b)));
        assert!(!window.calls.contains(&Call::AbortSearch(b)));
    }

    #[test]
    fn activating_active_or_missing_pane_changes_nothing() {
        let (mut window, [a, _]) = TestWindow::new();

        activate_pane(&mut window, a, Cause::User);
        activate_pane(&mut window, PaneId::next(), Cause::User);

        assert_eq!(window.calls, []);
        assert_eq!(PaneHost::active_pane(&window), a);
    }

    #[test]
    fn focus_operations_follow_pane_order() {
        let (mut window, [a, b, c]) = TestWindow::new();

        window.pane_ops = vec![PaneOp::FocusNext, PaneOp::FocusNext, PaneOp::FocusNext];
        apply_pane_ops(&mut window);
        assert_eq!(PaneHost::active_pane(&window), a);

        window.pane_ops = vec![PaneOp::FocusPrevious];
        apply_pane_ops(&mut window);
        assert_eq!(PaneHost::active_pane(&window), c);

        let entered: Vec<_> =
            window.calls.iter().filter(|call| matches!(call, Call::EnterPane(_))).collect();
        let expected =
            [&Call::EnterPane(b), &Call::EnterPane(c), &Call::EnterPane(a), &Call::EnterPane(c)];
        assert_eq!(entered, expected);
    }

    #[test]
    fn focus_operations_follow_layout_instead_of_creation_order() {
        let (mut window, [a, b]) = TestWindow::new();

        // The new pane is placed between the existing ones.
        window.apply(vec![PaneOp::Split(SplitDirection::Down)]);
        let c = PaneHost::active_pane(&window);
        assert_eq!(window.pane_ids(), [a, c, b]);

        window.apply(vec![PaneOp::FocusNext]);
        assert_eq!(PaneHost::active_pane(&window), b);

        window.apply(vec![PaneOp::FocusNext]);
        assert_eq!(PaneHost::active_pane(&window), a);

        window.apply(vec![PaneOp::FocusNext]);
        assert_eq!(PaneHost::active_pane(&window), c);

        window.apply(vec![PaneOp::FocusPrevious, PaneOp::FocusPrevious]);
        assert_eq!(PaneHost::active_pane(&window), b);
    }

    #[test]
    fn focus_operations_without_other_pane_change_nothing() {
        let (mut window, [a]) = TestWindow::new();

        window.pane_ops = vec![PaneOp::FocusNext, PaneOp::FocusPrevious];
        apply_pane_ops(&mut window);

        assert_eq!(window.calls, []);
        assert_eq!(PaneHost::active_pane(&window), a);
    }

    #[test]
    fn split_spawns_pane_with_final_size_and_focuses_it() {
        let (mut window, [a]) = TestWindow::new();
        assert_eq!(window.rects[&a], AREA);

        window.apply(vec![PaneOp::Split(SplitDirection::Right)]);

        let created = PaneHost::active_pane(&window);
        assert_ne!(created, a);
        assert_eq!(window.pane_ids(), [a, created]);

        // The old pane is resized before the new one takes over the focus, without the search
        // it is about to lose.
        let expected = [
            Call::SpawnPane(created),
            Call::AbortSearch(a),
            Call::UpdatePanes,
            Call::AbortSearch(a),
            Call::LeavePane(a),
            Call::EnterPane(created),
        ];
        assert_eq!(window.calls, expected);

        // The old pane makes room for the new one, with a frame around both of them.
        assert_eq!(window.rects[&a], Rect::new(2, 2, 396, 596));
        assert_eq!(window.rects[&created], Rect::new(402, 2, 396, 596));

        // The shell never sees a size other than the final one.
        assert_eq!(window.spawn_rects[&created], window.rects[&created]);
    }

    #[test]
    fn split_places_new_pane_in_requested_direction() {
        let (mut window, [a]) = TestWindow::new();
        window.apply(vec![PaneOp::Split(SplitDirection::Down)]);

        let below = PaneHost::active_pane(&window);
        assert_eq!(window.rects[&a], Rect::new(2, 2, 796, 296));
        assert_eq!(window.rects[&below], Rect::new(2, 302, 796, 296));

        // Only the active pane is split.
        window.apply(vec![PaneOp::Split(SplitDirection::Right)]);

        let right = PaneHost::active_pane(&window);
        assert_eq!(window.pane_ids(), [a, below, right]);
        assert_eq!(window.rects[&a], Rect::new(2, 2, 796, 296));
        assert_eq!(window.rects[&below], Rect::new(2, 302, 396, 296));
        assert_eq!(window.rects[&right], Rect::new(402, 302, 396, 296));
        assert_eq!(window.spawn_rects[&right], window.rects[&right]);
    }

    #[test]
    fn split_without_direction_divides_longer_side() {
        let (mut window, [a]) = TestWindow::new();

        // The window is wider than it is high.
        window.apply(vec![PaneOp::Create]);
        let b = PaneHost::active_pane(&window);
        assert_eq!(window.layout.tile(AREA, b), Some(Rect::new(400, 0, 400, 600)));

        // The new pane is higher than it is wide.
        window.apply(vec![PaneOp::Create]);
        let c = PaneHost::active_pane(&window);
        assert_eq!(window.layout.tile(AREA, b), Some(Rect::new(400, 0, 400, 300)));
        assert_eq!(window.layout.tile(AREA, c), Some(Rect::new(400, 300, 400, 300)));

        assert_eq!(window.pane_ids(), [a, b, c]);
    }

    #[test]
    fn split_below_minimum_size_changes_nothing() {
        let (mut window, [a]) = TestWindow::new();

        // Both panes need room for their content and the frame around it.
        let min_width = 2 * (100 + 2 * FRAME);
        let height = 2 * (60 + 2 * FRAME) - 1;
        window.geometry.area = Rect::new(0, 0, min_width - 1, height);
        window.move_panes();
        let layout = window.layout.clone();

        let pane_ops = vec![PaneOp::Split(SplitDirection::Right), PaneOp::Create];
        window.apply(pane_ops.clone());

        // No shell is spawned for a pane which is never shown.
        assert_eq!(window.calls, []);
        assert_eq!(window.layout, layout);
        assert_eq!(window.pane_ids(), [a]);
        assert_eq!(PaneHost::active_pane(&window), a);

        // The same split is possible with a single pixel more.
        window.geometry.area = Rect::new(0, 0, min_width, height);
        window.move_panes();
        window.apply(pane_ops);

        // The new pane is too small for being split again.
        assert_eq!(window.pane_ids().len(), 2);
    }

    #[test]
    fn failed_pane_creation_restores_layout() {
        let (mut window, [a, b]) = TestWindow::new();
        window.spawn_fails = true;
        let layout = window.layout.clone();
        let rects = window.rects.clone();

        window.apply(vec![PaneOp::Create, PaneOp::Split(SplitDirection::Down)]);

        // Neither is a tile left behind for the missing pane, nor any pane resized for it.
        assert_eq!(window.calls, []);
        assert_eq!(window.layout, layout);
        assert_eq!(window.rects, rects);
        assert_eq!(window.pane_ids(), [a, b]);
        assert_eq!(PaneHost::active_pane(&window), a);
    }

    #[test]
    fn ref_test_never_splits() {
        let (mut window, [a]) = TestWindow::new();
        window.ref_test = true;

        window.apply(vec![PaneOp::Create, PaneOp::Split(SplitDirection::Right)]);

        // Ref tests record the terminal of a single pane filling the window.
        assert_eq!(window.calls, []);
        assert_eq!(window.layout, Layout::new(a));
        assert_eq!(window.pane_ids(), [a]);
    }

    #[test]
    fn closing_active_pane_activates_successor_before_removal() {
        let (mut window, [a, b, c]) = TestWindow::new();
        activate_pane(&mut window, b, Cause::User);
        window.calls.clear();

        window.pane_ops = vec![PaneOp::Close(b)];
        apply_pane_ops(&mut window);

        // The successor must be active while the closed pane still exists, since leaving a pane
        // requires its terminal.
        let expected = [
            Call::AbortSearch(b),
            Call::LeavePane(b),
            Call::EnterPane(c),
            Call::RemovePane(b),
            Call::UpdatePanes,
        ];
        assert_eq!(window.calls, expected);
        assert_eq!(PaneHost::active_pane(&window), c);
        assert_eq!(window.pane_ids(), [a, c]);
    }

    #[test]
    fn closing_pane_focuses_pane_taking_over_its_area() {
        let (mut window, [a, b]) = TestWindow::new();
        window.apply(vec![PaneOp::Split(SplitDirection::Down)]);
        let c = PaneHost::active_pane(&window);
        assert_eq!(window.pane_ids(), [a, c, b]);

        // The focus stays where the closed pane was, instead of following any other order.
        window.apply(vec![PaneOp::Close(c)]);
        assert_eq!(PaneHost::active_pane(&window), a);
        assert_eq!(window.rects[&a], Rect::new(2, 2, 396, 596));

        window.apply(vec![PaneOp::FocusNext, PaneOp::Close(b)]);
        assert_eq!(PaneHost::active_pane(&window), a);
    }

    #[test]
    fn closing_pane_hands_its_area_to_remaining_panes() {
        let (mut window, [a, b, c]) = TestWindow::new();
        assert_eq!(window.rects[&b], Rect::new(402, 2, 196, 596));

        window.apply(vec![PaneOp::Close(b)]);

        assert_eq!(window.rects[&a], Rect::new(2, 2, 396, 596));
        assert_eq!(window.rects[&c], Rect::new(402, 2, 396, 596));
        assert!(!window.rects.contains_key(&b));

        // The last pane fills the window again, without a frame.
        window.apply(vec![PaneOp::Close(c)]);

        assert_eq!(window.rects, HashMap::from([(a, AREA)]));
        assert_eq!(window.layout, Layout::new(a));
    }

    #[test]
    fn closing_background_pane_keeps_active_pane() {
        let (mut window, [a, b, c]) = TestWindow::new();

        window.pane_ops = vec![PaneOp::Close(c)];
        apply_pane_ops(&mut window);

        assert_eq!(window.calls, [Call::RemovePane(c), Call::UpdatePanes]);
        assert_eq!(PaneHost::active_pane(&window), a);
        assert_eq!(window.pane_ids(), [a, b]);
    }

    #[test]
    fn closing_last_pane_closes_window() {
        let (mut window, [a]) = TestWindow::new();

        window.pane_ops = vec![PaneOp::Close(a)];
        apply_pane_ops(&mut window);

        // The pane is kept until the window is gone.
        assert_eq!(window.calls, [Call::CloseWindow]);
        assert_eq!(window.pane_ids(), [a]);
    }

    #[test]
    fn closing_missing_pane_is_ignored() {
        let (mut window, [a, b]) = TestWindow::new();
        let closed = PaneId::next();

        window.pane_ops = vec![PaneOp::Close(closed)];
        apply_pane_ops(&mut window);

        assert_eq!(window.calls, []);
        assert_eq!(window.pane_ids(), [a, b]);

        // A stale ID never closes the window, even if only a single pane is left.
        let (mut window, [a]) = TestWindow::new();

        window.pane_ops = vec![PaneOp::Close(closed)];
        apply_pane_ops(&mut window);

        assert_eq!(window.calls, []);
        assert_eq!(window.pane_ids(), [a]);
    }

    #[test]
    fn closing_all_panes_closes_window_once() {
        let (mut window, [a, b]) = TestWindow::new();

        // The second operation is stale once the first one was applied.
        window.pane_ops = vec![PaneOp::Close(a), PaneOp::Close(a), PaneOp::Close(b)];
        apply_pane_ops(&mut window);

        assert_eq!(window.pane_ids(), [b]);
        assert_eq!(window.calls.iter().filter(|call| **call == Call::CloseWindow).count(), 1);
        assert_eq!(window.calls.last(), Some(&Call::CloseWindow));
    }

    #[test]
    fn exit_of_active_pane_activates_successor_before_removal() {
        let (mut window, [a, b, c]) = TestWindow::new();

        assert!(!pane_exited(&mut window, a));

        let expected = [
            Call::FlushEvents,
            Call::AbortSearch(a),
            Call::LeavePane(a),
            Call::EnterPane(b),
            Call::RemovePane(a),
            Call::UpdatePanes,
            Call::UpdateDisplay,
        ];
        assert_eq!(window.calls, expected);
        assert_eq!(PaneHost::active_pane(&window), b);
        assert_eq!(window.pane_ids(), [b, c]);
    }

    #[test]
    fn exit_of_active_pane_handles_its_input_first() {
        let (mut window, [a, b]) = TestWindow::new();
        window.queue = vec![key("k1"), pane_event(b, "b1"), key("k2")];

        assert!(!pane_exited(&mut window, a));

        // Input received before the exit must never end up in the pane taking over.
        assert_eq!(window.handled(), [(a, "k1"), (b, "b1"), (a, "k2")]);
        assert!(window.position(Call::Event(a, "k2")) < window.position(Call::EnterPane(b)));
        assert_eq!(window.pane_ids(), [b]);
    }

    #[test]
    fn exit_of_background_pane_keeps_active_pane() {
        let (mut window, [a, b, c]) = TestWindow::new();
        window.queue = vec![key("k1")];

        assert!(!pane_exited(&mut window, b));

        // The input is handled before the cells of the pane handling it are moved.
        let expected = [
            Call::FlushEvents,
            Call::Event(a, "k1"),
            Call::LockedDisplayUpdate(a),
            Call::RemovePane(b),
            Call::UpdatePanes,
            Call::UpdateDisplay,
        ];
        assert_eq!(window.calls, expected);
        assert_eq!(window.queue.len(), 0);
        assert_eq!(PaneHost::active_pane(&window), a);
        assert_eq!(window.pane_ids(), [a, c]);
    }

    #[test]
    fn exit_of_background_pane_handles_queued_input_first() {
        let (mut window, [a, b, c]) = TestWindow::new();
        window.queue = vec![press("press", c), pane_event(b, "b1"), key("k1")];

        assert!(!pane_exited(&mut window, b));

        // The press was aimed at a pane of the layout the user has seen, so it is handled
        // before the panes are moved.
        assert_eq!(window.handled(), [(a, "press"), (b, "b1"), (c, "k1")]);
        let order = [
            Call::FlushEvents,
            Call::Event(a, "press"),
            Call::EnterPane(c),
            Call::PressPane(c),
            Call::Event(c, "k1"),
            Call::RemovePane(b),
            Call::UpdatePanes,
            Call::UpdateDisplay,
        ];
        let positions: Vec<_> = order.into_iter().map(|call| window.position(call)).collect();
        assert!(positions.is_sorted(), "{:?}", window.calls);

        assert_eq!(window.queue.len(), 0);
        assert_eq!(PaneHost::active_pane(&window), c);
        assert_eq!(window.pane_ids(), [a, c]);

        // Hints are held back by the click changing the focus and by the exit.
        assert_eq!(window.hint_launcher_blocks, [false, true]);
    }

    #[test]
    fn exit_of_pane_focused_by_queued_press_releases_its_buttons() {
        let (mut window, [a, b, c]) = TestWindow::new();
        window.queue = vec![press("press", b)];

        assert!(!pane_exited(&mut window, b));

        // The pane has handled the press before its exit is, with the button still being held
        // once it is replaced by the pane taking over. Nothing is copied by a release the
        // user didn't make.
        let order = [
            Call::Event(a, "press"),
            Call::EnterPane(b),
            Call::PressPane(b),
            Call::ReleaseButtons(b, false),
            Call::LeavePane(b),
            Call::EnterPane(c),
            Call::RemovePane(b),
        ];
        let positions: Vec<_> = order.into_iter().map(|call| window.position(call)).collect();
        assert!(positions.is_sorted(), "{:?}", window.calls);
        assert!(!window.calls.contains(&Call::ReleaseButtons(b, true)));

        assert_eq!(window.held_buttons, None);
        assert_eq!(PaneHost::active_pane(&window), c);
        assert_eq!(window.pane_ids(), [a, c]);
    }

    #[test]
    fn release_queued_before_exit_is_the_release_of_the_user() {
        // The cells of the active pane are moved by the exit of the other one.
        let (mut window, [a, b]) = TestWindow::new();
        window.held_buttons = Some(a);
        window.queue = vec![release("release")];

        assert!(!pane_exited(&mut window, b));

        // The user has released the buttons before the exit, so there is nothing left which
        // would have to be released without the user asking for it.
        assert_eq!(window.handled(), [(a, "release")]);
        assert!(window.position(Call::Event(a, "release")) < window.position(Call::RemovePane(b)));
        assert!(!window.calls.iter().any(|call| matches!(call, Call::ReleaseButtons(..))));
        assert_eq!(window.held_buttons, None);
        assert_eq!(window.rects[&a], AREA);
    }

    #[test]
    fn exit_handles_pane_closed_by_queued_input() {
        // The pane which has exited is closed by input which was queued before its exit.
        let (mut window, [a, b, c]) = TestWindow::new();
        window.queue = vec![binding("focus next", Request::Op(PaneOp::FocusNext))];
        window.queue.push(binding("close", Request::ClosePane));
        window.queue.push(key("k1"));

        assert!(!pane_exited(&mut window, b));

        assert_eq!(window.handled(), [(a, "focus next"), (b, "close"), (c, "k1")]);
        assert_eq!(window.pane_ids(), [a, c]);

        // Nothing is left to do for the exit itself, with the pane being removed only once.
        assert!(window.position(Call::RemovePane(b)) < window.position(Call::Event(c, "k1")));
        assert!(!window.calls.contains(&Call::UpdateDisplay));
        assert!(window.hint_launcher_blocks.is_empty());

        // All other panes are closed by the queued input, so the pane which has exited is
        // the last one by the time its exit is handled.
        let (mut window, [a, b]) = TestWindow::new();
        window.queue = vec![binding("close", Request::ClosePane)];

        assert!(pane_exited(&mut window, b));

        assert_eq!(window.handled(), [(a, "close")]);
        assert_eq!(window.pane_ids(), [b]);
        assert!(!window.calls.contains(&Call::RemovePane(b)));
    }

    #[test]
    fn exit_of_last_pane_closes_window() {
        let (mut window, [a]) = TestWindow::new();
        window.queue = vec![key("k1")];

        assert!(pane_exited(&mut window, a));

        // Closing the window is up to the caller, which owns it. The input of a window which
        // isn't split is left to it as well.
        assert_eq!(window.calls, []);
        assert_eq!(window.queue.len(), 1);
        assert_eq!(window.pane_ids(), [a]);
    }

    #[test]
    fn exit_of_missing_pane_is_ignored() {
        let closed = PaneId::next();

        let (mut window, [a, b]) = TestWindow::new();
        assert!(!pane_exited(&mut window, closed));
        assert_eq!(window.calls, []);
        assert_eq!(window.pane_ids(), [a, b]);

        // A stale ID never closes the window, even if only a single pane is left.
        let (mut window, [a]) = TestWindow::new();
        assert!(!pane_exited(&mut window, closed));
        assert_eq!(window.calls, []);
        assert_eq!(window.pane_ids(), [a]);
    }

    #[test]
    fn hold_keeps_exited_pane() {
        // Neither background panes, nor the active or the last pane are removed.
        for exited in 0..2 {
            let (mut window, ids) = TestWindow::new::<2>();
            window.hold = true;
            window.queue = vec![key("k1")];

            assert!(!pane_exited(&mut window, ids[exited]));

            assert_eq!(window.calls, []);
            assert_eq!(window.pane_ids(), ids);
            assert_eq!(PaneHost::active_pane(&window), ids[0]);
        }

        let (mut window, [a]) = TestWindow::new();
        window.hold = true;

        assert!(!pane_exited(&mut window, a));
        assert_eq!(window.calls, []);
    }

    #[test]
    fn hold_does_not_keep_closed_pane() {
        let (mut window, [a, b]) = TestWindow::new();
        window.hold = true;

        // The user asking to close a pane overrules holding it.
        window.pane_ops = vec![PaneOp::Close(a)];
        apply_pane_ops(&mut window);

        assert_eq!(window.pane_ids(), [b]);
        assert!(window.calls.contains(&Call::RemovePane(a)));

        window.calls.clear();
        window.pane_ops = vec![PaneOp::Close(b)];
        apply_pane_ops(&mut window);

        assert_eq!(window.calls, [Call::CloseWindow]);
    }

    #[test]
    fn activation_releases_held_buttons_of_old_pane_first() {
        let (mut window, [a, b, _]) = TestWindow::new();
        window.held_buttons = Some(a);

        activate_pane(&mut window, b, Cause::User);

        // The terminal of the old pane sees the release while it still receives the input of
        // the mouse, since the release of the user is never meant for it afterwards.
        let expected = [
            Call::ReleaseButtons(a, true),
            Call::AbortSearch(a),
            Call::LeavePane(a),
            Call::EnterPane(b),
        ];
        assert_eq!(window.calls, expected);
        assert_eq!(window.held_buttons, None);
    }

    #[test]
    fn focus_operations_release_held_buttons() {
        for pane_op in [PaneOp::FocusNext, PaneOp::FocusPrevious] {
            let (mut window, [a, ..]) = TestWindow::new::<3>();
            window.held_buttons = Some(a);

            window.apply(vec![pane_op]);

            // Changing the focus is a request of the user, like releasing the button is.
            assert_eq!(window.calls[0], Call::ReleaseButtons(a, true));
            assert_eq!(window.held_buttons, None);
        }
    }

    #[test]
    fn split_releases_held_buttons_before_moving_panes() {
        let (mut window, [a]) = TestWindow::new();
        window.held_buttons = Some(a);

        window.apply(vec![PaneOp::Split(SplitDirection::Right)]);
        let created = PaneHost::active_pane(&window);

        // The button is released at the cell it is held above, which moves with the split.
        let expected = [
            Call::SpawnPane(created),
            Call::ReleaseButtons(a, true),
            Call::AbortSearch(a),
            Call::UpdatePanes,
            Call::AbortSearch(a),
            Call::LeavePane(a),
            Call::EnterPane(created),
        ];
        assert_eq!(window.calls, expected);
        assert_eq!(window.held_buttons, None);
    }

    #[test]
    fn split_which_changes_nothing_keeps_held_buttons_and_search() {
        // The shell of the new pane can't be spawned.
        let (mut window, [a]) = TestWindow::new();
        window.held_buttons = Some(a);
        window.searching = Some(a);
        window.spawn_fails = true;

        window.apply(vec![PaneOp::Split(SplitDirection::Right)]);

        assert_eq!(window.calls, []);
        assert_eq!(window.held_buttons, Some(a));
        assert_eq!(window.searching, Some(a));

        // The pane is too small for being split.
        let (mut window, [a]) = TestWindow::new();
        window.geometry.area = Rect::new(0, 0, 150, 150);
        window.move_panes();
        window.held_buttons = Some(a);
        window.searching = Some(a);

        window.apply(vec![PaneOp::Split(SplitDirection::Right)]);

        assert_eq!(window.calls, []);
        assert_eq!(window.held_buttons, Some(a));
        assert_eq!(window.searching, Some(a));
    }

    #[test]
    fn split_stops_search_before_moving_panes() {
        let (mut window, [a]) = TestWindow::new();
        window.searching = Some(a);

        window.apply(vec![PaneOp::Split(SplitDirection::Right)]);
        let created = PaneHost::active_pane(&window);

        // The old pane loses its search with the focus, so it is sized without the line of the
        // search right away instead of being resized a second time.
        let aborted = window.calls.iter().position(|call| *call == Call::AbortSearch(a));
        let updated = window.position(Call::UpdatePanes);
        assert!(aborted.is_some_and(|aborted| aborted < updated), "{:?}", window.calls);
        assert!(updated < window.position(Call::EnterPane(created)));
        assert_eq!(window.searching, None);
    }

    #[test]
    fn search_of_pane_which_stays_active_survives_closed_pane() {
        let (mut window, [a, b]) = TestWindow::new();
        window.searching = Some(a);

        assert!(!pane_exited(&mut window, b));

        let expected =
            [Call::FlushEvents, Call::RemovePane(b), Call::UpdatePanes, Call::UpdateDisplay];
        assert_eq!(window.calls, expected);
        assert_eq!(window.searching, Some(a));
    }

    #[test]
    fn closing_active_pane_releases_held_buttons() {
        let (mut window, [a, b]) = TestWindow::new();
        window.held_buttons = Some(a);

        window.apply(vec![PaneOp::Close(a)]);

        assert_eq!(window.calls[0], Call::ReleaseButtons(a, true));
        assert!(
            window.position(Call::ReleaseButtons(a, true)) < window.position(Call::LeavePane(a))
        );
        assert_eq!(window.pane_ids(), [b]);
    }

    #[test]
    fn exit_of_pane_releases_held_buttons_without_copying() {
        // Leaving a pane without the user asking for it must never write to the clipboard.
        let (mut window, [a, b]) = TestWindow::new();
        window.held_buttons = Some(a);

        assert!(!pane_exited(&mut window, a));

        let released = Call::ReleaseButtons(a, false);
        assert!(window.position(released) < window.position(Call::LeavePane(a)));
        assert!(!window.calls.contains(&Call::ReleaseButtons(a, true)));
        assert_eq!(window.pane_ids(), [b]);

        // The exit of another pane moves the cells of the active one.
        let (mut window, [a, b]) = TestWindow::new();
        window.held_buttons = Some(a);

        assert!(!pane_exited(&mut window, b));

        let expected = [
            Call::FlushEvents,
            Call::ReleaseButtons(a, false),
            Call::RemovePane(b),
            Call::UpdatePanes,
            Call::UpdateDisplay,
        ];
        assert_eq!(window.calls, expected);
        assert_eq!(window.held_buttons, None);
        assert_eq!(window.rects[&a], AREA);
    }

    #[test]
    fn closing_pane_keeps_held_buttons_of_pane_which_is_not_moved() {
        let (mut window, [a, b, c]) = TestWindow::new();
        window.held_buttons = Some(a);
        let rect = window.rects[&a];

        // Only the other pane on the right takes over the area of the closed one.
        assert!(!pane_exited(&mut window, c));

        let expected =
            [Call::FlushEvents, Call::RemovePane(c), Call::UpdatePanes, Call::UpdateDisplay];
        assert_eq!(window.calls, expected);
        assert_eq!(window.held_buttons, Some(a));
        assert_eq!(window.rects[&a], rect);
        assert_eq!(window.pane_ids(), [a, b]);
    }

    #[test]
    fn panes_are_updated_for_pane_which_is_active_afterwards() {
        let (mut window, [a]) = TestWindow::new();

        // The new pane is created with room for everything shown by the active pane, so the
        // old one has to make that room available instead of the new one giving it up.
        window.apply(vec![PaneOp::Split(SplitDirection::Right)]);
        let b = PaneHost::active_pane(&window);
        assert_eq!(window.updated_for, [b]);

        // The pane taking over is active before the closed one is removed.
        window.apply(vec![PaneOp::Close(b)]);
        assert_eq!(window.updated_for, [b, a]);

        window.apply(vec![PaneOp::Split(SplitDirection::Down)]);
        let c = PaneHost::active_pane(&window);
        window.apply(vec![PaneOp::FocusNext]);
        assert_eq!(PaneHost::active_pane(&window), a);

        // The active pane doesn't change with the exit of another one.
        assert!(!pane_exited(&mut window, c));
        assert_eq!(window.updated_for, [b, a, c, a]);
    }

    #[test]
    fn pane_which_is_still_active_is_never_removed() {
        let (mut window, [a, b]) = TestWindow::new();
        window.keeps_active_pane = true;
        let layout = window.layout.clone();

        // Neither is the pane dropped while it is active, nor its tile without the pane.
        assert_eq!(close_pane(&mut window, a, Cause::User), Removal::Missing);

        assert_eq!(window.calls, [Call::AbortSearch(a), Call::LeavePane(a)]);
        assert_eq!(window.layout, layout);
        assert_eq!(window.pane_ids(), [a, b]);
        assert_eq!(PaneHost::active_pane(&window), a);

        // The window stays open, even if the shell of the pane has exited.
        assert!(!pane_exited(&mut window, a));
        assert_eq!(window.pane_ids(), [a, b]);
    }

    #[test]
    #[cfg(debug_assertions)]
    #[should_panic(expected = "layout and panes of the window differ")]
    fn pane_missing_in_window_is_noticed() {
        let (mut window, [_]) = TestWindow::new();
        window.loses_spawned_panes = true;

        // The layout has a tile for a pane which doesn't exist.
        window.apply(vec![PaneOp::Split(SplitDirection::Right)]);
    }

    #[test]
    #[cfg(debug_assertions)]
    #[should_panic(expected = "layout and panes of the window differ")]
    fn pane_without_tile_is_noticed_after_exit() {
        let (mut window, [_, b]) = TestWindow::new();
        window.keeps_removed_panes = true;

        // The window still has the pane, which the layout doesn't know about anymore.
        let _ = pane_exited(&mut window, b);
    }

    #[test]
    fn pane_operations_are_applied_before_next_event() {
        let (mut window, [a, b, _]) = TestWindow::new();

        window.handle(vec![
            key("k1"),
            binding("focus next", Request::Op(PaneOp::FocusNext)),
            key("k2"),
            key("k3"),
        ]);

        // Keys pressed after the binding are meant for the pane it has focused.
        assert_eq!(window.handled(), [(a, "k1"), (a, "focus next"), (b, "k2"), (b, "k3")]);
        assert!(window.position(Call::EnterPane(b)) < window.position(Call::Event(b, "k2")));
    }

    #[test]
    fn input_after_close_binding_reaches_successor() {
        let (mut window, [a, b]) = TestWindow::new();

        window.handle(vec![binding("close", Request::ClosePane), key("k1"), pane_event(a, "a1")]);

        assert_eq!(window.handled(), [(a, "close"), (b, "k1")]);
        assert_eq!(window.pane_ids(), [b]);
    }

    #[test]
    fn input_after_create_binding_reaches_new_pane() {
        let (mut window, [a]) = TestWindow::new();

        window.handle(vec![binding("create", Request::Op(PaneOp::Create)), key("k1")]);

        let created = PaneHost::active_pane(&window);
        assert_ne!(created, a);
        assert_eq!(window.handled(), [(a, "create"), (created, "k1")]);
    }

    /// Press of the left mouse button above the content of another pane.
    fn press(name: &'static str, pane_id: PaneId) -> TestEvent {
        binding(name, Request::Op(PaneOp::Focus { pane_id, deliver_press: true }))
    }

    #[test]
    fn click_focuses_pane_before_it_handles_the_press() {
        let (mut window, [a, b, c]) = TestWindow::new();
        window.held_buttons = Some(a);
        window.searching = Some(a);

        window.apply(vec![PaneOp::Focus { pane_id: c, deliver_press: true }]);

        // The old pane is left like for every other change of the focus, before the new pane
        // receives the press as its first input.
        let expected = [
            Call::ReleaseButtons(a, true),
            Call::AbortSearch(a),
            Call::LeavePane(a),
            Call::EnterPane(c),
            Call::PressPane(c),
        ];
        assert_eq!(window.calls, expected);
        assert_eq!(PaneHost::active_pane(&window), c);
        assert_eq!(window.held_buttons, Some(c));
        assert_eq!(window.searching, None);
        assert_eq!(window.pane_ids(), [a, b, c]);
    }

    #[test]
    fn click_on_frame_focuses_pane_without_press() {
        let (mut window, [a, b]) = TestWindow::new();

        window.apply(vec![PaneOp::Focus { pane_id: b, deliver_press: false }]);

        // The release of the user isn't meant for the pane either.
        let expected =
            [Call::AbortSearch(a), Call::LeavePane(a), Call::EnterPane(b), Call::IgnoreLeftRelease];
        assert_eq!(window.calls, expected);
        assert_eq!(PaneHost::active_pane(&window), b);
        assert_eq!(window.held_buttons, None);
    }

    #[test]
    fn click_on_missing_pane_is_ignored() {
        let (mut window, [a, b, c]) = TestWindow::new();
        window.apply(vec![PaneOp::Close(b)]);
        window.calls.clear();

        // Neither a pane which was closed nor one which has never existed handles the press.
        for pane_id in [b, PaneId::next()] {
            for deliver_press in [true, false] {
                window.apply(vec![PaneOp::Focus { pane_id, deliver_press }]);
            }
        }

        assert_eq!(window.calls, [Call::IgnoreLeftRelease; 4]);
        assert_eq!(PaneHost::active_pane(&window), a);
        assert_eq!(window.pane_ids(), [a, c]);
    }

    #[test]
    fn click_without_focus_change_is_ignored() {
        let (mut window, [a, b]) = TestWindow::new();
        window.keeps_active_pane = true;

        window.apply(vec![PaneOp::Focus { pane_id: b, deliver_press: true }]);

        // A pane which isn't the active one never receives input of the mouse.
        assert_eq!(PaneHost::active_pane(&window), a);
        assert!(!window.calls.contains(&Call::PressPane(a)));
        assert!(!window.calls.contains(&Call::PressPane(b)));
        assert_eq!(window.calls.last(), Some(&Call::IgnoreLeftRelease));
        assert_eq!(window.position(Call::IgnoreLeftRelease), window.calls.len() - 1);
    }

    #[test]
    fn click_is_ignored_once_pointer_has_left_pane() {
        let (mut window, [a, b]) = TestWindow::new();
        window.pointer_left_pane = true;

        window.apply(vec![PaneOp::Focus { pane_id: b, deliver_press: true }]);

        // The pane keeps the focus, but its terminal sees neither the press nor its release.
        let expected =
            [Call::AbortSearch(a), Call::LeavePane(a), Call::EnterPane(b), Call::IgnoreLeftRelease];
        assert_eq!(window.calls, expected);
        assert_eq!(window.held_buttons, None);
    }

    #[test]
    fn click_on_active_pane_is_handled_by_it() {
        let (mut window, [a, _]) = TestWindow::new();

        window.apply(vec![PaneOp::Focus { pane_id: a, deliver_press: true }]);
        assert_eq!(window.calls, [Call::PressPane(a)]);

        window.calls.clear();
        window.apply(vec![PaneOp::Focus { pane_id: a, deliver_press: false }]);
        assert_eq!(window.calls, [Call::IgnoreLeftRelease]);
    }

    #[test]
    fn click_focuses_held_pane_of_exited_shell() {
        let (mut window, [a, b]) = TestWindow::new();
        window.hold = true;
        assert!(!pane_exited(&mut window, b));

        window.apply(vec![PaneOp::Focus { pane_id: b, deliver_press: true }]);

        // The pane is still part of the window, so it is focused like every other pane.
        let expected =
            [Call::AbortSearch(a), Call::LeavePane(a), Call::EnterPane(b), Call::PressPane(b)];
        assert_eq!(window.calls, expected);
        assert_eq!(PaneHost::active_pane(&window), b);
        assert_eq!(window.pane_ids(), [a, b]);

        // Nothing has moved for the exit of a pane which is held.
        assert_eq!(window.hint_launcher_blocks, [false]);
    }

    #[test]
    fn input_after_click_reaches_focused_pane() {
        let (mut window, [a, b, _]) = TestWindow::new();

        window.handle(vec![key("k1"), press("press", b), key("release"), key("k2")]);

        // The old pane only decides that the press isn't meant for it, while the release and
        // everything else which was received after the press is handled by the new pane.
        let handled = [(a, "k1"), (a, "press"), (b, "release"), (b, "k2")];
        assert_eq!(window.handled(), handled);

        let pressed = window.position(Call::PressPane(b));
        assert!(window.position(Call::EnterPane(b)) < pressed);
        assert!(pressed < window.position(Call::Event(b, "release")));
        assert!(!window.calls.contains(&Call::IgnoreLeftRelease));
    }

    #[test]
    fn successive_clicks_focus_one_pane_after_another() {
        let (mut window, [a, b, c]) = TestWindow::new();

        window.handle(vec![press("press b", b), press("press c", c), key("k1")]);

        // The second press is only handled once the first one was, so it takes the focus from
        // the pane which was focused by the first press.
        assert_eq!(window.handled(), [(a, "press b"), (b, "press c"), (c, "k1")]);

        let order = [
            Call::EnterPane(b),
            Call::PressPane(b),
            Call::Event(b, "press c"),
            Call::ReleaseButtons(b, true),
            Call::LeavePane(b),
            Call::EnterPane(c),
            Call::PressPane(c),
            Call::Event(c, "k1"),
        ];
        let positions: Vec<_> = order.into_iter().map(|call| window.position(call)).collect();
        assert!(positions.is_sorted(), "{:?}", window.calls);
        assert_eq!(window.held_buttons, Some(c));
    }

    #[test]
    fn pane_operations_of_handled_press_are_applied_before_next_event() {
        let (mut window, [a, b, c]) = TestWindow::new();
        window.press_request = Some(PaneOp::FocusNext);

        window.handle(vec![press("press", b), key("k1")]);

        // The press triggers the bindings of the mouse like every other press.
        assert_eq!(window.handled(), [(a, "press"), (c, "k1")]);
        assert!(window.position(Call::PressPane(b)) < window.position(Call::EnterPane(c)));
    }

    #[test]
    fn exit_blocks_hint_launcher_until_pointer_moves() {
        // The pointer is above a different pane or different cells without having moved.
        for exited in 0..2 {
            let (mut window, ids) = TestWindow::new::<2>();
            assert!(!pane_exited(&mut window, ids[exited]));
            assert_eq!(window.hint_launcher_blocks, [true]);
        }

        // Nothing has changed for the exit of a pane which is gone already.
        let (mut window, [_, b]) = TestWindow::new();
        window.apply(vec![PaneOp::Close(b)]);
        assert!(!pane_exited(&mut window, b));
        assert!(window.hint_launcher_blocks.is_empty());

        // A click of the user never requires the pointer to move.
        let (mut window, [_, _, c]) = TestWindow::new();
        window.apply(vec![PaneOp::Focus { pane_id: c, deliver_press: true }]);
        assert!(!window.hint_launcher_blocks.contains(&true));

        // The last pane takes its window with it.
        let (mut window, [a]) = TestWindow::new();
        assert!(pane_exited(&mut window, a));
        assert!(window.hint_launcher_blocks.is_empty());
    }

    #[test]
    fn click_changing_focus_holds_back_hint_launcher() {
        // The pane handles the press which has focused it.
        let (mut window, [_, b]) = TestWindow::new();
        window.apply(vec![PaneOp::Focus { pane_id: b, deliver_press: true }]);
        assert_eq!(window.hint_launcher_blocks, [false]);

        // The press was above the frame of the pane.
        let (mut window, [_, b]) = TestWindow::new();
        window.apply(vec![PaneOp::Focus { pane_id: b, deliver_press: false }]);
        assert_eq!(window.hint_launcher_blocks, [false]);

        // The pointer has left the pane before it could handle the press.
        let (mut window, [_, b]) = TestWindow::new();
        window.pointer_left_pane = true;
        window.apply(vec![PaneOp::Focus { pane_id: b, deliver_press: true }]);
        assert_eq!(window.hint_launcher_blocks, [false]);

        // Every click which changes the focus starts over.
        let (mut window, [a, b]) = TestWindow::new();
        window.handle(vec![press("press b", b), release("release"), press("press a", a)]);
        assert_eq!(window.hint_launcher_blocks, [false, false]);
    }

    #[test]
    fn click_without_focus_change_never_holds_back_hint_launcher() {
        // The pane is the active one already.
        let (mut window, [a, _]) = TestWindow::new();
        for deliver_press in [true, false] {
            window.apply(vec![PaneOp::Focus { pane_id: a, deliver_press }]);
        }
        assert!(window.hint_launcher_blocks.is_empty());

        // The pane is gone or has never existed.
        let (mut window, [_, b, _]) = TestWindow::new();
        window.apply(vec![PaneOp::Close(b)]);
        for pane_id in [b, PaneId::next()] {
            for deliver_press in [true, false] {
                window.apply(vec![PaneOp::Focus { pane_id, deliver_press }]);
            }
        }
        assert!(window.hint_launcher_blocks.is_empty());

        // The window has refused to change its active pane.
        let (mut window, [_, b]) = TestWindow::new();
        window.keeps_active_pane = true;
        window.apply(vec![PaneOp::Focus { pane_id: b, deliver_press: true }]);
        assert!(window.hint_launcher_blocks.is_empty());

        // There is no other pane in a window which isn't split.
        let (mut window, [a]) = TestWindow::new();
        for pane_id in [a, PaneId::next()] {
            for deliver_press in [true, false] {
                window.apply(vec![PaneOp::Focus { pane_id, deliver_press }]);
            }
        }
        assert!(window.hint_launcher_blocks.is_empty());
    }

    #[test]
    fn pane_operations_of_keyboard_never_hold_back_hint_launcher() {
        // The user knows where the focus is moved to by a key binding, which the pointer isn't
        // involved in.
        let (mut window, [a, b, _]) = TestWindow::new();
        window.apply(vec![PaneOp::FocusNext, PaneOp::FocusPrevious, PaneOp::FocusPrevious]);
        window.apply(vec![PaneOp::Create, PaneOp::Split(SplitDirection::Down)]);
        window.apply(vec![PaneOp::Close(a), PaneOp::Close(b)]);
        window.apply(vec![PaneOp::Close(PaneHost::active_pane(&window))]);

        assert_eq!(window.pane_ids().len(), 2);
        assert!(window.calls.iter().any(|call| matches!(call, Call::EnterPane(_))));
        assert!(window.hint_launcher_blocks.is_empty());
    }

    #[test]
    fn pane_operations_of_background_pane_events_are_applied() {
        let (mut window, [a, b]) = TestWindow::new();

        // Bindings are only triggered by input, but nothing may rely on that.
        let mut close = pane_event(b, "close");
        close.request = Request::ClosePane;
        window.handle(vec![close, key("k1")]);

        assert_eq!(window.handled(), [(b, "close"), (a, "k1")]);
        assert_eq!(window.pane_ids(), [a]);
    }

    #[test]
    fn display_is_only_updated_by_last_batch() {
        let (mut window, [a, b, _]) = TestWindow::new();

        window.handle(vec![
            pane_event(b, "b1"),
            binding("focus next", Request::Op(PaneOp::FocusNext)),
            pane_event(a, "a1"),
        ]);

        // The display belongs to the active pane, with its terminal locked.
        let updates: Vec<_> = window
            .calls
            .iter()
            .filter(|call| matches!(call, Call::LockedDisplayUpdate(_)))
            .collect();
        assert_eq!(updates, [&Call::LockedDisplayUpdate(b)]);
        assert_eq!(window.calls.last(), Some(&Call::LockedDisplayUpdate(b)));
    }
}
