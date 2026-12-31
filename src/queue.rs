//! Single-threaded event queue for components to communicate (like gitui's
//! `queue` module).

use std::cell::RefCell;
use std::collections::VecDeque;
use std::path::PathBuf;
use std::rc::Rc;

use crate::svn::models::LogEntry;

/// Which parts of the app need a refresh/redraw.
///
/// Hand-rolled bit flags — two flags plus their combination don't justify
/// the bitflags crate.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct NeedsUpdate(u32);

impl NeedsUpdate {
    /// refresh every view covered by these flags (status and log; the
    /// patches tab manages its own refresh and has no flag)
    pub const ALL: Self = Self(Self::STATUS.0 | Self::LOG.0);
    /// status tree / diff may have changed
    pub const STATUS: Self = Self(0b0001);
    /// log view may have changed
    pub const LOG: Self = Self(0b0010);

    /// Whether all bits of `other` are set in `self`.
    pub fn contains(self, other: Self) -> bool {
        self.0 & other.0 == other.0
    }
}

impl std::ops::BitOr for NeedsUpdate {
    type Output = Self;
    fn bitor(self, rhs: Self) -> Self {
        Self(self.0 | rhs.0)
    }
}

/// Requests that components push to the app for processing.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum InternalEvent {
    /// Refresh request with flags
    Update(NeedsUpdate),
    /// Show an info message popup
    ShowInfoMsg(String),
    /// Open the help popup
    OpenHelp,
    /// Close the top popup
    ClosePopup,
    /// Focus the commit input
    OpenCommit,
    /// Ask for confirmation of a pending action
    Confirm(ConfirmAction),
    /// The user confirmed an action (pushed by the confirm popup)
    Confirmed(ConfirmAction),
    /// Switch to a tab
    SwitchTab(Tab),
    /// Refresh status from the working copy
    RefreshStatus,
    /// Read `svn status -u` and show the update preview before updating
    RequestUpdatePreview,
    /// Open the branch/target picker for `svn switch` (status tab)
    OpenSwitch,
    /// Re-run the request behind the open fullscreen diff (F5 in the popup)
    RefreshDiff,
    /// Run svn add on the given paths
    AddFiles(Vec<String>),
    /// Run svn rm on the given paths (schedule deletion of missing files)
    RemoveFiles(Vec<String>),
    /// Request a diff of the currently selected file (fullscreen)
    RequestFileDiff,
    /// Request blame of a file (path relative to the working copy root)
    RequestBlame(String),
    /// Show read-only conflict details for a path (`x` on a conflicted entry)
    ShowConflictDetails(String),
    /// Request the history of the currently selected file (status tab)
    RequestFileHistory,
    /// Open the history popup for a specific path (e.g. from file finder)
    OpenFileHistory(String),
    /// Open the fuzzy file finder popup
    OpenFileFinder,
    /// Repository tab: load one directory level at HEAD
    RepoLoad(String),
    /// Repository tab: preview a file at HEAD
    RepoPreview(String),
    /// Repository tab: show `svn log` for a path/URL
    RepoLog(String),
    /// Request a diff of the selected revision (log tab). With `Some(path)`
    /// the diff is limited to that one file — a working-copy-root-relative
    /// path (file history popup, blame popup).
    RequestRevisionDiff(u64, Option<String>),
    /// Request a revision diff for a repository-root-relative changed path
    /// from `svn log -v` (log tab `p`). `action` selects the peg revision:
    /// deleted paths must be resolved just before the deletion revision.
    RequestRepositoryPathDiff {
        revision: u64,
        action: char,
        path: String,
    },
    /// Request a combined diff of several marked revisions (log tab)
    RequestRangeDiff(Vec<u64>),
    /// Search the full commit history (Enter in the log search popup)
    SearchLog(String),
    /// Open the commit search popup (log tab)
    OpenLogSearch,
    /// Live-update the log filter while typing in the search popup
    LogSearchInput(String),
    /// Toggle the log tab's "my commits" view (`m`)
    ToggleMyCommits,
    /// Open the status file filter popup (status tab)
    OpenStatusFilter,
    /// Live-update the status file filter while typing in the popup
    StatusFilterInput(String),
    /// Load older revisions at the bottom of the log list; in "my commits"
    /// mode this requests the next background batch of 20 matching commits
    LogLoadMore,
    /// Load the next page of a file's history (file history popup);
    /// `before_rev` is the oldest revision currently loaded
    FileLogLoadMore {
        path: String,
        before_rev: u64,
        stop_on_copy: bool,
    },
    /// Reload a file-history popup with/without `--stop-on-copy`
    ReloadFileLog { path: String, stop_on_copy: bool },
    /// Show the full info of the selected commit (log tab)
    ShowCommitInfo(LogEntry),
    /// Pick one changed path from a revision (log tab `p`)
    OpenChangedPaths(u64, Vec<(char, String)>),
    /// Preview a patch file in the diff popup (patches tab)
    PreviewPatch(PathBuf),
    /// Load the whole file behind the open diff (`f` in a diff view):
    /// `revision` None means the working-copy file
    RequestFileContent {
        path: String,
        revision: Option<u64>,
        /// The diff's colours, applied to the whole-file view
        overlay: crate::svn::models::FileOverlay,
        /// New-side line number the view should open at (the diff row
        /// the `f` came from), so the reader keeps their place
        anchor: Option<u64>,
    },
}

/// An action that needs user confirmation.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ConfirmAction {
    /// Commit with message and optional paths
    Commit { message: String, paths: Vec<String> },
    /// Revert the given paths
    Revert(Vec<String>),
    /// Update the working copy
    Update,
    /// Run `svn cleanup` on the working copy (remove stale write locks)
    Cleanup,
    /// Kill a specific running cancellable mutation (update/switch/cleanup),
    /// identified by the id assigned when it was queued
    CancelOperation(u64),
    /// Update working copy to a revision
    UpdateToRevision(u64),
    /// Switch the working copy to another branch/target (`svn switch`)
    Switch(String),
    /// Apply a patch file to the working copy (svn patch)
    ApplyPatch(PathBuf),
    /// Delete a patch file from the patch directory
    DeletePatch(PathBuf),
}

/// Which main tab is active.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Tab {
    Status,
    Log,
    Patches,
    /// `.svnignore` editor
    Ignore,
    /// Read-only repository browser (branches/tags/files at HEAD)
    Repo,
}

/// Simple FIFO queue shared via Rc, so components can push events without
/// holding a reference to the app.
#[derive(Clone, Default)]
pub struct Queue {
    data: Rc<RefCell<VecDeque<InternalEvent>>>,
}

impl Queue {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn push(&self, ev: InternalEvent) {
        self.data.borrow_mut().push_back(ev);
    }

    pub fn pop(&self) -> Option<InternalEvent> {
        self.data.borrow_mut().pop_front()
    }

    pub fn drain(&self) -> Vec<InternalEvent> {
        let mut v = Vec::new();
        while let Some(ev) = self.pop() {
            v.push(ev);
        }
        v
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fifo_order() {
        let q = Queue::new();
        q.push(InternalEvent::OpenHelp);
        q.push(InternalEvent::RefreshStatus);
        assert_eq!(q.pop(), Some(InternalEvent::OpenHelp));
        assert_eq!(q.pop(), Some(InternalEvent::RefreshStatus));
        assert_eq!(q.pop(), None);
    }

    #[test]
    fn drain_returns_all_and_clears() {
        let q = Queue::new();
        q.push(InternalEvent::ClosePopup);
        q.push(InternalEvent::ClosePopup);
        let drained = q.drain();
        assert_eq!(drained.len(), 2);
        assert_eq!(q.pop(), None);
    }

    #[test]
    fn needs_update_flags() {
        let all = NeedsUpdate::ALL;
        assert!(all.contains(NeedsUpdate::STATUS));
        assert!(all.contains(NeedsUpdate::LOG));
        assert_eq!(NeedsUpdate::STATUS | NeedsUpdate::LOG, all);
        // distinct, non-overlapping bits
        assert!(!NeedsUpdate::STATUS.contains(NeedsUpdate::LOG));
        assert!(!NeedsUpdate::LOG.contains(NeedsUpdate::STATUS));
        let s = NeedsUpdate::STATUS;
        assert_eq!(s | NeedsUpdate::LOG, NeedsUpdate::STATUS | NeedsUpdate::LOG);
    }
}
