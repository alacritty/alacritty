//! Batching of window events by the pane handling them.

use std::iter::Peekable;
use std::vec::IntoIter;

use log::debug;

use crate::pane::PaneId;

/// Destination of an event inside of its window.
#[derive(Debug, Copy, Clone, PartialEq, Eq)]
pub enum Route {
    /// The event is limited to a specific pane.
    Pane(PaneId),

    /// The event isn't limited to a pane, so it is handled by the active one.
    Active,

    /// The event must not be handled by any pane.
    Discard,
}

/// Event which is handled by a pane of its window.
pub trait PaneEvent {
    /// Destination of the event.
    fn route(&self) -> Route;
}

/// Handler for the event batches of a window.
pub trait BatchHandler<E> {
    /// Pane handling the events which aren't limited to a specific pane.
    fn active_pane(&self) -> PaneId;

    /// Check if a pane with the supplied ID exists.
    fn has_pane(&self, pane_id: PaneId) -> bool;

    /// Handle the events of a batch.
    ///
    /// All events returned by [`Batch::next_event`] have to be handled. Changes to the panes, like
    /// a different pane becoming active, are only allowed once this is done.
    fn handle_batch(&mut self, batch: &mut Batch<'_, E>);
}

/// Successive events which are handled by the same pane.
pub struct Batch<'a, E> {
    events: &'a mut Peekable<IntoIter<E>>,
    pane_id: PaneId,
    active_pane: PaneId,
    interrupted: bool,
    handled: usize,
}

impl<E: PaneEvent> Batch<'_, E> {
    /// Pane handling the events of this batch.
    pub fn pane_id(&self) -> PaneId {
        self.pane_id
    }

    /// Next event of the batch.
    pub fn next_event(&mut self) -> Option<E> {
        if self.interrupted {
            return None;
        }

        let (pane_id, active_pane) = (self.pane_id, self.active_pane);
        let event = self.events.next_if(|event| match event.route() {
            Route::Pane(event_pane) => event_pane == pane_id,
            Route::Active => active_pane == pane_id,
            Route::Discard => false,
        })?;
        self.handled += 1;

        Some(event)
    }

    /// Stop the batch after an event which requires changes to the panes.
    ///
    /// The remaining events are handled by a new batch once the handler is done with this one,
    /// which allows changing the active pane in between.
    pub fn interrupt(&mut self) {
        // Ignore interruptions without progress, to guarantee all events get handled eventually.
        self.interrupted = self.handled != 0;
    }

    /// Check if this is the last batch.
    ///
    /// The last batch is always the active pane's, even if there are no events for it.
    pub fn is_last(&mut self) -> bool {
        !self.interrupted && self.pane_id == self.active_pane && self.events.peek().is_none()
    }
}

/// Handle events in the order they were received.
///
/// Successive events for the same pane are batched, so only the terminal of one pane needs to be
/// locked at any time. Events which aren't limited to a pane are handled by the pane which is
/// active at the time their batch is started.
pub fn handle_batches<E, H>(handler: &mut H, events: Vec<E>)
where
    E: PaneEvent,
    H: BatchHandler<E>,
{
    let mut events = events.into_iter().peekable();

    loop {
        let active_pane = handler.active_pane();

        // Find the pane of the next event, dropping all events which can't be handled.
        let pane_id = loop {
            match events.peek().map(PaneEvent::route) {
                Some(Route::Pane(pane_id)) if handler.has_pane(pane_id) => break pane_id,
                Some(Route::Active) | None => break active_pane,
                // Drop events for panes which have been closed already.
                Some(Route::Pane(_)) => (),
                Some(Route::Discard) => debug!("Ignoring event without destination"),
            }
            events.next();
        };

        let mut batch =
            Batch { events: &mut events, pane_id, active_pane, interrupted: false, handled: 0 };
        handler.handle_batch(&mut batch);

        if batch.is_last() {
            break;
        }

        // Drop the batch's event if it was ignored, to guarantee all events get handled eventually.
        if batch.handled == 0 {
            events.next();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Change to the panes caused by handling an event.
    #[derive(Debug, Copy, Clone, PartialEq, Eq)]
    enum Effect {
        None,
        Activate(PaneId),
        Remove(PaneId),
    }

    #[derive(Debug, Copy, Clone)]
    struct TestEvent {
        name: &'static str,
        route: Route,
        effect: Effect,
    }

    impl PaneEvent for TestEvent {
        fn route(&self) -> Route {
            self.route
        }
    }

    /// Event limited to a pane.
    fn pane_event(pane_id: PaneId, name: &'static str) -> TestEvent {
        TestEvent { name, route: Route::Pane(pane_id), effect: Effect::None }
    }

    /// Event of the window, like keyboard input.
    fn window_event(name: &'static str) -> TestEvent {
        TestEvent { name, route: Route::Active, effect: Effect::None }
    }

    /// Event of the window changing its panes, like a key binding.
    fn window_event_with(name: &'static str, effect: Effect) -> TestEvent {
        TestEvent { name, route: Route::Active, effect }
    }

    /// Event which must never be handled.
    fn discarded_event(name: &'static str) -> TestEvent {
        TestEvent { name, route: Route::Discard, effect: Effect::None }
    }

    /// Window recording how its events were handled.
    struct TestWindow {
        panes: Vec<PaneId>,
        active: PaneId,

        /// Pane with its terminal locked.
        locked: Option<PaneId>,

        /// Handled events with the pane they were handled by.
        handled: Vec<(PaneId, &'static str)>,

        /// Pane of every batch with the number of events it has handled.
        batches: Vec<(PaneId, usize)>,

        /// Panes of the batches which were reported as last batch.
        last_batches: Vec<PaneId>,
    }

    impl TestWindow {
        /// Create a window with three panes, the first one being active.
        fn new() -> (Self, [PaneId; 3]) {
            let ids = [PaneId::next(), PaneId::next(), PaneId::next()];
            let window = Self {
                panes: ids.to_vec(),
                active: ids[0],
                locked: None,
                handled: Vec::new(),
                batches: Vec::new(),
                last_batches: Vec::new(),
            };
            (window, ids)
        }

        fn apply(&mut self, effect: Effect) {
            match effect {
                Effect::None => (),
                Effect::Activate(pane_id) => self.active = pane_id,
                Effect::Remove(pane_id) => {
                    self.panes.retain(|id| *id != pane_id);
                    if self.active == pane_id {
                        self.active = self.panes[0];
                    }
                },
            }
        }

        /// Handle events, ensuring the invariants which must hold for every sequence of events.
        fn handle(&mut self, events: Vec<TestEvent>) {
            handle_batches(self, events);

            // No terminal stays locked.
            assert_eq!(self.locked, None);

            // There is exactly one last batch, which is the final one and of the active pane.
            assert_eq!(self.last_batches, [self.active]);
            assert_eq!(self.batches.last().map(|(pane_id, _)| *pane_id), Some(self.active));
        }
    }

    impl BatchHandler<TestEvent> for TestWindow {
        fn active_pane(&self) -> PaneId {
            self.active
        }

        fn has_pane(&self, pane_id: PaneId) -> bool {
            self.panes.contains(&pane_id)
        }

        fn handle_batch(&mut self, batch: &mut Batch<'_, TestEvent>) {
            // Only one existing pane is locked at any time.
            assert_eq!(self.locked, None);
            assert!(self.has_pane(batch.pane_id()));
            assert!(self.last_batches.is_empty());
            self.locked = Some(batch.pane_id());

            let mut effect = Effect::None;
            let mut count = 0;
            while let Some(event) = batch.next_event() {
                // Events are only handled by the pane they are addressed to.
                match event.route {
                    Route::Pane(pane_id) => assert_eq!(pane_id, batch.pane_id()),
                    Route::Active => assert_eq!(self.active, batch.pane_id()),
                    Route::Discard => panic!("handled discarded event {}", event.name),
                }

                self.handled.push((batch.pane_id(), event.name));
                count += 1;

                if event.effect != Effect::None {
                    effect = event.effect;
                    batch.interrupt();
                }
            }
            self.batches.push((batch.pane_id(), count));

            if batch.is_last() {
                self.last_batches.push(batch.pane_id());
            }

            // Changes to the panes are applied without any terminal being locked.
            self.locked = None;
            self.apply(effect);
        }
    }

    #[test]
    fn no_events_are_a_single_batch_of_active_pane() {
        let (mut window, [a, ..]) = TestWindow::new();

        window.handle(Vec::new());

        assert_eq!(window.handled, []);
        assert_eq!(window.batches, [(a, 0)]);
    }

    #[test]
    fn events_are_handled_in_arrival_order() {
        let (mut window, [a, b, c]) = TestWindow::new();

        window.handle(vec![
            pane_event(b, "b1"),
            window_event("w1"),
            pane_event(c, "c1"),
            pane_event(b, "b2"),
            pane_event(a, "a1"),
            window_event("w2"),
            pane_event(c, "c2"),
        ]);

        let handled = [(b, "b1"), (a, "w1"), (c, "c1"), (b, "b2"), (a, "a1"), (a, "w2"), (c, "c2")];
        assert_eq!(window.handled, handled);
    }

    #[test]
    fn successive_events_of_a_pane_share_a_batch() {
        let (mut window, [a, b, _]) = TestWindow::new();

        window.handle(vec![
            pane_event(b, "b1"),
            pane_event(b, "b2"),
            window_event("w1"),
            pane_event(a, "a1"),
            window_event("w2"),
            pane_event(b, "b3"),
            window_event("w3"),
        ]);

        assert_eq!(window.batches, [(b, 2), (a, 3), (b, 1), (a, 1)]);
        let handled = [(b, "b1"), (b, "b2"), (a, "w1"), (a, "a1"), (a, "w2"), (b, "b3"), (a, "w3")];
        assert_eq!(window.handled, handled);
    }

    #[test]
    fn last_batch_is_empty_batch_of_active_pane() {
        let (mut window, [a, b, c]) = TestWindow::new();

        window.handle(vec![pane_event(b, "b1"), pane_event(c, "c1")]);

        assert_eq!(window.batches, [(b, 1), (c, 1), (a, 0)]);
    }

    #[test]
    fn events_of_missing_panes_are_dropped() {
        let (mut window, [a, b, _]) = TestWindow::new();
        let closed = PaneId::next();

        window.handle(vec![
            pane_event(closed, "closed1"),
            pane_event(b, "b1"),
            pane_event(closed, "closed2"),
            pane_event(b, "b2"),
            window_event("w1"),
            pane_event(closed, "closed3"),
        ]);

        assert_eq!(window.handled, [(b, "b1"), (b, "b2"), (a, "w1")]);
    }

    #[test]
    fn only_events_of_missing_panes_are_a_single_batch() {
        let (mut window, [a, ..]) = TestWindow::new();
        let closed = PaneId::next();

        window.handle(vec![pane_event(closed, "closed1"), pane_event(closed, "closed2")]);

        assert_eq!(window.handled, []);
        assert_eq!(window.batches, [(a, 0)]);
    }

    #[test]
    fn events_without_destination_are_never_handled_by_active_pane() {
        let (mut window, [a, b, _]) = TestWindow::new();

        window.handle(vec![
            discarded_event("d1"),
            window_event("w1"),
            discarded_event("d2"),
            pane_event(b, "b1"),
            discarded_event("d3"),
        ]);

        assert_eq!(window.handled, [(a, "w1"), (b, "b1")]);
    }

    #[test]
    fn window_events_follow_active_pane_change() {
        let (mut window, [a, b, c]) = TestWindow::new();

        window.handle(vec![
            window_event("w1"),
            window_event_with("focus b", Effect::Activate(b)),
            window_event("w2"),
            pane_event(a, "a1"),
            window_event_with("focus c", Effect::Activate(c)),
            window_event("w3"),
        ]);

        let handled = [(a, "w1"), (a, "focus b"), (b, "w2"), (a, "a1"), (b, "focus c"), (c, "w3")];
        assert_eq!(window.handled, handled);
        assert_eq!(window.active, c);
    }

    #[test]
    fn active_pane_change_by_final_event_adds_batch_of_new_active_pane() {
        let (mut window, [a, b, _]) = TestWindow::new();

        window.handle(vec![window_event_with("focus b", Effect::Activate(b))]);

        assert_eq!(window.batches, [(a, 1), (b, 0)]);
    }

    #[test]
    fn interrupted_batch_without_change_continues_with_same_pane() {
        let (mut window, [a, ..]) = TestWindow::new();

        // Like trying to focus the next pane of a window with a single pane.
        window.handle(vec![window_event_with("focus a", Effect::Activate(a)), window_event("w1")]);

        assert_eq!(window.handled, [(a, "focus a"), (a, "w1")]);
        assert_eq!(window.batches, [(a, 1), (a, 1)]);
    }

    #[test]
    fn interrupted_final_batch_is_not_last() {
        let (mut window, [a, ..]) = TestWindow::new();

        window.handle(vec![window_event_with("focus a", Effect::Activate(a))]);

        // The batch after the interruption is the one updating the display.
        assert_eq!(window.batches, [(a, 1), (a, 0)]);
    }

    #[test]
    fn events_of_pane_removed_while_handling_are_dropped() {
        let (mut window, [a, b, c]) = TestWindow::new();

        window.handle(vec![
            pane_event(b, "b1"),
            window_event_with("close b", Effect::Remove(b)),
            pane_event(b, "b2"),
            window_event("w1"),
            pane_event(c, "c1"),
            pane_event(b, "b3"),
        ]);

        assert_eq!(window.handled, [(b, "b1"), (a, "close b"), (a, "w1"), (c, "c1")]);
    }

    #[test]
    fn window_events_move_on_when_active_pane_is_removed() {
        let (mut window, [a, b, _]) = TestWindow::new();

        window.handle(vec![
            window_event_with("close a", Effect::Remove(a)),
            pane_event(a, "a1"),
            window_event("w1"),
        ]);

        assert_eq!(window.handled, [(a, "close a"), (b, "w1")]);
        assert_eq!(window.batches, [(a, 1), (b, 1)]);
    }

    /// Handler breaking the contract by never taking any events.
    struct IdleHandler {
        pane_id: PaneId,
        batches: usize,
        interrupt: bool,
    }

    impl BatchHandler<TestEvent> for IdleHandler {
        fn active_pane(&self) -> PaneId {
            self.pane_id
        }

        fn has_pane(&self, _pane_id: PaneId) -> bool {
            true
        }

        fn handle_batch(&mut self, batch: &mut Batch<'_, TestEvent>) {
            self.batches += 1;
            assert!(self.batches < 100, "event handling doesn't terminate");

            if self.interrupt {
                batch.interrupt();
            }
        }
    }

    #[test]
    fn terminates_when_handler_takes_no_events() {
        let other = PaneId::next();
        let mut handler = IdleHandler { pane_id: PaneId::next(), batches: 0, interrupt: false };

        handle_batches(&mut handler, vec![
            window_event("w1"),
            pane_event(other, "o1"),
            window_event("w2"),
        ]);

        // One batch for every dropped event, followed by the last batch.
        assert_eq!(handler.batches, 4);
    }

    #[test]
    fn terminates_when_handler_interrupts_without_taking_events() {
        let mut handler = IdleHandler { pane_id: PaneId::next(), batches: 0, interrupt: true };

        handle_batches(&mut handler, vec![window_event("w1"), window_event("w2")]);

        assert_eq!(handler.batches, 3);
    }

    #[test]
    fn interrupt_stops_batch() {
        let (mut window, [a, ..]) = TestWindow::new();

        window.handle(vec![
            window_event_with("focus a", Effect::Activate(a)),
            window_event_with("focus a again", Effect::Activate(a)),
            window_event("w1"),
            window_event("w2"),
        ]);

        // No event is handled between an interruption and the changes it was requested for.
        assert_eq!(window.batches, [(a, 1), (a, 1), (a, 2)]);
    }
}
