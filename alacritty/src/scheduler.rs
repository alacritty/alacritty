//! Scheduler for emitting events at a specific time in the future.

use std::collections::VecDeque;
use std::time::{Duration, Instant};

use winit::event_loop::EventLoopProxy;
use winit::window::WindowId;

use crate::event::Event;
use crate::pane::PaneId;

/// ID uniquely identifying a timer.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub struct TimerId {
    topic: Topic,
    window_id: WindowId,
    pane_id: Option<PaneId>,
}

impl TimerId {
    /// Create the ID for a timer which is shared by all panes of a window.
    pub fn new(topic: Topic, window_id: WindowId) -> Self {
        Self { topic, window_id, pane_id: None }
    }

    /// Create the ID for a timer which belongs to a single pane of a window.
    pub fn for_pane(topic: Topic, window_id: WindowId, pane_id: PaneId) -> Self {
        Self { topic, window_id, pane_id: Some(pane_id) }
    }
}

/// Available timer topics.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub enum Topic {
    SelectionScrolling,
    DelayedSearch,
    BlinkCursor,
    BlinkTimeout,
    Frame,
}

/// Event scheduled to be emitted at a specific time.
pub struct Timer {
    pub deadline: Instant,
    pub event: Event,
    pub id: TimerId,

    interval: Option<Duration>,
}

/// Scheduler tracking all pending timers.
pub struct Scheduler {
    timers: TimerQueue,
    event_proxy: EventLoopProxy<Event>,
}

impl Scheduler {
    pub fn new(event_proxy: EventLoopProxy<Event>) -> Self {
        Self { timers: TimerQueue::default(), event_proxy }
    }

    /// Process all pending timers.
    ///
    /// If there are still timers pending after all ready events have been processed, the closest
    /// pending deadline will be returned.
    pub fn update(&mut self) -> Option<Instant> {
        let now = Instant::now();

        while !self.timers.0.is_empty() && self.timers.0[0].deadline <= now {
            if let Some(timer) = self.timers.0.pop_front() {
                // Automatically repeat the event.
                if let Some(interval) = timer.interval {
                    self.schedule(timer.event.clone(), interval, true, timer.id);
                }

                let _ = self.event_proxy.send_event(timer.event);
            }
        }

        self.timers.0.front().map(|timer| timer.deadline)
    }

    /// Schedule a new event.
    pub fn schedule(&mut self, event: Event, interval: Duration, repeat: bool, timer_id: TimerId) {
        self.timers.schedule(event, interval, repeat, timer_id);
    }

    /// Cancel a scheduled event.
    pub fn unschedule(&mut self, id: TimerId) -> Option<Timer> {
        self.timers.unschedule(id)
    }

    /// Check if a timer is already scheduled.
    pub fn scheduled(&mut self, id: TimerId) -> bool {
        self.timers.scheduled(id)
    }

    /// Remove all timers scheduled for a window.
    ///
    /// This must be called when a window is removed to ensure that timers on intervals do not
    /// stick around forever and cause a memory leak.
    pub fn unschedule_window(&mut self, window_id: WindowId) {
        self.timers.unschedule_window(window_id);
    }

    /// Remove all timers scheduled for a pane.
    ///
    /// This must be called when a pane is removed from a window which stays open, for the same
    /// reason as [`Self::unschedule_window`].
    pub fn unschedule_pane(&mut self, pane_id: PaneId) {
        self.timers.unschedule_pane(pane_id);
    }
}

/// Pending timers, sorted by their deadline.
#[derive(Default)]
struct TimerQueue(VecDeque<Timer>);

impl TimerQueue {
    fn schedule(&mut self, event: Event, interval: Duration, repeat: bool, timer_id: TimerId) {
        let deadline = Instant::now() + interval;

        // Get insert position in the schedule.
        let index =
            self.0.iter().position(|timer| timer.deadline > deadline).unwrap_or(self.0.len());

        // Set the automatic event repeat rate.
        let interval = if repeat { Some(interval) } else { None };

        self.0.insert(index, Timer { interval, deadline, event, id: timer_id });
    }

    fn unschedule(&mut self, id: TimerId) -> Option<Timer> {
        let index = self.0.iter().position(|timer| timer.id == id)?;
        self.0.remove(index)
    }

    fn scheduled(&self, id: TimerId) -> bool {
        self.0.iter().any(|timer| timer.id == id)
    }

    fn unschedule_window(&mut self, window_id: WindowId) {
        self.0.retain(|timer| timer.id.window_id != window_id);
    }

    fn unschedule_pane(&mut self, pane_id: PaneId) {
        self.0.retain(|timer| timer.id.pane_id != Some(pane_id));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    use crate::event::EventType;

    const INTERVAL: Duration = Duration::from_secs(60);

    fn schedule(timers: &mut TimerQueue, id: TimerId) {
        timers.schedule(Event::new(EventType::Frame, id.window_id), INTERVAL, true, id);
    }

    #[test]
    fn pane_timers_do_not_collide() {
        let window_id = WindowId::from(1);
        let (first_pane, second_pane) = (PaneId::next(), PaneId::next());
        let first_id = TimerId::for_pane(Topic::BlinkCursor, window_id, first_pane);
        let second_id = TimerId::for_pane(Topic::BlinkCursor, window_id, second_pane);

        let mut timers = TimerQueue::default();
        schedule(&mut timers, first_id);

        // Timer of another pane with the same topic is neither found nor cancelled.
        assert!(timers.scheduled(first_id));
        assert!(!timers.scheduled(second_id));
        assert!(timers.unschedule(second_id).is_none());
        assert!(timers.scheduled(first_id));

        // Both panes can have the same timer running, which is cancelled independently.
        schedule(&mut timers, second_id);
        assert_eq!(timers.unschedule(first_id).map(|timer| timer.id), Some(first_id));
        assert!(!timers.scheduled(first_id));
        assert!(timers.scheduled(second_id));
    }

    #[test]
    fn pane_timer_does_not_collide_with_window_timer() {
        let window_id = WindowId::from(1);
        let window_timer = TimerId::new(Topic::Frame, window_id);
        let pane_timer = TimerId::for_pane(Topic::Frame, window_id, PaneId::next());

        let mut timers = TimerQueue::default();
        schedule(&mut timers, window_timer);

        assert!(!timers.scheduled(pane_timer));
        assert!(timers.unschedule(pane_timer).is_none());
        assert!(timers.scheduled(window_timer));
    }

    #[test]
    fn unschedule_pane_keeps_other_timers() {
        let window_id = WindowId::from(1);
        let (closed_pane, other_pane) = (PaneId::next(), PaneId::next());
        let closed_blink = TimerId::for_pane(Topic::BlinkCursor, window_id, closed_pane);
        let closed_search = TimerId::for_pane(Topic::DelayedSearch, window_id, closed_pane);
        let other_blink = TimerId::for_pane(Topic::BlinkCursor, window_id, other_pane);
        let frame = TimerId::new(Topic::Frame, window_id);

        let mut timers = TimerQueue::default();
        for id in [closed_blink, other_blink, frame, closed_search] {
            schedule(&mut timers, id);
        }

        timers.unschedule_pane(closed_pane);

        assert!(!timers.scheduled(closed_blink));
        assert!(!timers.scheduled(closed_search));
        assert!(timers.scheduled(other_blink));
        assert!(timers.scheduled(frame));
    }

    #[test]
    fn unschedule_window_removes_pane_timers() {
        let (closed_window, other_window) = (WindowId::from(1), WindowId::from(2));
        let closed_blink = TimerId::for_pane(Topic::BlinkCursor, closed_window, PaneId::next());
        let closed_frame = TimerId::new(Topic::Frame, closed_window);
        let other_blink = TimerId::for_pane(Topic::BlinkCursor, other_window, PaneId::next());
        let other_frame = TimerId::new(Topic::Frame, other_window);

        let mut timers = TimerQueue::default();
        for id in [closed_blink, other_blink, closed_frame, other_frame] {
            schedule(&mut timers, id);
        }

        timers.unschedule_window(closed_window);

        assert!(!timers.scheduled(closed_blink));
        assert!(!timers.scheduled(closed_frame));
        assert!(timers.scheduled(other_blink));
        assert!(timers.scheduled(other_frame));
    }
}
