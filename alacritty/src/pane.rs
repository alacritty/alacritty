//! Terminal panes of a window.

use std::error::Error;
#[cfg(not(windows))]
use std::fs::File;
#[cfg(not(windows))]
use std::io;
#[cfg(not(windows))]
use std::os::unix::io::AsRawFd;
#[cfg(not(windows))]
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use log::info;
use winit::event_loop::EventLoopProxy;
use winit::window::WindowId;

use alacritty_terminal::event::Event as TerminalEvent;
use alacritty_terminal::event_loop::{EventLoop as PtyEventLoop, Msg, Notifier};
use alacritty_terminal::grid::Dimensions;
use alacritty_terminal::sync::FairMutex;
use alacritty_terminal::term::Term;
#[cfg(not(windows))]
use alacritty_terminal::tty::foreground_process_path;
use alacritty_terminal::tty::{self, Options as PtyOptions};

use crate::config::UiConfig;
use crate::display::{GridMetrics, PaneView, SizeInfo};
use crate::event::{Event, EventProxy, InlineSearchState, SearchState};
use crate::layout::{Rect, SplitDirection};
use crate::message_bar::{Message, MessageBuffer};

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
    /// Split the active pane along its longer side and make the new pane the active one.
    Create,

    /// Split the active pane in a direction and make the new pane the active one.
    Split(SplitDirection),

    /// Make the pane after the active one the active pane.
    FocusNext,

    /// Make the pane before the active one the active pane.
    FocusPrevious,

    /// Make the pane below the pointer the active one, for a press of the left mouse button.
    ///
    /// The pane handles the press itself once it is the active one if `deliver_press` is set.
    Focus { pane_id: PaneId, deliver_press: bool },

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

/// Message shown by a pane.
///
/// The message bar of a window is hosted by its active pane, so no other pane has to make room
/// for it.
pub fn pane_message(message_buffer: &MessageBuffer, is_active_pane: bool) -> Option<&Message> {
    message_buffer.message().filter(|_| is_active_pane)
}

/// Terminal with its PTY, which is displayed inside of a window.
pub struct Pane {
    pub terminal: Arc<FairMutex<Term<EventProxy>>>,

    /// State for displaying the terminal, which has the size of the terminal.
    pub view: PaneView,

    /// Last title set by the terminal, or `None` while the default title is used.
    pub title: Option<String>,

    /// Process running inside the PTY.
    #[cfg(not(windows))]
    pub child: PaneChild,

    pub cursor_blink_timed_out: bool,
    pub inline_search_state: InlineSearchState,
    pub search_state: SearchState,
    pub notifier: Notifier,
}

impl Pane {
    /// Create a new terminal and spawn the shell running inside of it.
    ///
    /// The terminal has the supplied size and is displayed inside of `rect`. All events emitted
    /// by the terminal are addressed to `id`, which must not be used by any other pane.
    pub fn new(
        id: PaneId,
        config: &UiConfig,
        pty_config: &PtyOptions,
        rect: Rect,
        size_info: &SizeInfo,
        window_id: WindowId,
        proxy: EventLoopProxy<Event>,
    ) -> Result<Self, Box<dyn Error>> {
        info!("PTY dimensions: {:?} x {:?}", size_info.screen_lines(), size_info.columns());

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
        let child = PaneChild::new(pty.file(), pty.child().id())?;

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
            terminal,
            view: PaneView::new(rect, *size_info, config),
            #[cfg(not(windows))]
            child,
            notifier: Notifier(loop_tx),
            cursor_blink_timed_out: Default::default(),
            inline_search_state: Default::default(),
            search_state: Default::default(),
            title: Default::default(),
        })
    }

    /// Remember that the process running inside the PTY has exited.
    pub fn mark_exited(&mut self) {
        #[cfg(not(windows))]
        self.child.mark_exited();
    }

    /// Update the pane after a change to its window, which moves it to `rect`.
    ///
    /// The message is the one shown by this pane, see [`pane_message`].
    ///
    /// This locks the terminal, so it must not be called while it is locked already.
    ///
    /// Returns `true` if the size of the pane has changed.
    pub fn update_view(
        &mut self,
        rect: Rect,
        metrics: &GridMetrics,
        message: Option<&Message>,
    ) -> bool {
        let mut terminal = self.terminal.lock();
        self.view.update(
            &mut terminal,
            &mut self.notifier,
            rect,
            metrics,
            message,
            &mut self.search_state,
        )
    }
}

/// Process running inside the PTY of a pane.
#[cfg(not(windows))]
pub struct PaneChild {
    /// Master side of the PTY, for looking up its foreground process.
    ///
    /// This is a duplicate owned by the pane, see [`duplicate_master`]. It is `None` once the
    /// process has exited.
    master: Option<File>,

    /// Process ID of the shell.
    shell_pid: u32,
}

#[cfg(not(windows))]
impl PaneChild {
    /// Keep track of the process with the supplied ID, which was spawned inside of a PTY.
    fn new(master: &File, shell_pid: u32) -> io::Result<Self> {
        Ok(Self { master: Some(duplicate_master(master)?), shell_pid })
    }

    /// Remember that the process has exited.
    ///
    /// This releases the duplicate of the PTY's master, so it gets closed together with the PTY
    /// itself instead of staying open for as long as the pane is kept around.
    pub fn mark_exited(&mut self) {
        self.master = None;
    }

    /// Working directory of the foreground process running inside the PTY.
    pub fn working_directory(&self) -> Option<PathBuf> {
        // There is no foreground process anymore once the child has exited.
        let master = self.master.as_ref()?;
        foreground_process_path(master.as_raw_fd(), self.shell_pid).ok()
    }
}

/// Duplicate the master side of a PTY.
///
/// The PTY closes its own file descriptor as soon as its I/O thread is done, which isn't always
/// reported. Since the duplicate is owned by the caller, its file descriptor can't be reused for
/// anything else in the meantime, like the PTY of another pane.
#[cfg(not(windows))]
fn duplicate_master(master: &File) -> io::Result<File> {
    master.try_clone()
}

impl Drop for Pane {
    fn drop(&mut self) {
        // Shutdown the terminal's PTY.
        let _ = self.notifier.0.send(Msg::Shutdown);
    }
}

/// Result of closing a pane.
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
/// There always is at least one pane and exactly one of the panes is active. The panes have no
/// order of their own, since they are arranged by the layout of their window.
pub struct Panes<T> {
    panes: Vec<(PaneId, T)>,

    /// ID of the active pane, which always exists.
    active: PaneId,
}

impl<T> Panes<T> {
    /// Create the panes of a window from its initial pane, which becomes the active one.
    pub fn new(id: PaneId, pane: T) -> Self {
        Self { panes: vec![(id, pane)], active: id }
    }

    /// Add a pane without changing the active one.
    ///
    /// The ID must not be used by any other pane.
    pub fn insert(&mut self, id: PaneId, pane: T) {
        debug_assert!(!self.contains(id));

        self.panes.push((id, pane));
    }

    /// Number of panes, which is never zero.
    pub fn len(&self) -> usize {
        self.panes.len()
    }

    /// ID of the active pane.
    pub fn active_id(&self) -> PaneId {
        self.active
    }

    /// Check if the pane with this ID is the active one.
    pub fn is_active(&self, id: PaneId) -> bool {
        self.active == id
    }

    /// Change the active pane.
    ///
    /// Returns `false` without changing anything if no pane with this ID exists.
    pub fn set_active(&mut self, id: PaneId) -> bool {
        let exists = self.contains(id);
        if exists {
            self.active = id;
        }

        exists
    }

    /// Pane receiving the window's input.
    pub fn active(&self) -> &T {
        self.get(self.active).expect("active pane exists")
    }

    /// Pane receiving the window's input.
    pub fn active_mut(&mut self) -> &mut T {
        self.get_mut(self.active).expect("active pane exists")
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

    /// Iterate over all panes in no particular order.
    pub fn iter(&self) -> impl Iterator<Item = (PaneId, &T)> {
        self.panes.iter().map(|(id, pane)| (*id, pane))
    }

    /// Iterate over all panes in no particular order.
    pub fn iter_mut(&mut self) -> impl Iterator<Item = (PaneId, &mut T)> {
        self.panes.iter_mut().map(|(id, pane)| (*id, pane))
    }

    /// Remove a pane which isn't the active one.
    ///
    /// The active pane is never removed, so there always is one. Another pane has to be made the
    /// active one first, which is up to the layout of the window.
    ///
    /// Returns `None` without changing anything if the pane is active or doesn't exist.
    pub fn remove(&mut self, id: PaneId) -> Option<T> {
        if self.is_active(id) {
            return None;
        }

        let index = self.panes.iter().position(|(pane_id, _)| *pane_id == id)?;
        let (_, pane) = self.panes.swap_remove(index);

        Some(pane)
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

    /// Names of all panes, sorted since the panes have no order.
    fn names(panes: &Panes<&'static str>) -> Vec<&'static str> {
        let mut names: Vec<_> = panes.iter().map(|(_, name)| *name).collect();
        names.sort_unstable();
        names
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
    fn insert_keeps_active_pane() {
        let (panes, ids) = three_panes();

        assert_eq!(panes.active_id(), ids[0]);
        assert_eq!(*panes.active(), "a");
        assert_eq!(names(&panes), ["a", "b", "c"]);

        let listed_ids: HashSet<_> = panes.iter().map(|(id, _)| id).collect();
        assert_eq!(listed_ids, HashSet::from(ids));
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
        assert_eq!(names(&panes), ["a", "c", "changed"]);
    }

    #[test]
    fn set_active_changes_active_pane() {
        let (mut panes, ids) = three_panes();

        assert!(panes.set_active(ids[2]));
        assert_eq!(panes.active_id(), ids[2]);
        assert_eq!(*panes.active(), "c");

        *panes.active_mut() = "changed";
        assert_eq!(panes.get(ids[2]), Some(&"changed"));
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

        assert_eq!(panes.remove(PaneId::next()), None);
        assert_eq!(names(&panes), ["a", "b", "c"]);
        assert_eq!(panes.active_id(), ids[0]);
    }

    #[test]
    fn remove_never_removes_active_pane() {
        // Without an active pane, nothing would receive the input of the window.
        for active in 0..3 {
            let (mut panes, ids) = three_panes();
            panes.set_active(ids[active]);

            assert_eq!(panes.remove(ids[active]), None);

            assert_eq!(panes.active_id(), ids[active]);
            assert_eq!(*panes.active(), ["a", "b", "c"][active]);
            assert_eq!(names(&panes), ["a", "b", "c"]);
        }

        // The last pane is always the active one.
        let id = PaneId::next();
        let mut panes = Panes::new(id, "a");
        assert_eq!(panes.remove(id), None);
        assert_eq!(*panes.active(), "a");
    }

    #[test]
    fn remove_makes_pane_unreachable() {
        let (mut panes, ids) = three_panes();

        assert_eq!(panes.remove(ids[1]), Some("b"));
        assert_eq!(names(&panes), ["a", "c"]);
        assert!(!panes.contains(ids[1]));
        assert_eq!(panes.get(ids[1]), None);
        assert_eq!(panes.remove(ids[1]), None);
    }

    #[test]
    fn remove_inactive_pane_keeps_active_pane() {
        for (active, removed) in [(1, 2), (1, 0), (0, 1), (2, 0), (0, 2), (2, 1)] {
            let (mut panes, ids) = three_panes();
            panes.set_active(ids[active]);

            assert_eq!(panes.remove(ids[removed]), Some(["a", "b", "c"][removed]));

            assert_eq!(panes.active_id(), ids[active]);
            assert_eq!(*panes.active(), ["a", "b", "c"][active]);
            assert_eq!(panes.len(), 2);

            // The remaining panes are still found by their own IDs.
            for kept in (0..3).filter(|kept| *kept != removed) {
                assert_eq!(panes.get(ids[kept]), Some(&["a", "b", "c"][kept]));
            }
        }
    }

    #[test]
    fn remove_down_to_active_pane() {
        let (mut panes, ids) = three_panes();
        panes.set_active(ids[2]);

        assert_eq!(panes.remove(ids[0]), Some("a"));
        assert_eq!(panes.remove(ids[1]), Some("b"));
        assert_eq!(panes.remove(ids[2]), None);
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
    fn iter_mut_visits_every_pane_once() {
        let (mut panes, ids) = three_panes();

        let mut visited = HashSet::new();
        for (id, name) in panes.iter_mut() {
            assert!(visited.insert(id));
            *name = "changed";
        }

        assert_eq!(visited, HashSet::from(ids));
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
    fn only_removal_of_last_pane_closes_window() {
        assert!(Removal::<()>::LastPane.closes_window());

        // Stale IDs never close the window, no matter how many panes are left.
        assert!(!Removal::<()>::Missing.closes_window());
        assert!(!Removal::Removed(()).closes_window());
    }

    #[test]
    fn message_is_only_shown_by_active_pane() {
        use crate::message_bar::MessageType;

        let mut message_buffer = MessageBuffer::default();
        assert_eq!(pane_message(&message_buffer, true), None);

        let message = Message::new("message".into(), MessageType::Warning);
        message_buffer.push(message.clone());

        assert_eq!(pane_message(&message_buffer, true), Some(&message));

        // No other pane makes room for the message bar.
        assert_eq!(pane_message(&message_buffer, false), None);
    }

    #[cfg(not(windows))]
    #[test]
    fn duplicated_master_outlives_pty_file_descriptor() {
        use std::os::unix::fs::MetadataExt;

        let pty_master = tempfile::tempfile().unwrap();
        let pty_fd = pty_master.as_raw_fd();
        let inode = pty_master.metadata().unwrap().ino();

        let master = duplicate_master(&pty_master).unwrap();
        assert_ne!(master.as_raw_fd(), pty_fd);

        // The PTY closes its file descriptor once its I/O thread is done.
        drop(pty_master);

        // Files opened afterwards, like the PTY of another pane, never get the same number.
        let files: Vec<_> = (0..16).map(|_| tempfile::tempfile().unwrap()).collect();
        for file in &files {
            assert_ne!(file.as_raw_fd(), master.as_raw_fd());
        }

        assert_eq!(master.metadata().unwrap().ino(), inode);
    }

    #[cfg(not(windows))]
    #[test]
    fn working_directory_lookup_requires_running_child() {
        let master = tempfile::tempfile().unwrap();
        let mut child = PaneChild::new(&master, std::process::id()).unwrap();

        // Without controlling process the lookup falls back to the supplied process.
        #[cfg(any(target_os = "macos", target_os = "linux"))]
        assert!(child.working_directory().is_some());

        child.mark_exited();

        assert_eq!(child.working_directory(), None);
    }

    #[cfg(not(windows))]
    #[test]
    fn exited_child_releases_pty() {
        use std::io::{ErrorKind, Read};
        use std::os::fd::OwnedFd;
        use std::os::unix::net::UnixStream;

        // The other end of the socket observes the master like the processes inside the PTY do.
        let (master, mut slave) = UnixStream::pair().unwrap();
        slave.set_nonblocking(true).unwrap();
        let pty_master = File::from(OwnedFd::from(master));

        let mut child = PaneChild::new(&pty_master, std::process::id()).unwrap();

        // The PTY closes its file descriptor once its I/O thread is done.
        drop(pty_master);

        // The duplicate keeps the PTY open while the process is running.
        let mut buf = [0; 1];
        assert_eq!(slave.read(&mut buf).unwrap_err().kind(), ErrorKind::WouldBlock);

        child.mark_exited();

        // Processes which are still attached to the PTY must be hung up right away.
        assert_eq!(slave.read(&mut buf).unwrap(), 0);
        assert!(child.master.is_none());
        assert_eq!(child.working_directory(), None);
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
