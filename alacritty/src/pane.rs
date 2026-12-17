//! Terminal panes of a window.

use std::error::Error;
#[cfg(not(windows))]
use std::os::unix::io::{AsRawFd, RawFd};
#[cfg(not(windows))]
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use log::info;
use winit::event_loop::EventLoopProxy;
use winit::window::WindowId;

use alacritty_terminal::event::{Event as TerminalEvent, OnResize};
use alacritty_terminal::event_loop::{EventLoop as PtyEventLoop, Msg, Notifier};
use alacritty_terminal::grid::Dimensions;
use alacritty_terminal::sync::FairMutex;
use alacritty_terminal::term::Term;
#[cfg(not(windows))]
use alacritty_terminal::tty::foreground_process_path;
use alacritty_terminal::tty::{self, Options as PtyOptions};

use crate::config::UiConfig;
use crate::display::SizeInfo;
use crate::event::{Event, EventProxy, InlineSearchState, SearchState};

/// ID uniquely identifying a pane across all windows of the process.
#[derive(Debug, Copy, Clone, PartialEq, Eq, Hash)]
pub struct PaneId(usize);

impl PaneId {
    /// Allocate a new unique pane ID.
    pub fn next() -> Self {
        static NEXT_ID: AtomicUsize = AtomicUsize::new(0);

        Self(NEXT_ID.fetch_add(1, Ordering::Relaxed))
    }
}

/// Operation on the panes of a window requested by the user.
///
/// Operations are queued while the events of a pane are handled and applied as soon as its
/// terminal is unlocked.
#[derive(Debug, Copy, Clone, PartialEq, Eq)]
pub enum PaneOp {
    /// Create a new pane and make it the active one.
    Create,

    /// Make the pane after the active one the active pane.
    FocusNext,

    /// Make the pane before the active one the active pane.
    FocusPrevious,

    /// Close a pane, or its entire window if it is the last pane.
    Close(PaneId),
}

/// Check if the terminal of a pane has the keyboard focus.
pub fn pane_is_focused(window_focused: bool, is_active_pane: bool) -> bool {
    window_focused && is_active_pane
}

/// Check if the terminal of a pane may access the clipboard through escape sequences.
///
/// The focus tracked by the terminal itself is not sufficient on its own, to ensure only the pane
/// the user is interacting with ever gets access.
pub fn clipboard_access_allowed(
    terminal_focused: bool,
    window_focused: bool,
    is_active_pane: bool,
) -> bool {
    terminal_focused && pane_is_focused(window_focused, is_active_pane)
}

/// Check if a terminal must be resized to match the size of the display.
fn needs_resize<D: Dimensions>(terminal: &D, size_info: &SizeInfo) -> bool {
    terminal.screen_lines() != size_info.screen_lines() || terminal.columns() != size_info.columns()
}

/// Terminal with its PTY, which is displayed inside of a window.
pub struct Pane {
    /// ID stamped on all events emitted by the terminal.
    id: PaneId,

    pub terminal: Arc<FairMutex<Term<EventProxy>>>,

    /// Last title set by the terminal, or `None` while the default title is used.
    pub title: Option<String>,

    /// Whether the process running inside the PTY has exited.
    #[cfg(not(windows))]
    pub child_exited: bool,

    pub cursor_blink_timed_out: bool,
    pub inline_search_state: InlineSearchState,
    pub search_state: SearchState,
    pub notifier: Notifier,
    #[cfg(not(windows))]
    pub master_fd: RawFd,
    #[cfg(not(windows))]
    pub shell_pid: u32,
}

impl Pane {
    /// Create a new terminal and spawn the shell running inside of it.
    ///
    /// All events emitted by the terminal are addressed to the ID allocated for the new pane.
    pub fn new(
        config: &UiConfig,
        pty_config: &PtyOptions,
        size_info: &SizeInfo,
        window_id: WindowId,
        proxy: EventLoopProxy<Event>,
    ) -> Result<Self, Box<dyn Error>> {
        info!("PTY dimensions: {:?} x {:?}", size_info.screen_lines(), size_info.columns());

        let id = PaneId::next();
        let event_proxy = EventProxy::new(proxy, window_id, id);

        // Create the terminal.
        //
        // This object contains all of the state about what's being displayed. It's
        // wrapped in a clonable mutex since both the I/O loop and display need to
        // access it.
        let terminal = Term::new(config.term_options(), size_info, event_proxy.clone());
        let terminal = Arc::new(FairMutex::new(terminal));

        // Create the PTY.
        //
        // The PTY forks a process to run the shell on the slave side of the
        // pseudoterminal. A file descriptor for the master side is retained for
        // reading/writing to the shell.
        let pty = tty::new(pty_config, (*size_info).into(), window_id.into())?;

        #[cfg(not(windows))]
        let master_fd = pty.file().as_raw_fd();
        #[cfg(not(windows))]
        let shell_pid = pty.child().id();

        // Create the pseudoterminal I/O loop.
        //
        // PTY I/O is ran on another thread as to not occupy cycles used by the
        // renderer and input processing. Note that access to the terminal state is
        // synchronized since the I/O loop updates the state, and the display
        // consumes it periodically.
        let event_loop = PtyEventLoop::new(
            Arc::clone(&terminal),
            event_proxy.clone(),
            pty,
            pty_config.drain_on_exit,
            config.debug.ref_test,
        )?;

        // The event loop channel allows write requests from the event processor
        // to be sent to the pty loop and ultimately written to the pty.
        let loop_tx = event_loop.channel();

        // Kick off the I/O thread.
        let _io_thread = event_loop.spawn();

        // Start cursor blinking, in case `Focused` isn't sent on startup.
        if config.cursor.style().blinking {
            event_proxy.send_event(TerminalEvent::CursorBlinkingChange.into());
        }

        Ok(Self {
            id,
            terminal,
            #[cfg(not(windows))]
            master_fd,
            #[cfg(not(windows))]
            shell_pid,
            notifier: Notifier(loop_tx),
            cursor_blink_timed_out: Default::default(),
            inline_search_state: Default::default(),
            search_state: Default::default(),
            #[cfg(not(windows))]
            child_exited: Default::default(),
            title: Default::default(),
        })
    }

    /// ID of this pane.
    pub fn id(&self) -> PaneId {
        self.id
    }

    /// Remember that the process running inside the PTY has exited.
    pub fn mark_exited(&mut self) {
        #[cfg(not(windows))]
        {
            self.child_exited = true;
        }
    }

    /// Resize the terminal and its PTY, if their dimensions don't match already.
    pub fn resize(&mut self, size_info: &SizeInfo) {
        let mut terminal = self.terminal.lock();
        if !needs_resize(&*terminal, size_info) {
            return;
        }

        self.notifier.on_resize((*size_info).into());
        terminal.resize(*size_info);
    }

    /// Working directory of the foreground process running inside the PTY.
    #[cfg(not(windows))]
    pub fn working_directory(&self) -> Option<PathBuf> {
        foreground_working_directory(self.master_fd, self.shell_pid, self.child_exited)
    }
}

/// Working directory of the foreground process of a PTY.
#[cfg(not(windows))]
pub fn foreground_working_directory(
    master_fd: RawFd,
    shell_pid: u32,
    child_exited: bool,
) -> Option<PathBuf> {
    // The PTY is closed once its child has exited, so its file descriptor might be in use for
    // something else already.
    if child_exited {
        return None;
    }

    foreground_process_path(master_fd, shell_pid).ok()
}

impl Drop for Pane {
    fn drop(&mut self) {
        // Shutdown the terminal's PTY.
        let _ = self.notifier.0.send(Msg::Shutdown);
    }
}

/// Result of removing a pane from [`Panes`].
#[derive(Debug, PartialEq, Eq)]
pub enum Removal<T> {
    /// The pane was removed.
    Removed(T),

    /// The pane is the only one left, so it was kept and its window must be closed instead.
    LastPane,

    /// No pane with this ID exists.
    Missing,
}

impl<T> Removal<T> {
    /// Check if the window must be closed, since its last pane is gone.
    pub fn closes_window(&self) -> bool {
        matches!(self, Self::LastPane)
    }
}

/// Panes of a window.
///
/// There always is at least one pane and exactly one of the panes is active.
pub struct Panes<T> {
    /// Panes in the order they were added.
    panes: Vec<(PaneId, T)>,

    /// Index of the active pane.
    active: usize,
}

impl Panes<Pane> {
    /// Create the panes of a window from its initial pane, which becomes the active one.
    pub fn from_pane(pane: Pane) -> Self {
        Self::new(pane.id(), pane)
    }

    /// Add a pane without changing the active one.
    pub fn add(&mut self, pane: Pane) -> PaneId {
        let id = pane.id();
        self.insert(id, pane);
        id
    }
}

impl<T> Panes<T> {
    /// Create the panes of a window from its initial pane, which becomes the active one.
    fn new(id: PaneId, pane: T) -> Self {
        Self { panes: vec![(id, pane)], active: 0 }
    }

    /// Add a pane without changing the active one.
    fn insert(&mut self, id: PaneId, pane: T) {
        self.panes.push((id, pane));
    }

    /// Number of panes, which is never zero.
    pub fn len(&self) -> usize {
        self.panes.len()
    }

    /// ID of the active pane.
    pub fn active_id(&self) -> PaneId {
        self.panes[self.active].0
    }

    /// Check if the pane with this ID is the active one.
    pub fn is_active(&self, id: PaneId) -> bool {
        self.active_id() == id
    }

    /// Pane after the active one, wrapping around to the first pane.
    ///
    /// Returns `None` if there is no other pane.
    pub fn next_pane(&self) -> Option<PaneId> {
        self.other_pane((self.active + 1) % self.panes.len())
    }

    /// Pane before the active one, wrapping around to the last pane.
    ///
    /// Returns `None` if there is no other pane.
    pub fn previous_pane(&self) -> Option<PaneId> {
        self.other_pane((self.active + self.panes.len() - 1) % self.panes.len())
    }

    /// Pane which becomes active when the active pane is removed.
    ///
    /// Returns `None` if there is no other pane.
    pub fn successor(&self) -> Option<PaneId> {
        self.other_pane(Self::successor_index(self.active))
    }

    /// Change the active pane.
    ///
    /// Returns `false` without changing anything if no pane with this ID exists.
    pub fn set_active(&mut self, id: PaneId) -> bool {
        match self.position(id) {
            Some(index) => {
                self.active = index;
                true
            },
            None => false,
        }
    }

    /// Pane receiving the window's input.
    pub fn active(&self) -> &T {
        &self.panes[self.active].1
    }

    /// Pane receiving the window's input.
    pub fn active_mut(&mut self) -> &mut T {
        &mut self.panes[self.active].1
    }

    /// Check if a pane with this ID exists.
    pub fn contains(&self, id: PaneId) -> bool {
        self.get(id).is_some()
    }

    /// Look up a pane by its ID.
    pub fn get(&self, id: PaneId) -> Option<&T> {
        self.panes.iter().find(|(pane_id, _)| *pane_id == id).map(|(_, pane)| pane)
    }

    /// Look up a pane by its ID.
    pub fn get_mut(&mut self, id: PaneId) -> Option<&mut T> {
        self.panes.iter_mut().find(|(pane_id, _)| *pane_id == id).map(|(_, pane)| pane)
    }

    /// Iterate over all panes in the order they were added.
    pub fn iter(&self) -> impl Iterator<Item = (PaneId, &T)> {
        self.panes.iter().map(|(id, pane)| (*id, pane))
    }

    /// Iterate over all panes in the order they were added.
    pub fn iter_mut(&mut self) -> impl Iterator<Item = (PaneId, &mut T)> {
        self.panes.iter_mut().map(|(id, pane)| (*id, pane))
    }

    /// Remove a pane.
    ///
    /// The last remaining pane is never removed. When the active pane is removed, the pane before
    /// it becomes active, or the one after it if it was the first pane.
    pub fn remove(&mut self, id: PaneId) -> Removal<T> {
        let index = match self.position(id) {
            Some(index) => index,
            None => return Removal::Missing,
        };

        if self.panes.len() == 1 {
            return Removal::LastPane;
        }

        // Move on to the successor of the active pane if it is the one getting removed.
        if index == self.active {
            self.active = Self::successor_index(self.active);
        }

        let (_, pane) = self.panes.remove(index);

        // Follow the active pane to its new index.
        if index < self.active {
            self.active -= 1;
        }

        Removal::Removed(pane)
    }

    /// Index of the pane which becomes active when the active pane at `index` is removed.
    fn successor_index(index: usize) -> usize {
        if index == 0 { 1 } else { index - 1 }
    }

    /// ID of the pane at `index`, unless it is the active pane or doesn't exist.
    fn other_pane(&self, index: usize) -> Option<PaneId> {
        self.panes.get(index).filter(|_| index != self.active).map(|(id, _)| *id)
    }

    /// Index of the pane with this ID.
    fn position(&self, id: PaneId) -> Option<usize> {
        self.panes.iter().position(|(pane_id, _)| *pane_id == id)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    use std::collections::HashSet;
    use std::thread;

    /// Create panes named `a`, `b` and `c`, with `a` being active.
    fn three_panes() -> (Panes<&'static str>, [PaneId; 3]) {
        let ids = [PaneId::next(), PaneId::next(), PaneId::next()];

        let mut panes = Panes::new(ids[0], "a");
        panes.insert(ids[1], "b");
        panes.insert(ids[2], "c");

        (panes, ids)
    }

    fn names(panes: &Panes<&'static str>) -> Vec<&'static str> {
        panes.iter().map(|(_, name)| *name).collect()
    }

    #[test]
    fn pane_ids_are_unique_across_threads() {
        let threads: Vec<_> = (0..4)
            .map(|_| thread::spawn(|| (0..100).map(|_| PaneId::next()).collect::<Vec<_>>()))
            .collect();

        let mut ids = HashSet::new();
        for thread in threads {
            for id in thread.join().unwrap() {
                assert!(ids.insert(id), "duplicate {id:?}");
            }
        }

        assert_eq!(ids.len(), 400);
    }

    #[test]
    fn initial_pane_is_active() {
        let id = PaneId::next();
        let panes = Panes::new(id, "a");

        assert_eq!(panes.active_id(), id);
        assert_eq!(*panes.active(), "a");
        assert_eq!(names(&panes), ["a"]);
    }

    #[test]
    fn insert_keeps_active_pane_and_order() {
        let (panes, ids) = three_panes();

        assert_eq!(panes.active_id(), ids[0]);
        assert_eq!(*panes.active(), "a");
        assert_eq!(names(&panes), ["a", "b", "c"]);

        let listed_ids: Vec<_> = panes.iter().map(|(id, _)| id).collect();
        assert_eq!(listed_ids, ids);
    }

    #[test]
    fn lookup_by_id() {
        let (mut panes, ids) = three_panes();
        let unknown = PaneId::next();

        assert_eq!(panes.get(ids[1]), Some(&"b"));
        assert_eq!(panes.get(ids[2]), Some(&"c"));
        assert_eq!(panes.get(unknown), None);

        assert!(panes.contains(ids[0]));
        assert!(!panes.contains(unknown));

        assert_eq!(panes.get_mut(unknown), None);
        *panes.get_mut(ids[1]).unwrap() = "changed";
        assert_eq!(names(&panes), ["a", "changed", "c"]);
    }

    #[test]
    fn set_active_changes_active_pane() {
        let (mut panes, ids) = three_panes();

        assert!(panes.set_active(ids[2]));
        assert_eq!(panes.active_id(), ids[2]);
        assert_eq!(*panes.active(), "c");

        *panes.active_mut() = "changed";
        assert_eq!(names(&panes), ["a", "b", "changed"]);
    }

    #[test]
    fn set_active_ignores_unknown_pane() {
        let (mut panes, ids) = three_panes();
        panes.set_active(ids[1]);

        assert!(!panes.set_active(PaneId::next()));
        assert_eq!(panes.active_id(), ids[1]);
    }

    #[test]
    fn remove_unknown_pane_changes_nothing() {
        let (mut panes, ids) = three_panes();

        assert_eq!(panes.remove(PaneId::next()), Removal::Missing);
        assert_eq!(names(&panes), ["a", "b", "c"]);
        assert_eq!(panes.active_id(), ids[0]);
    }

    #[test]
    fn remove_keeps_last_pane() {
        let id = PaneId::next();
        let mut panes = Panes::new(id, "a");

        assert_eq!(panes.remove(id), Removal::LastPane);
        assert_eq!(names(&panes), ["a"]);
        assert_eq!(panes.active_id(), id);
        assert_eq!(*panes.active(), "a");
    }

    #[test]
    fn remove_unknown_pane_keeps_last_pane() {
        let id = PaneId::next();
        let mut panes = Panes::new(id, "a");

        assert_eq!(panes.remove(PaneId::next()), Removal::Missing);
        assert_eq!(names(&panes), ["a"]);
        assert_eq!(panes.active_id(), id);
    }

    #[test]
    fn remove_makes_pane_unreachable() {
        let (mut panes, ids) = three_panes();

        assert_eq!(panes.remove(ids[1]), Removal::Removed("b"));
        assert_eq!(names(&panes), ["a", "c"]);
        assert!(!panes.contains(ids[1]));
        assert_eq!(panes.get(ids[1]), None);
        assert_eq!(panes.remove(ids[1]), Removal::Missing);
    }

    #[test]
    fn remove_inactive_pane_keeps_active_pane() {
        // Pane after the active one.
        let (mut panes, ids) = three_panes();
        panes.set_active(ids[1]);
        assert_eq!(panes.remove(ids[2]), Removal::Removed("c"));
        assert_eq!(panes.active_id(), ids[1]);
        assert_eq!(*panes.active(), "b");

        // Pane before the active one.
        let (mut panes, ids) = three_panes();
        panes.set_active(ids[1]);
        assert_eq!(panes.remove(ids[0]), Removal::Removed("a"));
        assert_eq!(panes.active_id(), ids[1]);
        assert_eq!(*panes.active(), "b");
    }

    #[test]
    fn remove_active_pane_activates_previous_pane() {
        let (mut panes, ids) = three_panes();
        panes.set_active(ids[2]);

        assert_eq!(panes.remove(ids[2]), Removal::Removed("c"));
        assert_eq!(panes.active_id(), ids[1]);
        assert_eq!(*panes.active(), "b");
    }

    #[test]
    fn remove_middle_active_pane_activates_previous_pane() {
        let (mut panes, ids) = three_panes();
        panes.set_active(ids[1]);

        assert_eq!(panes.remove(ids[1]), Removal::Removed("b"));
        assert_eq!(panes.active_id(), ids[0]);
    }

    #[test]
    fn remove_first_active_pane_activates_next_pane() {
        let (mut panes, ids) = three_panes();

        assert_eq!(panes.remove(ids[0]), Removal::Removed("a"));
        assert_eq!(panes.active_id(), ids[1]);
        assert_eq!(*panes.active(), "b");
    }

    #[test]
    fn remove_down_to_last_pane() {
        let (mut panes, ids) = three_panes();

        assert_eq!(panes.remove(ids[0]), Removal::Removed("a"));
        assert_eq!(panes.remove(ids[1]), Removal::Removed("b"));
        assert_eq!(panes.remove(ids[2]), Removal::LastPane);
        assert_eq!(panes.active_id(), ids[2]);
        assert_eq!(names(&panes), ["c"]);
    }

    #[test]
    fn len_counts_panes() {
        let (mut panes, ids) = three_panes();
        assert_eq!(panes.len(), 3);

        panes.remove(ids[1]);
        assert_eq!(panes.len(), 2);
    }

    #[test]
    fn iter_mut_visits_panes_in_order() {
        let (mut panes, ids) = three_panes();

        let mut visited = Vec::new();
        for (id, name) in panes.iter_mut() {
            visited.push(id);
            *name = "changed";
        }

        assert_eq!(visited, ids);
        assert_eq!(names(&panes), ["changed", "changed", "changed"]);
    }

    #[test]
    fn is_active_only_for_active_pane() {
        let (mut panes, ids) = three_panes();
        panes.set_active(ids[1]);

        assert!(!panes.is_active(ids[0]));
        assert!(panes.is_active(ids[1]));
        assert!(!panes.is_active(ids[2]));
        assert!(!panes.is_active(PaneId::next()));
    }

    #[test]
    fn next_cycles_through_panes_in_order() {
        let (mut panes, ids) = three_panes();

        // Start at the first pane and wrap around after the last one.
        for expected in [ids[1], ids[2], ids[0], ids[1]] {
            let next = panes.next_pane().unwrap();
            assert_eq!(next, expected);
            panes.set_active(next);
        }
    }

    #[test]
    fn previous_cycles_through_panes_in_reverse_order() {
        let (mut panes, ids) = three_panes();

        // Start at the first pane, which wraps around to the last one.
        for expected in [ids[2], ids[1], ids[0], ids[2]] {
            let previous = panes.previous_pane().unwrap();
            assert_eq!(previous, expected);
            panes.set_active(previous);
        }
    }

    #[test]
    fn next_and_previous_do_not_change_active_pane() {
        let (panes, ids) = three_panes();

        panes.next_pane();
        panes.previous_pane();

        assert_eq!(panes.active_id(), ids[0]);
    }

    #[test]
    fn single_pane_has_no_next_or_previous() {
        let panes = Panes::new(PaneId::next(), "a");

        assert_eq!(panes.next_pane(), None);
        assert_eq!(panes.previous_pane(), None);
    }

    #[test]
    fn two_panes_toggle_in_both_directions() {
        let ids = [PaneId::next(), PaneId::next()];
        let mut panes = Panes::new(ids[0], "a");
        panes.insert(ids[1], "b");

        assert_eq!(panes.next_pane(), Some(ids[1]));
        assert_eq!(panes.previous_pane(), Some(ids[1]));

        panes.set_active(ids[1]);
        assert_eq!(panes.next_pane(), Some(ids[0]));
        assert_eq!(panes.previous_pane(), Some(ids[0]));
    }

    #[test]
    fn successor_is_pane_activated_by_removal() {
        for active in 0..3 {
            let (mut panes, ids) = three_panes();
            panes.set_active(ids[active]);

            let successor = panes.successor().unwrap();
            assert_ne!(successor, ids[active]);

            assert_eq!(panes.remove(ids[active]), Removal::Removed(["a", "b", "c"][active]));
            assert_eq!(panes.active_id(), successor);
        }
    }

    #[test]
    fn single_pane_has_no_successor() {
        let panes = Panes::new(PaneId::next(), "a");

        assert_eq!(panes.successor(), None);
    }

    #[test]
    fn remove_inactive_pane_after_activating_successor() {
        // This is how the active pane is closed, to switch panes before the old one is gone.
        for active in 0..3 {
            let (mut panes, ids) = three_panes();
            panes.set_active(ids[active]);

            let successor = panes.successor().unwrap();
            panes.set_active(successor);

            assert!(matches!(panes.remove(ids[active]), Removal::Removed(_)));
            assert_eq!(panes.active_id(), successor);
            assert_eq!(panes.len(), 2);
        }
    }

    #[test]
    fn only_removal_of_last_pane_closes_window() {
        let (mut panes, ids) = three_panes();

        // Stale IDs never close the window, no matter how many panes are left.
        assert!(!panes.remove(PaneId::next()).closes_window());

        assert!(!panes.remove(ids[0]).closes_window());
        assert!(!panes.remove(ids[1]).closes_window());

        assert!(!panes.remove(ids[0]).closes_window());
        assert!(!panes.remove(PaneId::next()).closes_window());
        assert_eq!(panes.len(), 1);

        assert!(panes.remove(ids[2]).closes_window());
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
    fn pane_focus_requires_focused_window_and_active_pane() {
        assert!(pane_is_focused(true, true));

        // Background panes are never focused.
        assert!(!pane_is_focused(true, false));
        assert!(!pane_is_focused(false, false));

        // The active pane loses the focus with its window.
        assert!(!pane_is_focused(false, true));
    }

    #[test]
    fn clipboard_access_is_limited_to_focused_pane() {
        assert!(clipboard_access_allowed(true, true, true));

        // Unfocused terminals have no access, like without panes.
        assert!(!clipboard_access_allowed(false, true, true));

        // A stale terminal focus neither grants access to background panes nor unfocused windows.
        assert!(!clipboard_access_allowed(true, true, false));
        assert!(!clipboard_access_allowed(true, false, true));
        assert!(!clipboard_access_allowed(true, false, false));
    }
}
