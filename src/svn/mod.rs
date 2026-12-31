//! Thin wrapper around the `svn` command line client.
//!
//! Mirrors the role of gitui's `asyncgit` crate: all SVN operations run on
//! background threads and report results through a channel, so the UI never
//! blocks on repository I/O.

pub mod models;
pub mod parser;

use crossbeam_channel::Sender;
use models::{
    BlameLine, ConflictDetails, Credential, LogEntry, LogPage, PreparedDiff, RemoteStatus,
    StatusEntry, SvnInfo,
};
use parser::parse_diff_content;
use std::cell::RefCell;
use std::panic::AssertUnwindSafe;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Instant;

/// One queued working-copy mutation, executed by the mutation worker.
type MutationJob = Box<dyn FnOnce() + Send + 'static>;

/// Minimum supported svn client version. Determined by the youngest
/// features svnui uses: `svn log --search` (1.8) and `svn patch` (1.7).
pub const MIN_SVN_VERSION: (u32, u32, u32) = (1, 8, 0);

/// Path-list size above which `--targets <file>` is used instead of argv.
/// The exact value only avoids temp files for routine small operations;
/// the important property is that huge stage-all lists stay below ARG_MAX.
const TARGETS_THRESHOLD: usize = 128;

/// Cancellation state shared by one `Svn` client (and its clones).
///
/// Kept per client rather than in globals: tests, benchmarks and future
/// multi-working-copy sessions can run mutations concurrently, and one
/// client's Ctrl+x must never kill another client's svn process.
#[derive(Default)]
struct CancelInner {
    /// PID of the svn process running for this client's mutation (0 = none).
    pid: u32,
    /// Only update/switch/cleanup may be interrupted; commit and friends
    /// must never receive the signal even if a queued cancellable job's
    /// confirmation is stale.
    cancellable: bool,
    /// Set by `Svn::cancel`; the mutation runner turns the killed child into
    /// a clean "operation cancelled" error instead of a generic svn failure.
    requested: bool,
}

/// Cancellation state shared by one `Svn` client (and its clones). The
/// mutex makes checking `cancellable`, reading the PID and recording the
/// request atomic with respect to the mutation worker starting/ending a
/// job.
#[derive(Default)]
struct CancelState {
    inner: Mutex<CancelInner>,
}

impl CancelState {
    fn lock(&self) -> MutexGuard<'_, CancelInner> {
        self.inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }
}

thread_local! {
    /// The client whose mutation is running on this worker thread; only
    /// those commands register their PID for cancellation.
    static CANCEL_STATE: RefCell<Option<Arc<CancelState>>> = const { RefCell::new(None) };
}

/// Result of a finished SVN background operation.
#[derive(Clone, Debug)]
pub enum AsyncSvnNotification {
    /// Working copy check at startup
    Info(Result<SvnInfo, String>),
    /// `svn --version --quiet` output (startup version gate)
    Version(Result<String, String>),
    /// Cached credentials from `svn auth`: lets the commit-message picker
    /// tell the user's own commits apart. Fetched once after `Info`
    /// (the realm→host match needs the repository URL).
    Auth(Result<Vec<Credential>, String>),
    /// Repository overview for the info popup (global `i` key): local +
    /// remote HEAD info. Boxed: two SvnInfo would make the enum huge.
    RepoInfo(Result<Box<(SvnInfo, Option<SvnInfo>)>, String>),
    /// `svn status` result. The id is a per-`Svn` request sequence number,
    /// allocated monotonically at issue time, so the app layer can drop
    /// stale results that arrive out of order.
    Status(u64, Result<Vec<StatusEntry>, String>),
    /// `svn status -u --xml` (remote status) used by the update preview.
    RemoteStatus(Result<RemoteStatus, String>),
    Diff {
        path: String,
        /// Fullscreen-request token: `Some(id)` when the request came from
        /// a fullscreen diff action, `None` for status-pane previews
        req: Option<u64>,
        /// Parsed on the worker thread: the UI never re-parses big diffs
        result: Result<PreparedDiff, String>,
    },
    /// `svn log` result; the id is a request sequence number, as on `Status`
    Log(u64, Result<Vec<LogEntry>, String>),
    /// Author-filtered page from the latest branch history ("my commits");
    /// `id` identifies the request so superseded results can be dropped
    LogMine {
        id: u64,
        result: Result<LogPage, String>,
    },
    /// Older author-filtered batch prefetched in the background
    LogMineAppend {
        id: u64,
        result: Result<LogPage, String>,
    },
    /// `svn log` restricted to a single file
    FileLog {
        path: String,
        result: Result<Vec<LogEntry>, String>,
    },
    /// Older revisions appended to a file's history (pagination);
    /// `before_rev` is the oldest revision loaded when the request was
    /// issued (correlation, as on `LogAppend`)
    FileLogAppend {
        path: String,
        before_rev: u64,
        result: Result<Vec<LogEntry>, String>,
    },
    /// All versioned files in the working copy (`svn list -R`)
    ListFiles(Result<Vec<String>, String>),
    /// One directory of the repository browser (read-only, at HEAD)
    RepoList {
        url: String,
        result: Result<Vec<(String, bool)>, String>,
    },
    /// File content for the repository browser's preview
    RepoFile {
        url: String,
        result: Result<String, String>,
    },
    /// Raw `svn log` output for a repository path (read-only popup)
    RepoLog {
        url: String,
        result: Result<String, String>,
    },
    RevisionDiff {
        revision: u64,
        /// Fullscreen-request token (as on `Diff`)
        req: Option<u64>,
        /// Parsed on the worker thread (as on `Diff`)
        result: Result<PreparedDiff, String>,
    },
    /// Combined diff of a revision range (`svn diff -r from-1:to`)
    RangeDiff {
        from: u64,
        to: u64,
        /// Fullscreen-request token (as on `Diff`)
        req: Option<u64>,
        /// Parsed on the worker thread (as on `Diff`)
        result: Result<PreparedDiff, String>,
    },
    Blame {
        path: String,
        result: Result<Vec<BlameLine>, String>,
    },
    Update(Result<String, String>),
    Commit(Result<String, String>),
    Add(Result<Vec<String>, String>),
    /// `svn rm` of missing (`!`) paths: schedules their deletion
    Remove(Result<Vec<String>, String>),
    Revert(Result<Vec<String>, String>),
    /// Read-only conflict details from `svn info`; `None` when the path
    /// has no conflict markers (it may have been resolved meanwhile).
    ConflictDetails {
        path: String,
        result: Result<Option<ConflictDetails>, String>,
    },
    /// `svn cleanup`: no text on success (svn prints nothing)
    Cleanup(Result<(), String>),
    /// Whole file for the diff view's `f`: parsed on the worker thread
    FileContent {
        path: String,
        /// None = the working-copy file
        revision: Option<u64>,
        result: Result<PreparedDiff, String>,
    },
    /// Working copy updated to a specific revision (svn update -r N)
    UpdateToRevision(Result<String, String>),
    /// Switch targets discovered in the repository (`svn list ^/` plus
    /// `^/branches` and `^/tags`) for the switch popup
    SwitchTargets(Result<Vec<String>, String>),
    /// `svn switch` result (the target the working copy moved to)
    Switch(Result<String, String>),
    /// Non-fatal `svn info` re-read after a switch: the branch/URL in the
    /// status bar changed, but a transient failure must not turn into the
    /// fatal startup error `check_info` reports
    RefreshInfo(Result<SvnInfo, String>),
    /// Full-history search results (`svn log --search`); `pattern` is the
    /// search term the request was issued with (correlation: stale results
    /// for an older pattern must not overwrite a newer search)
    LogSearch {
        pattern: String,
        result: Result<Vec<LogEntry>, String>,
    },
    /// Older revisions appended to the log list (pagination); `before_rev`
    /// is the revision the request was issued with (correlation, as above)
    LogAppend {
        before_rev: u64,
        result: Result<Vec<LogEntry>, String>,
    },
    /// `svn diff` of the whole working copy, saved as a patch file.
    /// Raw bytes: non-UTF-8 file content in the diff must survive a save +
    /// apply round-trip unchanged.
    CreatePatch(Result<Vec<u8>, String>),
    /// `svn patch <file>` applied to the working copy
    ApplyPatch(Result<String, String>),
}

/// The SVN client. Cheap to clone (path + channels; clones share the
/// same mutation queue).
#[derive(Clone)]
pub struct Svn {
    cwd: PathBuf,
    tx: Sender<AsyncSvnNotification>,
    /// FIFO queue feeding a single dedicated mutation worker thread.
    /// Working copy mutations (`add`, `commit`, `revert`, `update`,
    /// `switch`, `cleanup`, `apply_patch`) must run one at a time
    /// AND in issue order — e.g. an auto-staging `svn add` must finish
    /// before the following `svn commit`, or svn fails with
    /// E155004/E155010 for a legitimate action sequence. A mutex alone
    /// would not be enough: it serializes execution but lets later-issued
    /// ops win the lock. Read-only ops (status/log/diff/blame/list) bypass
    /// this queue and each run on their own thread.
    mutation_queue: Sender<MutationJob>,
    /// Request sequence counter shared by every clone of this client. Ids
    /// are handed out at issue time on the calling thread, so they are
    /// monotonically increasing across both the read-only worker threads
    /// and the single mutation worker (same counter).
    request_seq: Arc<AtomicU64>,
    /// Cancellation state for the current mutation (shared by clones).
    cancel: Arc<CancelState>,
}

impl Svn {
    pub fn new(cwd: PathBuf, tx: Sender<AsyncSvnNotification>) -> Self {
        let (job_tx, job_rx) = crossbeam_channel::unbounded::<MutationJob>();
        let worker_rx = job_rx.clone();
        let worker = std::thread::Builder::new()
            .name("svn-mutation-worker".to_string())
            .spawn(move || {
                // the worker exits when every Svn clone is dropped
                while let Ok(job) = worker_rx.recv() {
                    job();
                }
            });
        if worker.is_err() {
            // no worker: sends on mutation_queue will fail and the
            // caller runs the job inline (see spawn_mutating)
            drop(job_rx);
        }
        Self {
            cwd,
            tx,
            mutation_queue: job_tx,
            request_seq: Arc::new(AtomicU64::new(0)),
            cancel: Arc::new(CancelState::default()),
        }
    }

    /// Allocate the next request sequence number (see `request_seq`).
    fn next_request_id(&self) -> u64 {
        self.request_seq.fetch_add(1, Ordering::Relaxed)
    }

    /// Point the client at a different working-copy directory. Used once at
    /// startup when `svn info` reports the real working-copy root (the app
    /// may have been launched from a subdirectory).
    pub fn set_cwd(&mut self, cwd: PathBuf) {
        self.cwd = cwd;
    }

    /// Run `f`, converting a panic into the operation's error
    /// notification, and deliver exactly one notification.
    fn execute<F, E>(f: F, on_err: E, tx: &Sender<AsyncSvnNotification>)
    where
        F: FnOnce() -> AsyncSvnNotification,
        E: FnOnce(String) -> AsyncSvnNotification,
    {
        let notif = match std::panic::catch_unwind(AssertUnwindSafe(f)) {
            Ok(notif) => notif,
            Err(payload) => {
                let msg = payload
                    .downcast_ref::<&str>()
                    .map(|s| (*s).to_string())
                    .or_else(|| payload.downcast_ref::<String>().cloned())
                    .unwrap_or_else(|| "unknown panic".to_string());
                on_err(format!("worker panicked: {msg}"))
            }
        };
        let _ = tx.send(notif);
    }

    /// Run `f` on a worker thread and send its notification.
    ///
    /// Exactly one notification is delivered even on failure: the caller
    /// has already bumped `pending`, so a lost notification would wedge
    /// the spinner forever. `on_err` turns an error message into the
    /// operation's error notification when the thread cannot be spawned
    /// or `f` panics.
    fn spawn<F, E>(&self, f: F, on_err: E)
    where
        F: FnOnce() -> AsyncSvnNotification + Send + 'static,
        E: FnOnce(String) -> AsyncSvnNotification + Send + Clone + 'static,
    {
        let tx = self.tx.clone();
        // a failed spawn consumes the worker closure, so the spawn-error
        // path below needs its own copy of the constructor
        let worker_on_err = on_err.clone();
        let spawned = std::thread::Builder::new()
            .name("svn-worker".to_string())
            .spawn(move || Self::execute(f, worker_on_err, &tx));
        if let Err(e) = spawned {
            let _ = self.tx.send(on_err(format!("failed to spawn worker: {e}")));
        }
    }

    /// Like `spawn`, but the job runs on the single mutation worker, so
    /// mutations execute one at a time in the order they were issued.
    fn spawn_mutating<F, E>(&self, f: F, on_err: E)
    where
        F: FnOnce() -> AsyncSvnNotification + Send + 'static,
        E: FnOnce(String) -> AsyncSvnNotification + Send + Clone + 'static,
    {
        self.spawn_mutating_with_cancel(f, on_err, false);
    }

    /// Mutation job that may be stopped by `Svn::cancel` (update/switch/
    /// cleanup only).
    fn spawn_mutating_cancellable<F, E>(&self, f: F, on_err: E)
    where
        F: FnOnce() -> AsyncSvnNotification + Send + 'static,
        E: FnOnce(String) -> AsyncSvnNotification + Send + Clone + 'static,
    {
        self.spawn_mutating_with_cancel(f, on_err, true);
    }

    fn spawn_mutating_with_cancel<F, E>(&self, f: F, on_err: E, cancellable: bool)
    where
        F: FnOnce() -> AsyncSvnNotification + Send + 'static,
        E: FnOnce(String) -> AsyncSvnNotification + Send + Clone + 'static,
    {
        let tx = self.tx.clone();
        let cancel = self.cancel.clone();
        let job: MutationJob = Box::new(move || {
            {
                let mut inner = cancel.lock();
                inner.pid = 0;
                inner.requested = false;
                inner.cancellable = cancellable;
            }
            CANCEL_STATE.with(|state| *state.borrow_mut() = Some(cancel.clone()));
            Self::execute(f, on_err, &tx);
            CANCEL_STATE.with(|state| *state.borrow_mut() = None);
            {
                let mut inner = cancel.lock();
                inner.pid = 0;
                inner.requested = false;
                inner.cancellable = false;
            }
        });
        match self.mutation_queue.send(job) {
            Ok(()) => {}
            // the mutation worker was never started (thread spawn failed
            // in `new`): run the job inline — still one-at-a-time in
            // issue order, just on the calling thread
            Err(crossbeam_channel::SendError(job)) => job(),
        }
    }

    // ----- async entry points -----

    /// Check whether cwd is a valid working copy (`svn info`) and return
    /// the parsed URL/branch/revision for display.
    pub fn check_info(&self) {
        let cwd = self.cwd.clone();
        self.spawn(
            move || {
                let result = Self::run_in(&cwd, &["info"]).map(|text| parser::parse_info(&text));
                AsyncSvnNotification::Info(result)
            },
            |e| AsyncSvnNotification::Info(Err(e)),
        );
    }

    /// Client version (`svn --version --quiet`) for the startup gate.
    pub fn version(&self) {
        let cwd = self.cwd.clone();
        self.spawn(
            move || {
                let result = Self::run_in(&cwd, &["--version", "--quiet"]);
                AsyncSvnNotification::Version(result)
            },
            |e| AsyncSvnNotification::Version(Err(e)),
        );
    }

    /// List the client's cached authentication credentials (`svn auth`,
    /// available since svn 1.9) so the app can tell which author is "me".
    ///
    /// Purely local (no network) and password-free: `--show-passwords` is
    /// not passed, so a keychain-backed cache is not unlocked. A missing
    /// `auth` subcommand (svn < 1.9) or an empty cache is not an error
    /// for the user — it just leaves the own/other distinction off.
    pub fn auth(&self) {
        let cwd = self.cwd.clone();
        self.spawn(
            move || {
                let result = Self::run_in(&cwd, &["auth"]).map(|text| parser::parse_auth(&text));
                AsyncSvnNotification::Auth(result)
            },
            |e| AsyncSvnNotification::Auth(Err(e)),
        );
    }

    /// Repository overview for the info popup (global `i` key): the local
    /// `svn info` plus the remote HEAD info (`svn info -r HEAD`) so the
    /// popup can show how far the working copy is behind. A HEAD failure
    /// (offline, auth, ...) is non-fatal — the head half comes back None.
    pub fn repo_info(&self) {
        let cwd = self.cwd.clone();
        self.spawn(
            move || {
                let result = Self::run_in(&cwd, &["info"]).map(|text| {
                    let local = parser::parse_info(&text);
                    let head = Self::run_in(&cwd, &["info", "-r", "HEAD"])
                        .map(|t| parser::parse_info(&t))
                        .ok();
                    Box::new((local, head))
                });
                AsyncSvnNotification::RepoInfo(result)
            },
            |e| AsyncSvnNotification::RepoInfo(Err(e)),
        );
    }

    pub fn status(&self) {
        let cwd = self.cwd.clone();
        let id = self.next_request_id();
        self.spawn(
            move || {
                let result = Self::run_in(&cwd, &["status", "--ignore-externals"])
                    .map(|text| parser::parse_status(&text, &cwd));
                AsyncSvnNotification::Status(id, result)
            },
            move |e| AsyncSvnNotification::Status(id, Err(e)),
        );
    }

    /// Remote status for the update preview (`u`).
    ///
    /// `svn status -u --xml` reports both local changes and incoming
    /// server changes without touching the working copy. `svn info -r
    /// HEAD` is best-effort: an offline/auth failure only loses the
    /// revision count, not the file list.
    pub fn remote_status(&self) {
        let cwd = self.cwd.clone();
        self.spawn(
            move || {
                let result = Self::run_in(&cwd, &["status", "-u", "--xml"]).map(|xml| {
                    let mut status = parser::parse_remote_status_xml(&xml);
                    status.head_revision = Self::run_in(&cwd, &["info", "-r", "HEAD"])
                        .ok()
                        .map(|text| parser::parse_info(&text).revision)
                        .filter(|rev| *rev > 0);
                    status
                });
                AsyncSvnNotification::RemoteStatus(result)
            },
            |e| AsyncSvnNotification::RemoteStatus(Err(e)),
        );
    }

    pub fn diff(&self, path: &str, req: Option<u64>) {
        let cwd = self.cwd.clone();
        let path = path.to_string();
        let err_path = path.clone();
        self.spawn(
            move || {
                // `svn diff` fails with E155010 for unversioned files; only
                // then fall back to the raw file content. An *empty*
                // successful diff is legitimate (the change was reverted
                // between the status fetch and now) — falling back would
                // show the whole file as added.
                //
                // NB: no peg suffix here — svn diff 1.14 rejects pegged
                // working-copy targets outright (E155010), while it treats
                // an unpegged `foo@bar` path literally just fine.
                // Parse on the worker: the UI thread only installs the
                // already-parsed result, so a huge modified file cannot
                // freeze redraws (one owned String per diff line).
                let result = match Self::run_in(&cwd, &["diff", "--", &path]) {
                    Ok(out) => Ok(parse_diff_content(&out)),
                    Err(e) if e.contains("E155010") => {
                        match Self::read_content_fallback(&cwd, &path) {
                            Ok(text) => Ok(parse_diff_content(&text)),
                            Err(e2) => Err(e2),
                        }
                    }
                    Err(e) => Err(e),
                };
                AsyncSvnNotification::Diff { path, req, result }
            },
            move |e| AsyncSvnNotification::Diff {
                path: err_path,
                req,
                result: Err(e),
            },
        );
    }

    fn read_content_fallback(cwd: &Path, path: &str) -> Result<String, String> {
        let full = cwd.join(path);
        match std::fs::metadata(&full) {
            // Never open a FIFO/socket/device here: read_to_string() would
            // block the worker forever waiting for a writer.
            Ok(m) if !m.is_file() => Ok("(not a regular file, content not shown)".to_string()),
            // a placeholder beats an empty result: the UI would otherwise
            // show a misleading "no textual diff" for a huge file
            Ok(m) if m.len() > 2_000_000 => {
                Ok(format!("(file too large to display: {} bytes)", m.len()))
            }
            Ok(_) => {
                // a read failure (non-UTF-8 binary, permissions, ...) must
                // not become an error notification: the user merely moved
                // the selection onto the file. Show a placeholder, like the
                // size-capped branch above.
                Ok(std::fs::read_to_string(&full)
                    .unwrap_or_else(|_| "(binary or unreadable file, content not shown)".into()))
            }
            // vanished between the status fetch and now: empty, not an error
            Err(_) => Ok(String::new()),
        }
    }

    pub fn log(&self, limit: usize) {
        let cwd = self.cwd.clone();
        let id = self.next_request_id();
        self.spawn(
            move || {
                // HEAD:0 so an empty (r0) repository yields no output instead
                // of an E160006 error
                let result = Self::run_in(
                    &cwd,
                    &["log", "-v", "-r", "HEAD:0", "-l", &limit.to_string()],
                )
                .map(|out| parser::parse_log(&out));
                AsyncSvnNotification::Log(id, result)
            },
            move |e| AsyncSvnNotification::Log(id, Err(e)),
        );
    }

    /// `svn log` restricted to a single file (its history), newest page
    /// first. Older pages are fetched by [`Svn::file_log_more`].
    pub fn file_log(&self, path: &str, limit: usize) {
        self.file_log_opts(path, limit, false);
    }

    /// File/directory history with an optional `--stop-on-copy`, so the
    /// list starts at the branch point instead of walking into the source
    /// branch's older revisions.
    pub fn file_log_opts(&self, path: &str, limit: usize, stop_on_copy: bool) {
        let cwd = self.cwd.clone();
        let path = path.to_string();
        let err_path = path.clone();
        self.spawn(
            move || {
                let pegged = Self::peg(&path);
                let limit = limit.to_string();
                let mut args = vec!["log", "-v", "-r", "HEAD:0", "-l", &limit];
                if stop_on_copy {
                    args.push("--stop-on-copy");
                }
                args.push("--");
                args.push(&pegged);
                let result = Self::run_in(&cwd, &args).map(|out| parser::parse_log(&out));
                AsyncSvnNotification::FileLog { path, result }
            },
            move |e| AsyncSvnNotification::FileLog {
                path: err_path,
                result: Err(e),
            },
        );
    }

    /// Older revisions of a single file's history (pagination for the
    /// file-history popup): everything below `before_rev`.
    pub fn file_log_more(&self, path: &str, before_rev: u64, limit: usize) {
        self.file_log_more_opts(path, before_rev, limit, false);
    }

    pub fn file_log_more_opts(
        &self,
        path: &str,
        before_rev: u64,
        limit: usize,
        stop_on_copy: bool,
    ) {
        let cwd = self.cwd.clone();
        let path = path.to_string();
        let err_path = path.clone();
        self.spawn(
            move || {
                let result = if before_rev <= 1 || limit == 0 {
                    Ok(Vec::new())
                } else {
                    let pegged = Self::peg(&path);
                    // Start at the already-loaded oldest revision (not
                    // before_rev - 1): with --stop-on-copy, a range that
                    // starts below a copy point no longer sees the copy and
                    // walks into the source history. Asking for limit + 1
                    // includes the boundary duplicate, which is filtered
                    // out below; an otherwise-empty page therefore means
                    // the real end of history.
                    let range = format!("{before_rev}:0");
                    let ask = limit.saturating_add(1).to_string();
                    let mut args = vec!["log", "-v", "-r", &range, "-l", &ask];
                    if stop_on_copy {
                        args.push("--stop-on-copy");
                    }
                    args.push("--");
                    args.push(&pegged);
                    Self::run_in(&cwd, &args).map(|out| {
                        let mut entries = parser::parse_log(&out);
                        entries.retain(|e| e.revision < before_rev);
                        entries.truncate(limit);
                        entries
                    })
                };
                AsyncSvnNotification::FileLogAppend {
                    path,
                    before_rev,
                    result,
                }
            },
            move |e| AsyncSvnNotification::FileLogAppend {
                path: err_path,
                before_rev,
                result: Err(e),
            },
        );
    }

    /// Search the full commit history with `svn log --search` (matches
    /// author, date, message and changed paths; glob syntax,
    /// case-insensitive; the option exists since svn 1.8).
    ///
    /// No `-l` limit is passed on purpose: combined with `--search`,
    /// `-l N` limits the number of revisions *scanned* (newest N), not
    /// the number of matches shown — a limit would silently reduce the
    /// search to recent history.
    pub fn log_search(&self, pattern: &str) -> u64 {
        let cwd = self.cwd.clone();
        let pattern = pattern.to_string();
        let err_pattern = pattern.clone();
        let id = self.next_request_id();
        self.spawn(
            move || {
                let result =
                    Self::run_in(&cwd, &["log", "-v", "-r", "HEAD:0", "--search", &pattern])
                        .map(|out| parser::parse_log(&out));
                AsyncSvnNotification::LogSearch { pattern, result }
            },
            move |e| AsyncSvnNotification::LogSearch {
                pattern: err_pattern,
                result: Err(e),
            },
        );
        id
    }

    /// Scan the latest `scan_limit` revisions of the current branch and
    /// return only the ones committed by `author`, plus the cursor for
    /// older history (`None` once the scan reached the start of history).
    ///
    /// The scan is bounded so pressing `m` in the log tab stays quick even
    /// on a huge repository; older matching commits are fetched separately
    /// by [`Svn::log_mine_more`].
    pub fn log_mine_recent(&self, author: &str, scan_limit: usize) -> u64 {
        let cwd = self.cwd.clone();
        let author = author.to_string();
        let id = self.next_request_id();
        self.spawn(
            move || {
                let limit = scan_limit.to_string();
                let result =
                    Self::run_in(&cwd, &["log", "-v", "-r", "HEAD:0", "-l", &limit]).map(|out| {
                        let raw = parser::parse_log(&out);
                        mine_recent_page(raw, &author, scan_limit)
                    });
                AsyncSvnNotification::LogMine { id, result }
            },
            move |e| AsyncSvnNotification::LogMine { id, result: Err(e) },
        );
        id
    }

    /// Fetch up to `limit` older commits by `author`, scanning below
    /// `before_rev`. Runs entirely on a background thread and scans in
    /// chunks until enough matching commits are collected or the branch
    /// history is exhausted.
    pub fn log_mine_more(&self, author: &str, before_rev: u64, limit: usize) -> u64 {
        let cwd = self.cwd.clone();
        let author = author.to_string();
        let id = self.next_request_id();
        self.spawn(
            move || {
                let result = mine_more_page(&cwd, &author, before_rev, limit);
                AsyncSvnNotification::LogMineAppend { id, result }
            },
            move |e| AsyncSvnNotification::LogMineAppend { id, result: Err(e) },
        );
        id
    }

    /// Fetch revisions older than `before_rev` (log tab pagination).
    pub fn log_more(&self, before_rev: u64, limit: usize) {
        let cwd = self.cwd.clone();
        self.spawn(
            move || {
                // saturating like range_diff: before_rev 0/1 both mean
                // "0:0" (no older revisions), not an underflow panic
                let range = format!("{}:0", before_rev.saturating_sub(1));
                let result =
                    Self::run_in(&cwd, &["log", "-v", "-r", &range, "-l", &limit.to_string()])
                        .map(|out| parser::parse_log(&out));
                AsyncSvnNotification::LogAppend { before_rev, result }
            },
            move |e| AsyncSvnNotification::LogAppend {
                before_rev,
                result: Err(e),
            },
        );
    }

    /// List the versioned files currently present in the working copy.
    /// Directory entries (trailing '/') are filtered out.
    ///
    /// `svn list .@HEAD` supplies the repository tree, but it is not the
    /// working copy: locally deleted files are still listed and locally
    /// added files are missing. Apply `svn status` on top (drop D/!, add
    /// A/R) and require the file to exist locally, so the finder only
    /// offers paths that can actually be opened.
    ///
    /// The `.@HEAD` peg is still used for the list itself: plain
    /// `svn list -R` lists the wc root at its BASE revision, which in a
    /// mixed-revision working copy (e.g. right after a commit, before
    /// update) can be stale or even empty.
    pub fn list_files(&self) {
        let cwd = self.cwd.clone();
        self.spawn(
            move || {
                let listed = Self::run_in(&cwd, &["list", "-R", ".@HEAD"]);
                let result = listed.map(|out| {
                    let mut removed_files: std::collections::HashSet<String> =
                        std::collections::HashSet::new();
                    let mut removed_dirs: std::collections::HashSet<String> =
                        std::collections::HashSet::new();
                    let mut added: Vec<String> = Vec::new();
                    if let Ok(status) = Self::run_in(&cwd, &["status", "--ignore-externals"]) {
                        for e in parser::parse_status(&status, &cwd) {
                            match e.status {
                                'D' | '!' if e.is_dir => {
                                    removed_dirs.insert(e.path);
                                }
                                'D' | '!' => {
                                    removed_files.insert(e.path);
                                }
                                'A' | 'R' if !e.is_dir => added.push(e.path),
                                _ => {}
                            }
                        }
                    }
                    let mut seen = std::collections::HashSet::new();
                    let mut files = Vec::new();
                    for f in out.lines() {
                        let f = f.trim_end_matches('\r');
                        #[cfg(windows)]
                        let f = f.replace('\\', "/");
                        #[cfg(not(windows))]
                        let f = f.to_string();
                        if f.is_empty() || f.ends_with('/') {
                            continue;
                        }
                        if removed_files.contains(f.as_str()) {
                            continue;
                        }
                        let mut ancestor = f.as_str();
                        let mut under_deleted_dir = false;
                        while let Some((parent, _)) = ancestor.rsplit_once('/') {
                            if removed_dirs.contains(parent) {
                                under_deleted_dir = true;
                                break;
                            }
                            ancestor = parent;
                        }
                        if under_deleted_dir {
                            continue;
                        }
                        // HEAD may contain paths that are not checked out
                        // (sparse/mixed-revision wc): the finder must only
                        // offer files that can be blamed/history'd locally.
                        if !cwd.join(&f).is_file() {
                            continue;
                        }
                        if seen.insert(f.clone()) {
                            files.push(f);
                        }
                    }
                    for f in added {
                        if cwd.join(&f).is_file() && seen.insert(f.clone()) {
                            files.push(f);
                        }
                    }
                    files
                });
                AsyncSvnNotification::ListFiles(result)
            },
            |e| AsyncSvnNotification::ListFiles(Err(e)),
        );
    }

    /// Diff of a single revision (`svn diff -c rev`). With `path` the diff
    /// is limited to that one file (file history popup). The empty peg
    /// suffix is required here: `svn diff -c` parses `foo@bar` as
    /// `path@peg`, unlike a plain working-copy `svn diff` (which rejects
    /// pegged wc targets and accepts the literal `@` suffix).
    /// Repository browser: list one directory at HEAD.
    ///
    /// Read-only by design: no checkout/switch/copy/delete/mkdir happens
    /// from this view. `^/` is caret notation resolved against the
    /// working copy.
    pub fn repo_list(&self, url: &str) {
        let cwd = self.cwd.clone();
        let url = url.to_string();
        let err_url = url.clone();
        self.spawn(
            move || {
                let result = Self::run_in(&cwd, &["list", &format!("{url}@HEAD")])
                    .map(|out| parser::parse_ls_entries(&out));
                AsyncSvnNotification::RepoList {
                    url: err_url,
                    result,
                }
            },
            |e| AsyncSvnNotification::RepoList {
                url: String::new(),
                result: Err(e),
            },
        );
    }

    /// Repository browser: file content at HEAD (read-only).
    pub fn repo_cat(&self, url: &str) {
        let cwd = self.cwd.clone();
        let url = url.to_string();
        let err_url = url.clone();
        self.spawn(
            move || {
                let result = (|| {
                    let bytes = Self::run_in_raw(&cwd, &["cat", &format!("{url}@HEAD")])?;
                    if bytes.len() as u64 > MAX_FILE_VIEW_BYTES {
                        return Err(format!(
                            "{url}: file is too large to display ({:.1} MiB)",
                            bytes.len() as f64 / (1024.0 * 1024.0)
                        ));
                    }
                    String::from_utf8(bytes)
                        .map_err(|_| format!("{url}: binary file — not displayed"))
                })();
                AsyncSvnNotification::RepoFile {
                    url: err_url,
                    result,
                }
            },
            |e| AsyncSvnNotification::RepoFile {
                url: String::new(),
                result: Err(e),
            },
        );
    }

    /// Repository browser: recent revisions of a URL (read-only).
    pub fn repo_log(&self, url: &str) {
        let cwd = self.cwd.clone();
        let url = url.to_string();
        let err_url = url.clone();
        self.spawn(
            move || {
                let result = Self::run_in(
                    &cwd,
                    &[
                        "log",
                        "-v",
                        "-r",
                        "HEAD:0",
                        "-l",
                        "50",
                        "--",
                        &format!("{url}@HEAD"),
                    ],
                );
                AsyncSvnNotification::RepoLog {
                    url: err_url,
                    result,
                }
            },
            |e| AsyncSvnNotification::RepoLog {
                url: String::new(),
                result: Err(e),
            },
        );
    }

    pub fn revision_diff(&self, revision: u64, path: Option<&str>, req: Option<u64>) {
        let cwd = self.cwd.clone();
        let path = path.map(str::to_string);
        self.spawn(
            move || {
                let rev = revision.to_string();
                let pegged;
                let args: Vec<&str> = match &path {
                    Some(p) => {
                        pegged = Self::peg(p);
                        vec!["diff", "-c", &rev, "--", &pegged]
                    }
                    None => vec!["diff", "-c", &rev],
                };
                let result = Self::run_in(&cwd, &args).map(|t| parse_diff_content(&t));
                AsyncSvnNotification::RevisionDiff {
                    revision,
                    req,
                    result,
                }
            },
            move |e| AsyncSvnNotification::RevisionDiff {
                revision,
                req,
                result: Err(e),
            },
        );
    }

    /// Diff of one revision limited to a repository-root-relative changed
    /// path from `svn log -v`. Resolving via `^/path@peg` works from a
    /// branch/subdirectory working copy; deleted paths use the revision
    /// just before deletion as their peg so svn can locate them.
    pub fn revision_diff_repo(&self, revision: u64, action: char, path: &str, req: Option<u64>) {
        let cwd = self.cwd.clone();
        let path = path.trim_start_matches('/').to_string();
        self.spawn(
            move || {
                let peg = if action == 'D' {
                    revision.saturating_sub(1).max(1)
                } else {
                    revision
                };
                let target = format!("^/{path}@{peg}");
                let rev = revision.to_string();
                let result = Self::run_in(&cwd, &["diff", "-c", &rev, "--", &target])
                    .map(|t| parse_diff_content(&t));
                AsyncSvnNotification::RevisionDiff {
                    revision,
                    req,
                    result,
                }
            },
            move |e| AsyncSvnNotification::RevisionDiff {
                revision,
                req,
                result: Err(e),
            },
        );
    }

    /// Combined diff of the revisions `from..=to` (`svn diff -r from-1:to`).
    pub fn range_diff(&self, from: u64, to: u64, req: Option<u64>) {
        let cwd = self.cwd.clone();
        self.spawn(
            move || {
                let range = format!("{}:{to}", from.saturating_sub(1));
                let result =
                    Self::run_in(&cwd, &["diff", "-r", &range]).map(|t| parse_diff_content(&t));
                AsyncSvnNotification::RangeDiff {
                    from,
                    to,
                    req,
                    result,
                }
            },
            move |e| AsyncSvnNotification::RangeDiff {
                from,
                to,
                req,
                result: Err(e),
            },
        );
    }

    pub fn blame(&self, path: &str) {
        let cwd = self.cwd.clone();
        let path = path.to_string();
        let err_path = path.clone();
        self.spawn(
            move || {
                // Raw bytes for the text output: the author field is
                // byte-truncated, and decoding first would shift the fixed
                // columns. `--xml` is queried in the same thread for exact
                // authors (names with spaces / CJK / >10 bytes survive only
                // there); its failure just keeps the text-side authors.
                let result = Self::run_in_raw(&cwd, &["blame", "--", &Self::peg(&path)]).map(|b| {
                    let mut lines = parser::parse_blame(&b);
                    if let Ok(xml) =
                        Self::run_in_raw(&cwd, &["blame", "--xml", "--", &Self::peg(&path)])
                    {
                        parser::merge_blame_authors(
                            &mut lines,
                            &parser::parse_blame_xml(&String::from_utf8_lossy(&xml)),
                        );
                    }
                    lines
                });
                AsyncSvnNotification::Blame { path, result }
            },
            move |e| AsyncSvnNotification::Blame {
                path: err_path,
                result: Err(e),
            },
        );
    }

    pub fn add(&self, paths: &[String]) {
        let cwd = self.cwd.clone();
        let paths = paths.to_vec();
        self.spawn_mutating(
            move || {
                // `--parents`: the tree can expand an unversioned directory
                // and stage a single file inside it, so the file's missing
                // ancestors must be scheduled in the same command (svn
                // refuses to add a child whose parent is not versioned).
                let result = if paths.len() > TARGETS_THRESHOLD {
                    Self::run_with_targets(&cwd, &["add", "--parents"], &paths)
                } else {
                    let mut args: Vec<String> = vec!["add".into(), "--parents".into(), "--".into()];
                    args.extend(paths.iter().map(|p| Self::peg(p)));
                    let arg_refs: Vec<&str> = args.iter().map(String::as_str).collect();
                    Self::run_in(&cwd, &arg_refs)
                }
                .map(|_| paths.clone());
                AsyncSvnNotification::Add(result)
            },
            |e| AsyncSvnNotification::Add(Err(e)),
        );
    }

    /// Schedule deletion of versioned paths that are gone from disk (`!`
    /// in status), so they can be committed. `svn rm` accepts missing
    /// files and directories (a directory's children are scheduled with
    /// it), and it also just unschedules a file that was added and then
    /// deleted again. Without this step `svn commit` silently skips the
    /// missing paths, so the deletion would never be recorded.
    pub fn remove(&self, paths: &[String]) {
        let cwd = self.cwd.clone();
        let paths = paths.to_vec();
        self.spawn_mutating(
            move || {
                let mut args: Vec<String> = vec!["rm".into(), "--".into()];
                args.extend(paths.iter().map(|p| Self::peg(p)));
                let arg_refs: Vec<&str> = args.iter().map(String::as_str).collect();
                let result = Self::run_in(&cwd, &arg_refs).map(|_| paths.clone());
                AsyncSvnNotification::Remove(result)
            },
            |e| AsyncSvnNotification::Remove(Err(e)),
        );
    }

    pub fn revert(&self, paths: &[String]) {
        self.revert_targets(paths, &[]);
    }

    /// Revert `paths`; only the subset listed in `recursive` is reverted
    /// with `-R` (scheduled add/delete/replace and missing directories).
    /// Everything else uses `--depth empty`, so reverting a directory's own
    /// property change does not discard modifications to unselected or
    /// `.svnignore`-hidden children.
    pub fn revert_targets(&self, paths: &[String], recursive: &[String]) {
        let cwd = self.cwd.clone();
        let paths = paths.to_vec();
        let recursive = recursive.to_vec();
        self.spawn_mutating(
            move || {
                let rec_set: std::collections::HashSet<&str> =
                    recursive.iter().map(String::as_str).collect();
                let covered = |p: &str| {
                    let mut cur = p;
                    while let Some((parent, _)) = cur.rsplit_once('/') {
                        if rec_set.contains(parent) {
                            return true;
                        }
                        cur = parent;
                    }
                    false
                };
                let rec_paths: Vec<String> = paths
                    .iter()
                    .filter(|p| rec_set.contains(p.as_str()))
                    .cloned()
                    .collect();
                let flat_paths: Vec<String> = paths
                    .iter()
                    .filter(|p| !rec_set.contains(p.as_str()) && !covered(p))
                    .cloned()
                    .collect();

                let run_group = |base: &[&str], group: &[String]| -> Result<(), String> {
                    if group.is_empty() {
                        return Ok(());
                    }
                    let out = if group.len() > TARGETS_THRESHOLD {
                        Self::run_with_targets(&cwd, base, group)
                    } else {
                        let mut args: Vec<String> = base.iter().map(|s| (*s).to_string()).collect();
                        args.push("--".into());
                        args.extend(group.iter().map(|p| Self::peg(p)));
                        let arg_refs: Vec<&str> = args.iter().map(String::as_str).collect();
                        Self::run_in(&cwd, &arg_refs)
                    };
                    out.map(|_| ())
                };

                let result = run_group(&["revert", "-R"], &rec_paths)
                    .and_then(|_| run_group(&["revert", "--depth", "empty"], &flat_paths))
                    .map(|_| paths.clone());
                AsyncSvnNotification::Revert(result)
            },
            |e| AsyncSvnNotification::Revert(Err(e)),
        );
    }

    /// Read-only conflict details for a path (`x` on a conflicted entry).
    ///
    /// svnui does not resolve conflicts. `svn info` prints the conflict
    /// type/description and source revisions; the parser turns them into a
    /// displayable summary the user can act on in their editor/merge tool.
    pub fn conflict_details(&self, path: &str) {
        let cwd = self.cwd.clone();
        let path = path.to_string();
        let err_path = path.clone();
        self.spawn(
            move || {
                let result = Self::run_in(&cwd, &["info", "--", &Self::peg(&path)])
                    .map(|text| parser::parse_conflict_details(&text, &path));
                AsyncSvnNotification::ConflictDetails {
                    path: err_path,
                    result,
                }
            },
            |e| AsyncSvnNotification::ConflictDetails {
                path: String::new(),
                result: Err(e),
            },
        );
    }

    pub fn update(&self) {
        let cwd = self.cwd.clone();
        self.spawn_mutating_cancellable(
            move || {
                let result = Self::run_in(&cwd, &["update"]);
                AsyncSvnNotification::Update(result)
            },
            |e| AsyncSvnNotification::Update(Err(e)),
        );
    }

    /// `svn cleanup`: remove the write locks an interrupted operation left
    /// behind (svn's E155004/E155037 recovery path).
    ///
    /// `root` is the working-copy root (`svn info`'s "Working Copy Root
    /// Path"), so the repair covers the whole working copy even when the
    /// app was started in a subdirectory — a stale lock in a sibling
    /// subtree is exactly what the user is trying to clear. Without a root
    /// (info not loaded yet) it falls back to the app's directory, like
    /// every other command.
    ///
    /// Deliberately no `--remove-unversioned` / `--remove-ignored` /
    /// `--vacuum-pristines`: those delete files and pristines, while the
    /// repair the app needs is lock removal only. It is a mutation, so it
    /// runs on the mutation worker and can never interleave with svnui's own
    /// add/commit/update (svn warns that cleaning while another client
    /// writes can corrupt the working copy).
    pub fn cleanup(&self, root: Option<&str>) {
        let cwd = self.cwd.clone();
        // an empty root (old svn without "Working Copy Root Path") means
        // "no target", not "target the empty path"
        let root = root.filter(|r| !r.is_empty()).map(str::to_string);
        self.spawn_mutating_cancellable(
            move || {
                // no output on success (verified on svn 1.14.5), so the
                // notification carries no text; the peg keeps a root path
                // whose trailing `@`-suffix looks like a revision intact
                let result = match &root {
                    Some(root) => Self::run_in(&cwd, &["cleanup", "--", &Self::peg(root)]),
                    None => Self::run_in(&cwd, &["cleanup"]),
                }
                .map(|_| ());
                AsyncSvnNotification::Cleanup(result)
            },
            |e| AsyncSvnNotification::Cleanup(Err(e)),
        );
    }

    /// Whole content of one file for the diff view's `f` (`svn cat` for a
    /// revision, the file on disk for the working copy — `svn cat` on a
    /// working-copy path returns the pristine BASE version, not the local
    /// edits). Parsed on the worker thread; binary and oversized files are
    /// refused with a message instead of flooding the view.
    pub fn file_content(&self, path: &str, revision: Option<u64>) {
        let cwd = self.cwd.clone();
        let path = path.to_string();
        let err_path = path.clone();
        self.spawn(
            move || {
                let result = (|| {
                    let bytes = match revision {
                        Some(rev) => Self::run_in_raw(
                            &cwd,
                            &["cat", "-r", &rev.to_string(), "--", &Self::peg(&path)],
                        )?,
                        None => {
                            let full = cwd.join(&path);
                            let meta =
                                std::fs::metadata(&full).map_err(|e| format!("{path}: {e}"))?;
                            if meta.len() > MAX_FILE_VIEW_BYTES {
                                return Err(too_large(&path, meta.len()));
                            }
                            std::fs::read(&full).map_err(|e| format!("{path}: {e}"))?
                        }
                    };
                    if bytes.len() as u64 > MAX_FILE_VIEW_BYTES {
                        return Err(too_large(&path, bytes.len() as u64));
                    }
                    if bytes.contains(&0) {
                        return Err(format!("{path}: binary file — not displayed"));
                    }
                    let text = String::from_utf8_lossy(&bytes);
                    let parsed = parser::parse_file_content(&text);
                    Ok(PreparedDiff {
                        empty_reason: parsed.lines.is_empty().then(|| "Empty file".to_string()),
                        parsed,
                    })
                })();
                AsyncSvnNotification::FileContent {
                    path,
                    revision,
                    result,
                }
            },
            move |e| AsyncSvnNotification::FileContent {
                path: err_path,
                revision,
                result: Err(e),
            },
        );
    }

    pub fn update_to_revision(&self, revision: u64) {
        let cwd = self.cwd.clone();
        self.spawn_mutating_cancellable(
            move || {
                let result = Self::run_in(&cwd, &["update", "-r", &revision.to_string()]);
                AsyncSvnNotification::UpdateToRevision(result)
            },
            |e| AsyncSvnNotification::UpdateToRevision(Err(e)),
        );
    }

    /// Switch targets for the switch popup (`s` on the status tab).
    ///
    /// `^/` is caret notation for the repository root: svn resolves it
    /// against the working copy, so this works from any wc subdirectory
    /// and on any checkout (trunk, branch, tag). `^/trunk` and the
    /// directories under `^/branches` and `^/tags` are the targets a
    /// working copy can be switched to; a repository without those
    /// directories simply yields a shorter list (the popup keeps its
    /// free-form target input).
    pub fn switch_targets(&self) {
        let cwd = self.cwd.clone();
        self.spawn(
            move || {
                let result = Self::run_in(&cwd, &["list", "^/"]).map(|root| {
                    let top = parser::parse_ls_dirs(&root);
                    let mut targets = Vec::new();
                    if top.iter().any(|n| n == "trunk") {
                        targets.push("^/trunk".to_string());
                    }
                    for group in ["branches", "tags"] {
                        if !top.iter().any(|n| n == group) {
                            continue;
                        }
                        // a missing subdirectory (or one svn cannot list)
                        // must not sink the whole list: keep what we have
                        let sub = Self::run_in(&cwd, &["list", &format!("^/{group}")]);
                        if let Ok(out) = sub {
                            targets.extend(
                                parser::parse_ls_dirs(&out)
                                    .iter()
                                    .map(|name| format!("^/{group}/{name}")),
                            );
                        }
                    }
                    targets
                });
                AsyncSvnNotification::SwitchTargets(result)
            },
            |e| AsyncSvnNotification::SwitchTargets(Err(e)),
        );
    }

    /// `svn switch <target>`: relocate the working copy to another
    /// branch/tag. Local modifications are kept; conflicts are postponed
    /// explicitly (`--accept postpone` is svn's non-interactive default,
    /// spelled out so the behaviour is documented and never blocks on a
    /// prompt). The target must share ancestry with the working copy
    /// (svn reports E195012 otherwise) — the app only offers siblings of
    /// the current URL, and a free-form target that is unrelated fails
    /// with that message in the error popup.
    pub fn switch(&self, target: &str) {
        let cwd = self.cwd.clone();
        let target = target.to_string();
        self.spawn_mutating_cancellable(
            move || {
                let result = Self::run_in(&cwd, &["switch", "--accept", "postpone", "--", &target])
                    .map(|_| target.clone());
                AsyncSvnNotification::Switch(result)
            },
            |e| AsyncSvnNotification::Switch(Err(e)),
        );
    }

    /// Re-read `svn info` without the startup failure path (see
    /// `AsyncSvnNotification::RefreshInfo`).
    pub fn refresh_info(&self) {
        let cwd = self.cwd.clone();
        self.spawn(
            move || {
                let result = Self::run_in(&cwd, &["info"]).map(|text| parser::parse_info(&text));
                AsyncSvnNotification::RefreshInfo(result)
            },
            |e| AsyncSvnNotification::RefreshInfo(Err(e)),
        );
    }

    /// `svn diff` over the whole working copy (for saving as a patch file).
    /// An empty result means there are no local (versioned) changes. Raw
    /// bytes keep non-UTF-8 content intact for `svn patch` later.
    pub fn create_patch(&self) {
        let cwd = self.cwd.clone();
        self.spawn(
            move || {
                let result = Self::run_in_raw(&cwd, &["diff"]);
                AsyncSvnNotification::CreatePatch(result)
            },
            |e| AsyncSvnNotification::CreatePatch(Err(e)),
        );
    }

    /// Apply a patch file to the working copy (`svn patch`, svn ≥ 1.7
    /// handles adds/deletes/moves in the patch).
    pub fn apply_patch(&self, patch: &Path) {
        let cwd = self.cwd.clone();
        let patch = patch.to_string_lossy().into_owned();
        self.spawn_mutating(
            move || {
                // The patch path gets the same treatment as wc targets:
                // without an empty peg, a path whose final `@`-suffix
                // parses as a revision (e.g. `fix@HEAD.patch`) is
                // misparsed as `path@REV` and fails with E200009.
                // Verified on svn 1.14.5: `svn patch` accepts both `--`
                // and a trailing empty peg on the patch file argument.
                let result = Self::run_in(&cwd, &["patch", "--", &Self::peg(&patch)]);
                AsyncSvnNotification::ApplyPatch(result)
            },
            |e| AsyncSvnNotification::ApplyPatch(Err(e)),
        );
    }

    pub fn commit(&self, message: &str, paths: &[String], depth_empty: bool) {
        let cwd = self.cwd.clone();
        let message = message.to_string();
        let paths = paths.to_vec();
        self.spawn_mutating(
            move || {
                // Explicit file targets are committed exactly as listed (the
                // obsolete -N/--non-recursive flag is deliberately not used: it
                // is a no-op for file targets and may disappear in future svn).
                // `depth_empty` adds `--depth empty`, which keeps *directory*
                // targets from recursing: only the directory's own prop/deletion
                // changes are committed, leaving unstaged descendants in the
                // working copy. File targets are unaffected by the depth
                // (verified on svn 1.14.5 with mixed `dir@ file@` targets).
                let mut args: Vec<String> = vec!["commit".into()];
                if depth_empty {
                    args.push("--depth".into());
                    args.push("empty".into());
                }
                // The message is UTF-8; say so explicitly, otherwise svn
                // interprets -m in the "native" encoding, which is ASCII under
                // the LC_ALL=C forced by run_in, and non-ASCII messages are
                // rejected with E000022 ("Can't convert string ... to 'UTF-8'").
                // `--force-log` keeps short path-like messages ("docs",
                // "src/main.rs") from being rejected as E205005 — the same
                // edge case agent.md documents; it only drops that client-side
                // safety gate, so it is safe for every message.
                args.push("--encoding".into());
                args.push("UTF-8".into());
                args.push("--force-log".into());
                args.push("-m".into());
                args.push(message);
                let result = if paths.len() > TARGETS_THRESHOLD {
                    let arg_refs: Vec<&str> = args.iter().map(String::as_str).collect();
                    Self::run_with_targets(&cwd, &arg_refs, &paths)
                } else {
                    args.push("--".into());
                    args.extend(paths.iter().map(|p| Self::peg(p)));
                    let arg_refs: Vec<&str> = args.iter().map(String::as_str).collect();
                    Self::run_in(&cwd, &arg_refs)
                };
                AsyncSvnNotification::Commit(result)
            },
            |e| AsyncSvnNotification::Commit(Err(e)),
        );
    }

    // ----- static helpers used by worker threads -----

    /// Suffix a working-copy path with an empty peg revision ("@"), so
    /// paths containing '@' (e.g. systemd's `foo@.service` unit
    /// templates) are not misparsed as `path@REV`. `--` does NOT protect
    /// against this: peg parsing applies to every target argument.
    fn peg(path: &str) -> String {
        format!("{path}@")
    }

    /// Above this many targets, pass paths through `--targets` instead of
    /// argv: 100k paths can exceed the OS argument-size limit (ARG_MAX),
    /// making stage-all commits/adds fail with E2BIG on large working
    /// copies. Each line still gets the empty peg suffix, just like argv.
    fn run_with_targets(
        cwd: &Path,
        base_args: &[&str],
        paths: &[String],
    ) -> Result<String, String> {
        static TARGETS_SEQ: AtomicU64 = AtomicU64::new(0);
        let seq = TARGETS_SEQ.fetch_add(1, Ordering::Relaxed);
        let file =
            std::env::temp_dir().join(format!("svnui-targets-{}-{seq}.txt", std::process::id()));
        let mut body = String::new();
        for p in paths {
            body.push_str(&Self::peg(p));
            body.push('\n');
        }
        std::fs::write(&file, body)
            .map_err(|e| format!("cannot write target list {}: {e}", file.display()))?;
        let mut args: Vec<String> = base_args.iter().map(|s| (*s).to_string()).collect();
        args.push("--targets".into());
        args.push(file.to_string_lossy().into_owned());
        let arg_refs: Vec<&str> = args.iter().map(String::as_str).collect();
        let result = Self::run_in(cwd, &arg_refs);
        let _ = std::fs::remove_file(&file);
        result
    }

    /// Ask the running mutation's svn process to stop.
    ///
    /// Uses an external `kill`/`taskkill` instead of unsafe libc code. Only
    /// the current mutation worker's command is tracked; read-only
    /// operations keep running. Returns false when nothing is running (for
    /// example a queued but not-yet-started job).
    pub fn cancel(&self) -> bool {
        let mut inner = self.cancel.lock();
        if !inner.cancellable || inner.pid == 0 {
            return false;
        }
        inner.requested = true;
        let pid = inner.pid.to_string();
        // Keep the lock until the signal is sent: the mutation worker must
        // not be able to replace the PID with a non-cancellable job's
        // process in between.
        #[cfg(unix)]
        {
            let _ = Command::new("kill")
                .arg("-TERM")
                .arg(&pid)
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .status();
        }
        #[cfg(windows)]
        {
            let _ = Command::new("taskkill")
                .args(["/PID", &pid, "/T", "/F"])
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .status();
        }
        true
    }

    fn run_in(cwd: &Path, args: &[&str]) -> Result<String, String> {
        Self::run_in_raw(cwd, args).map(|b| String::from_utf8_lossy(&b).into_owned())
    }

    /// Same as [`run_in`] but returns the raw stdout bytes. `svn blame`
    /// needs this: its author field is byte-truncated and can cut a
    /// multi-byte UTF-8 char in half — decoding the whole output first
    /// would inflate the line with U+FFFD and shift the fixed columns.
    fn run_in_raw(cwd: &Path, args: &[&str]) -> Result<Vec<u8>, String> {
        let started = Instant::now();
        let op = args.first().copied().unwrap_or("?");
        let mut command = Command::new("svn");
        command
            .arg("--non-interactive")
            // Keep svn's messages English (the parsers match "Changed
            // paths:", "Index:", the status columns, ...) without forcing
            // the C *encoding*: LC_ALL=C would make ASCII the native
            // encoding, escaping non-ASCII log output as {U+XXXX} and
            // rejecting non-ASCII -m messages. LC_MESSAGES only selects
            // the gettext catalog; the codeset still follows the user's
            // locale (LC_CTYPE/LANG). Drop any inherited LC_ALL, which
            // would override LC_MESSAGES.
            .env_remove("LC_ALL")
            .env("LC_MESSAGES", "C")
            .args(args)
            .current_dir(cwd);
        let cancel_state = CANCEL_STATE.with(|state| state.borrow().clone());
        let out = if let Some(state) = &cancel_state {
            let spawned = {
                let mut inner = state.lock();
                if inner.requested {
                    return Err("operation cancelled".to_string());
                }
                command
                    .stdout(Stdio::piped())
                    .stderr(Stdio::piped())
                    .spawn()
                    .inspect(|child| {
                        inner.pid = child.id();
                    })
            };
            match spawned {
                Ok(child) => {
                    let result = child.wait_with_output();
                    state.lock().pid = 0;
                    result
                }
                Err(e) => Err(e),
            }
        } else {
            command.output()
        };
        let ms = started.elapsed().as_millis();
        if cancel_state
            .as_ref()
            .is_some_and(|state| state.lock().requested)
        {
            crate::diag::log_line(&format!("svn {op} cancelled {ms}ms cwd={}", cwd.display()));
            return Err("operation cancelled".to_string());
        }
        match out {
            Ok(out) if out.status.success() => {
                crate::diag::log_line(&format!("svn {op} ok {ms}ms cwd={}", cwd.display()));
                Ok(out.stdout)
            }
            Ok(out) => {
                let err = String::from_utf8_lossy(&out.stderr);
                let err = err.trim().to_string();
                crate::diag::log_line(&format!(
                    "svn {op} err {ms}ms cwd={}: {}",
                    cwd.display(),
                    err.lines().next().unwrap_or("")
                ));
                Err(err)
            }
            Err(e) => {
                crate::diag::log_line(&format!(
                    "svn {op} spawn-failed {ms}ms cwd={}: {e}",
                    cwd.display()
                ));
                Err(format!("failed to run svn: {e}"))
            }
        }
    }
}

/// Revisions scanned per background chunk while collecting older commits
/// by one author. Chunking avoids spawning one process per tiny range while
/// still bounding each `svn log` invocation.
const MINE_LOG_SCAN_BATCH: usize = 200;

/// Build the first author-filtered page from a bounded recent-history scan.
fn mine_recent_page(raw: Vec<LogEntry>, author: &str, scan_limit: usize) -> LogPage {
    let scanned = raw.len();
    let oldest = raw.last().map(|e| e.revision);
    // A short page means the scan reached r1; an exactly-full page only
    // has older history when its oldest revision is above 1.
    let next_before = if scanned < scan_limit {
        None
    } else {
        oldest.filter(|rev| *rev > 1)
    };
    let entries = raw.into_iter().filter(|e| e.author == author).collect();
    LogPage {
        entries,
        next_before,
    }
}

/// Collect up to `limit` older commits by `author` below `before_rev`.
/// Scans revisions in chunks until enough matches are found or history ends.
fn mine_more_page(
    cwd: &Path,
    author: &str,
    before_rev: u64,
    limit: usize,
) -> Result<LogPage, String> {
    if limit == 0 || before_rev <= 1 {
        return Ok(LogPage {
            entries: Vec::new(),
            next_before: None,
        });
    }

    let mut entries: Vec<LogEntry> = Vec::new();
    let mut cursor = before_rev;
    let batch = MINE_LOG_SCAN_BATCH.to_string();

    while entries.len() < limit && cursor > 1 {
        let range = format!("{}:0", cursor.saturating_sub(1));
        let out = match Svn::run_in(cwd, &["log", "-v", "-r", &range, "-l", &batch]) {
            Ok(out) => out,
            // A working copy rooted at a subdirectory hits E195012 at the
            // start of its path history: the same normal endpoint the plain
            // log pagination treats as exhaustion, not an error.
            Err(e) if e.contains("E195012") => {
                return Ok(LogPage {
                    entries,
                    next_before: None,
                });
            }
            Err(e) => return Err(e),
        };
        let raw = parser::parse_log(&out);
        let scanned = raw.len();
        let Some(oldest) = raw.last().map(|e| e.revision) else {
            break;
        };
        let batch_exhausted = scanned < MINE_LOG_SCAN_BATCH || oldest <= 1;
        let hits: Vec<LogEntry> = raw.into_iter().filter(|e| e.author == author).collect();
        let remaining = limit - entries.len();

        if hits.len() > remaining {
            // More matching commits in this chunk than the page wants; keep
            // the newest `remaining` and continue just below the last one.
            // Any leftover matches older than it will be returned next time.
            entries.extend(hits.into_iter().take(remaining));
            let last_rev = entries.last().map(|e| e.revision).unwrap_or(1);
            return Ok(LogPage {
                entries,
                next_before: (last_rev > 1).then_some(last_rev),
            });
        }

        entries.extend(hits);
        if entries.len() == limit {
            // All matches in this chunk were consumed. Continue below the
            // whole chunk, not below the last match, so non-matching
            // revisions already scanned are not fetched again.
            let next_before = (!batch_exhausted).then_some(oldest);
            return Ok(LogPage {
                entries,
                next_before,
            });
        }
        if batch_exhausted {
            break;
        }
        cursor = oldest;
    }

    Ok(LogPage {
        entries,
        next_before: None,
    })
}

/// Cap for the whole-file view: past this the file is refused with a
/// message instead of being loaded into the UI.
const MAX_FILE_VIEW_BYTES: u64 = 8 * 1024 * 1024;

fn too_large(path: &str, bytes: u64) -> String {
    format!(
        "{path}: file is too large to display ({:.1} MiB)",
        bytes as f64 / (1024.0 * 1024.0)
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::{self, TestRepo};
    use crossbeam_channel::unbounded;
    use std::time::Duration;

    fn recv<T>(rx: &crossbeam_channel::Receiver<T>) -> T {
        rx.recv_timeout(Duration::from_secs(15))
            .expect("timed out waiting for async svn result")
    }

    /// Render a parsed diff back to text for assertions on the raw
    /// content: content lines regain their +/-/space marker (the parser
    /// stores the marker as `kind`, not in `content`), so tests can still
    /// assert on diff direction, not just on bare text.
    fn diff_text(p: &PreparedDiff) -> String {
        p.parsed
            .lines
            .iter()
            .map(|l| match l.kind {
                crate::svn::models::DiffLineKind::Added => format!("+{}", l.content),
                crate::svn::models::DiffLineKind::Removed => format!("-{}", l.content),
                crate::svn::models::DiffLineKind::Context => format!(" {}", l.content),
                _ => l.content.clone(),
            })
            .collect()
    }

    #[test]
    fn info_ok_and_err() {
        let Some(repo) = TestRepo::new() else { return };
        let (tx, rx) = unbounded();
        let c = Svn::new(repo.wc.clone(), tx);
        c.check_info();
        match recv(&rx) {
            AsyncSvnNotification::Info(Ok(info)) => {
                assert!(info.url.contains("file://"), "{info:?}");
                // NB: the wc *root dir* revision stays at its BASE value in
                // a mixed-revision working copy, so no assertion on it here
            }
            other => panic!("unexpected: {other:?}"),
        }

        // not a working copy
        let dir = std::env::temp_dir().join(format!("svnui-nonwc-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let (tx2, rx2) = unbounded();
        let c2 = Svn::new(dir.clone(), tx2);
        c2.check_info();
        assert!(matches!(recv(&rx2), AsyncSvnNotification::Info(Err(_))));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn repo_info_returns_local_and_head() {
        let Some(repo) = TestRepo::new() else { return };
        let (tx, rx) = unbounded();
        let c = Svn::new(repo.wc.clone(), tx);
        c.repo_info();
        match recv(&rx) {
            AsyncSvnNotification::RepoInfo(Ok(pair)) => {
                let (local, head) = *pair;
                assert!(local.url.contains("file://"), "{local:?}");
                // a local file:// repo answers the HEAD query
                let head = head.expect("head info for file:// repo");
                assert!(head.revision >= local.revision, "{local:?} {head:?}");
            }
            other => panic!("unexpected: {other:?}"),
        }
    }

    #[test]
    fn cancel_is_a_noop_when_nothing_is_running() {
        let Some(repo) = TestRepo::new() else { return };
        let (tx, _rx) = unbounded();
        let c = Svn::new(repo.wc.clone(), tx);
        assert!(!c.cancel());
    }

    #[test]
    fn cancel_refuses_a_non_cancellable_job() {
        let (tx, _rx) = unbounded();
        let c = Svn::new(PathBuf::from("."), tx);
        {
            let mut inner = c.cancel.lock();
            inner.pid = u32::MAX; // nonexistent: must not be signalled
            inner.cancellable = false;
        }
        assert!(!c.cancel());
        {
            let mut inner = c.cancel.lock();
            inner.pid = 0;
            inner.cancellable = true;
        }
        assert!(!c.cancel());
    }

    #[test]
    fn file_log_stop_on_copy_starts_at_the_branch_point() {
        let Some(repo) = TestRepo::new() else { return };
        repo.svn(&["mkdir", "^/branches", "-m", "mkdir branches"]);
        repo.svn(&["cp", "^/src", "^/branches/src", "-m", "branch src"]);
        repo.svn(&["up"]);
        let (tx, rx) = unbounded();
        let c = Svn::new(repo.wc.clone(), tx);
        let revs = |path: &str, stop: bool| {
            c.file_log_opts(path, 10, stop);
            match recv(&rx) {
                AsyncSvnNotification::FileLog { result, .. } => result
                    .expect("log")
                    .iter()
                    .map(|e| e.revision)
                    .collect::<Vec<_>>(),
                other => panic!("unexpected: {other:?}"),
            }
        };
        // without stop-on-copy the history follows the copy into the source
        let full = revs("branches/src/main.rs", false);
        assert!(full.len() >= 2, "{full:?}");
        // with --stop-on-copy it starts at the branch commit
        let stopped = revs("branches/src/main.rs", true);
        assert_eq!(stopped, vec![*full.first().expect("newest revision")]);
    }

    #[test]
    fn repo_browser_reads_list_cat_and_log() {
        let Some(repo) = TestRepo::new() else { return };
        let (tx, rx) = unbounded();
        let c = Svn::new(repo.wc.clone(), tx);

        c.repo_list("^/");
        match recv(&rx) {
            AsyncSvnNotification::RepoList { url, result } => {
                assert_eq!(url, "^/");
                let entries = result.expect("list");
                let dirs: Vec<&str> = entries
                    .iter()
                    .filter(|(_, is_dir)| *is_dir)
                    .map(|(n, _)| n.as_str())
                    .collect();
                assert!(dirs.contains(&"src"), "{entries:?}");
                assert!(dirs.contains(&"docs"), "{entries:?}");
                assert!(entries.iter().any(|(n, d)| n == "Cargo.toml" && !*d));
            }
            other => panic!("unexpected: {other:?}"),
        }

        c.repo_cat("^/Cargo.toml");
        match recv(&rx) {
            AsyncSvnNotification::RepoFile { url, result } => {
                assert_eq!(url, "^/Cargo.toml");
                assert!(result.expect("cat").contains("version = 1"));
            }
            other => panic!("unexpected: {other:?}"),
        }

        c.repo_log("^/");
        match recv(&rx) {
            AsyncSvnNotification::RepoLog { url, result } => {
                assert_eq!(url, "^/");
                assert!(result.expect("log").contains("initial commit"));
            }
            other => panic!("unexpected: {other:?}"),
        }
    }

    #[test]
    fn remote_status_reports_incoming_and_local_changes() {
        let Some(repo) = TestRepo::new() else { return };
        // remote-only change (the working copy stays behind)
        repo.svn(&["mkdir", "^/newdir", "-m", "add remote dir"]);
        // local-only change
        test_support::write_file(&repo.wc.join("Cargo.toml"), "version = 3\n");
        let (tx, rx) = unbounded();
        Svn::new(repo.wc.clone(), tx).remote_status();
        match recv(&rx) {
            AsyncSvnNotification::RemoteStatus(Ok(status)) => {
                let paths: Vec<&str> = status.incoming().map(|e| e.path.as_str()).collect();
                assert!(paths.contains(&"newdir"), "{paths:?}");
                let local: Vec<&str> = status.local().map(|e| e.path.as_str()).collect();
                assert!(local.contains(&"Cargo.toml"), "{local:?}");
                assert!(status.head_revision.unwrap_or(0) >= 2, "{status:?}");
            }
            other => panic!("unexpected: {other:?}"),
        }
    }

    #[test]
    fn status_lists_changes() {
        let Some(repo) = TestRepo::new() else { return };
        test_support::write_file(&repo.wc.join("new.txt"), "new\n");
        test_support::write_file(&repo.wc.join("Cargo.toml"), "version = 2\n");
        let (tx, rx) = unbounded();
        Svn::new(repo.wc.clone(), tx).status();
        match recv(&rx) {
            AsyncSvnNotification::Status(_, Ok(entries)) => {
                let paths: Vec<&str> = entries.iter().map(|e| e.path.as_str()).collect();
                assert!(paths.contains(&"new.txt"), "{paths:?}");
                assert!(paths.contains(&"Cargo.toml"));
                let new = entries.iter().find(|e| e.path == "new.txt").unwrap();
                assert_eq!(new.status, '?');
                let cargo = entries.iter().find(|e| e.path == "Cargo.toml").unwrap();
                assert_eq!(cargo.status, 'M');
            }
            other => panic!("unexpected: {other:?}"),
        }
    }

    #[test]
    fn diff_modified_and_unversioned() {
        let Some(repo) = TestRepo::new() else { return };
        test_support::write_file(&repo.wc.join("Cargo.toml"), "version = 3\n");
        test_support::write_file(&repo.wc.join("untracked.txt"), "raw content\n");
        let (tx, rx) = unbounded();
        let c = Svn::new(repo.wc.clone(), tx);
        c.diff("Cargo.toml", Some(7));
        match recv(&rx) {
            AsyncSvnNotification::Diff { path, req, result } => {
                assert_eq!(path, "Cargo.toml");
                // the fullscreen-request token is echoed back
                assert_eq!(req, Some(7));
                let content = diff_text(&result.unwrap());
                assert!(content.contains("Index: Cargo.toml"));
                assert!(content.contains("version = 3"));
            }
            other => panic!("unexpected: {other:?}"),
        }
        c.diff("untracked.txt", None);
        match recv(&rx) {
            AsyncSvnNotification::Diff { path, req, result } => {
                assert_eq!(path, "untracked.txt");
                assert_eq!(req, None);
                // fallback reads file content (rendered as all-added lines)
                assert_eq!(diff_text(&result.unwrap()).trim(), "+raw content");
            }
            other => panic!("unexpected: {other:?}"),
        }
    }

    /// Staging a single file inside an unversioned directory (the tree
    /// reads such dirs from disk) must schedule its missing ancestors too,
    /// or `svn add` rejects the child.
    #[test]
    fn add_nested_file_schedules_missing_parents() {
        let Some(repo) = TestRepo::new() else { return };
        test_support::write_file(&repo.wc.join("newdir/sub/only.txt"), "x\n");
        test_support::write_file(&repo.wc.join("newdir/other.txt"), "y\n");
        let (tx, rx) = unbounded();
        let c = Svn::new(repo.wc.clone(), tx);
        c.add(&["newdir/sub/only.txt".to_string()]);
        match recv(&rx) {
            AsyncSvnNotification::Add(Ok(paths)) => {
                assert_eq!(paths, vec!["newdir/sub/only.txt"]);
            }
            other => panic!("unexpected: {other:?}"),
        }
        let status = repo.svn(&["status"]);
        let has = |code: char, path: &str| {
            status
                .lines()
                .any(|l| l.starts_with(code) && l.trim_end().ends_with(path))
        };
        assert!(has('A', "newdir"), "{status}");
        assert!(has('A', "newdir/sub"), "{status}");
        assert!(has('A', "newdir/sub/only.txt"), "{status}");
        // the sibling stays unversioned
        assert!(has('?', "newdir/other.txt"), "{status}");
    }

    #[test]
    fn log_lists_revisions() {
        let Some(repo) = TestRepo::new() else { return };
        test_support::write_file(&repo.wc.join("Cargo.toml"), "version = 2\n");
        repo.svn(&["commit", "-m", "second"]);
        let (tx, rx) = unbounded();
        Svn::new(repo.wc.clone(), tx).log(50);
        match recv(&rx) {
            AsyncSvnNotification::Log(_, Ok(entries)) => {
                assert_eq!(entries.len(), 2);
                assert_eq!(entries[0].revision, 2);
                assert_eq!(entries[0].message, "second");
                assert_eq!(entries[1].revision, 1);
            }
            other => panic!("unexpected: {other:?}"),
        }
    }

    #[test]
    fn revision_diff_and_blame() {
        let Some(repo) = TestRepo::new() else { return };
        test_support::write_file(&repo.wc.join("Cargo.toml"), "version = 5\n");
        repo.svn(&["commit", "-m", "bump"]);
        let (tx, rx) = unbounded();
        let c = Svn::new(repo.wc.clone(), tx);
        c.revision_diff(2, None, Some(9));
        match recv(&rx) {
            AsyncSvnNotification::RevisionDiff {
                revision,
                req,
                result,
            } => {
                assert_eq!(revision, 2);
                assert_eq!(req, Some(9));
                let content = diff_text(&result.unwrap());
                assert!(content.contains("Index: Cargo.toml"));
            }
            other => panic!("unexpected: {other:?}"),
        }
        c.blame("src/main.rs");
        match recv(&rx) {
            AsyncSvnNotification::Blame { path, result } => {
                assert_eq!(path, "src/main.rs");
                let lines = result.unwrap();
                assert!(!lines.is_empty());
                assert!(lines[0].revision.is_some());
            }
            other => panic!("unexpected: {other:?}"),
        }
    }

    #[test]
    fn add_revert_commit_update_flow() {
        let Some(repo) = TestRepo::new() else { return };
        let (tx, rx) = unbounded();
        let c = Svn::new(repo.wc.clone(), tx);

        // add an unversioned file
        test_support::write_file(&repo.wc.join("added.txt"), "x\n");
        c.add(&["added.txt".to_string()]);
        match recv(&rx) {
            AsyncSvnNotification::Add(Ok(paths)) => assert_eq!(paths, vec!["added.txt"]),
            other => panic!("unexpected: {other:?}"),
        }
        assert!(repo.svn(&["status"]).contains("A"));

        // revert it: un-adds, file remains as unversioned
        c.revert(&["added.txt".to_string()]);
        match recv(&rx) {
            AsyncSvnNotification::Revert(Ok(paths)) => assert_eq!(paths, vec!["added.txt"]),
            other => panic!("unexpected: {other:?}"),
        }
        let status = repo.svn(&["status"]);
        assert!(
            status.contains("?"),
            "expected unversioned marker: {status:?}"
        );

        // modify + commit
        test_support::write_file(&repo.wc.join("Cargo.toml"), "version = 9\n");
        c.commit("bump version", &["Cargo.toml".to_string()], false);
        match recv(&rx) {
            AsyncSvnNotification::Commit(Ok(out)) => {
                assert!(out.contains("Committed revision 2"), "{out}");
            }
            other => panic!("unexpected: {other:?}"),
        }
        // commit with empty paths = all changes
        test_support::write_file(&repo.wc.join("docs/readme.md"), "# docs v2\n");
        c.commit("update the readme", &[], false);
        match recv(&rx) {
            AsyncSvnNotification::Commit(Ok(out)) => {
                assert!(out.contains("Committed revision 3"), "{out}");
            }
            other => panic!("unexpected: {other:?}"),
        }

        // update: no-op, still succeeds
        c.update();
        match recv(&rx) {
            AsyncSvnNotification::Update(Ok(out)) => {
                assert!(out.contains("At revision 3"), "{out}");
            }
            other => panic!("unexpected: {other:?}"),
        }

        // update to an older revision
        c.update_to_revision(1);
        match recv(&rx) {
            AsyncSvnNotification::UpdateToRevision(Ok(_)) => {}
            other => panic!("unexpected: {other:?}"),
        }
        assert!(repo.svn(&["info"]).contains("Revision: 1"));
        c.update_to_revision(3);
        assert!(matches!(
            recv(&rx),
            AsyncSvnNotification::UpdateToRevision(Ok(_))
        ));

        // cleanup succeeds on a healthy working copy (and prints nothing,
        // hence the empty payload); the wc-root target form and the
        // no-target fallback both work
        c.cleanup(Some(repo.wc.to_str().unwrap()));
        match recv(&rx) {
            AsyncSvnNotification::Cleanup(Ok(())) => {}
            other => panic!("unexpected: {other:?}"),
        }
        c.cleanup(None);
        match recv(&rx) {
            AsyncSvnNotification::Cleanup(Ok(())) => {}
            other => panic!("unexpected: {other:?}"),
        }
    }

    /// The whole-file view must show the right version: the working copy
    /// for a pending diff (not the pristine BASE `svn cat` returns) and the
    /// file *as of that revision* for a historical one.
    #[test]
    fn file_content_reads_the_working_copy_and_a_revision() {
        let Some(repo) = TestRepo::new() else { return };
        test_support::write_file(&repo.wc.join("Cargo.toml"), "version = 2\n");
        let (tx, rx) = unbounded();
        let c = Svn::new(repo.wc.clone(), tx);

        // working copy: the local edit, not BASE
        c.file_content("Cargo.toml", None);
        match recv(&rx) {
            AsyncSvnNotification::FileContent {
                path,
                revision,
                result,
            } => {
                assert_eq!(path, "Cargo.toml");
                assert_eq!(revision, None);
                let prepared = result.unwrap();
                assert!(prepared.empty_reason.is_none());
                let text: String = prepared
                    .parsed
                    .lines
                    .iter()
                    .map(|l| format!("{}\n", l.content))
                    .collect();
                assert_eq!(text, "version = 2\n");
                // every line is context with a right-hand line number
                assert!(
                    prepared
                        .parsed
                        .lines
                        .iter()
                        .all(|l| l.kind == crate::svn::models::DiffLineKind::Context)
                );
                assert_eq!(prepared.parsed.lines[0].new, Some(1));
            }
            other => panic!("unexpected: {other:?}"),
        }

        // r1: the committed version, not the working copy
        c.file_content("Cargo.toml", Some(1));
        match recv(&rx) {
            AsyncSvnNotification::FileContent {
                revision, result, ..
            } => {
                assert_eq!(revision, Some(1));
                let prepared = result.unwrap();
                assert_eq!(prepared.parsed.lines[0].content, "version = 1");
            }
            other => panic!("unexpected: {other:?}"),
        }

        // a missing file and a binary file are refused, not rendered
        c.file_content("nope.txt", None);
        match recv(&rx) {
            AsyncSvnNotification::FileContent { result, .. } => {
                assert!(result.unwrap_err().contains("nope.txt"));
            }
            other => panic!("unexpected: {other:?}"),
        }
        std::fs::write(repo.wc.join("bin.dat"), b"a\0b").unwrap();
        c.file_content("bin.dat", None);
        match recv(&rx) {
            AsyncSvnNotification::FileContent { result, .. } => {
                let err = result.unwrap_err();
                assert!(err.contains("binary"), "{err}");
            }
            other => panic!("unexpected: {other:?}"),
        }
    }

    /// The switch flow against a real repository: targets come from the
    /// repo layout, the switch moves the checkout, and the branch shown by
    /// `svn info` follows. A trunk checkout is required — svn only allows
    /// switching between URLs with common ancestry (E195012 otherwise).
    #[test]
    fn switch_targets_and_switch_on_a_real_repo() {
        let Some(repo) = TestRepo::new() else { return };
        // standard layout: trunk, a branch copied from it (ancestry!), a tag
        repo.svn(&["mkdir", "^/trunk", "^/branches", "^/tags", "-m", "layout"]);
        repo.svn(&["copy", "-m", "branch", "^/trunk", "^/branches/feat-a"]);
        repo.svn(&["copy", "-m", "tag", "^/trunk", "^/tags/v1.0"]);

        // a checkout of trunk: the working copy a switch applies to
        let root = repo.repo.parent().unwrap();
        let trunk_wc = root.join("trunk-wc");
        let url = format!("file://{}/trunk", repo.repo.display());
        test_support::svn(root, &["co", &url, trunk_wc.to_str().unwrap()]);

        let (tx, rx) = unbounded();
        let c = Svn::new(trunk_wc.clone(), tx);
        c.switch_targets();
        match recv(&rx) {
            AsyncSvnNotification::SwitchTargets(Ok(targets)) => {
                assert_eq!(targets, vec!["^/trunk", "^/branches/feat-a", "^/tags/v1.0"]);
            }
            other => panic!("unexpected: {other:?}"),
        }

        c.switch("^/branches/feat-a");
        match recv(&rx) {
            AsyncSvnNotification::Switch(Ok(target)) => assert_eq!(target, "^/branches/feat-a"),
            other => panic!("unexpected: {other:?}"),
        }
        assert_eq!(
            test_support::svn(&trunk_wc, &["info", "--show-item", "relative-url"]).trim(),
            "^/branches/feat-a"
        );

        // the branch label in the status bar is refreshed from `svn info`
        c.refresh_info();
        match recv(&rx) {
            AsyncSvnNotification::RefreshInfo(Ok(info)) => {
                assert_eq!(info.branch, "branches/feat-a");
            }
            other => panic!("unexpected: {other:?}"),
        }

        // switching to an unrelated URL is rejected by svn, not silently
        // accepted: the error reaches the caller as-is
        c.switch("^/tags");
        match recv(&rx) {
            AsyncSvnNotification::Switch(Err(e)) => {
                assert!(
                    e.contains("E195012") || e.contains("common ancestry"),
                    "{e}"
                );
            }
            other => panic!("unexpected: {other:?}"),
        }
    }

    /// A repository without trunk/branches/tags still answers the target
    /// query (an empty list), and a missing `branches` directory does not
    /// sink the whole request.
    #[test]
    fn switch_targets_without_a_standard_layout() {
        let Some(repo) = TestRepo::new() else { return };
        let (tx, rx) = unbounded();
        let c = Svn::new(repo.wc.clone(), tx);
        c.switch_targets();
        match recv(&rx) {
            AsyncSvnNotification::SwitchTargets(Ok(targets)) => {
                assert!(targets.is_empty(), "{targets:?}");
            }
            other => panic!("unexpected: {other:?}"),
        }

        // only `branches`, no trunk: the branches are still listed
        repo.svn(&["mkdir", "^/branches", "^/branches/feat-b", "-m", "branches"]);
        c.switch_targets();
        match recv(&rx) {
            AsyncSvnNotification::SwitchTargets(Ok(targets)) => {
                assert_eq!(targets, vec!["^/branches/feat-b"]);
            }
            other => panic!("unexpected: {other:?}"),
        }
    }

    /// Non-ASCII (CJK) log messages must survive a round trip: the forced
    /// LC_MESSAGES=C pins English keywords but leaves the UTF-8 codeset,
    /// and commit passes --encoding UTF-8 so -m is not misread as ASCII.
    /// Regression test for E000022 "Can't convert string ... to 'UTF-8'"
    /// and for log output showing "{U+6D4B}..." escapes.
    #[test]
    fn commit_and_log_cjk_message() {
        let Some(repo) = TestRepo::new() else { return };
        let (tx, rx) = unbounded();
        let c = Svn::new(repo.wc.clone(), tx);

        test_support::write_file(&repo.wc.join("Cargo.toml"), "version = 2\n");
        c.commit("测试一下提交吧", &["Cargo.toml".to_string()], false);
        match recv(&rx) {
            AsyncSvnNotification::Commit(Ok(out)) => {
                assert!(out.contains("Committed revision 2"), "{out}");
            }
            other => panic!("unexpected: {other:?}"),
        }

        c.log(1);
        match recv(&rx) {
            AsyncSvnNotification::Log(_, Ok(entries)) => {
                assert_eq!(entries.len(), 1);
                assert_eq!(entries[0].message, "测试一下提交吧");
            }
            other => panic!("unexpected: {other:?}"),
        }
    }

    /// A short path-like message ("docs") is rejected by svn as E205005
    /// unless `--force-log` is passed (agent.md documents the failure and
    /// the remedy); the commit path always passes it now.
    /// Status paths are relative to the launch directory, not the wc root
    /// — R1-H's `.svnignore` prefixing depends on this.
    #[test]
    fn status_paths_are_relative_to_the_launch_dir() {
        let Some(repo) = TestRepo::new() else { return };
        std::fs::create_dir_all(repo.wc.join("src")).unwrap();
        test_support::write_file(&repo.wc.join("src").join("a.txt"), "x\n");
        // add the file; svn schedules the unversioned parent directory too
        repo.svn(&["add", "src/a.txt"]);
        repo.svn(&["commit", "-m", "seed"]);
        // a local modification makes the status snapshot non-trivial
        test_support::write_file(&repo.wc.join("src").join("a.txt"), "y\n");
        let (tx, rx) = unbounded();
        Svn::new(repo.wc.join("src"), tx).status();
        match recv(&rx) {
            AsyncSvnNotification::Status(_, Ok(entries)) => {
                assert!(
                    entries.iter().any(|e| e.path == "a.txt"),
                    "expected cwd-relative path, got {entries:?}"
                );
                assert!(
                    !entries.iter().any(|e| e.path == "src/a.txt"),
                    "paths must not be wc-root-relative: {entries:?}"
                );
            }
            other => panic!("unexpected: {other:?}"),
        }
    }

    /// Reverting a directory's own property change must not revert child
    /// file modifications that were not selected; missing/deleted dirs
    /// still use recursive revert to restore their tree.
    #[test]
    fn revert_targets_preserves_unselected_dir_children() {
        let Some(repo) = TestRepo::new() else { return };
        test_support::write_file(&repo.wc.join("dir/a.txt"), "a\n");
        test_support::write_file(&repo.wc.join("dir/b.txt"), "b\n");
        repo.svn(&["add", "dir"]);
        repo.svn(&["commit", "-m", "add dir"]);
        test_support::write_file(&repo.wc.join("dir/a.txt"), "a-edit\n");
        test_support::write_file(&repo.wc.join("dir/b.txt"), "b-edit\n");
        repo.svn(&["propset", "review", "yes", "dir"]);

        let (tx, rx) = unbounded();
        let c = Svn::new(repo.wc.clone(), tx);
        c.revert_targets(&["dir".to_string()], &[]);
        assert!(matches!(recv(&rx), AsyncSvnNotification::Revert(Ok(_))));
        assert_eq!(
            std::fs::read_to_string(repo.wc.join("dir/a.txt")).unwrap(),
            "a-edit\n"
        );
        assert_eq!(
            std::fs::read_to_string(repo.wc.join("dir/b.txt")).unwrap(),
            "b-edit\n"
        );
        assert!(!repo.svn(&["proplist", "dir"]).contains("review"));

        // missing directory restore needs recursion
        std::fs::remove_dir_all(repo.wc.join("dir")).unwrap();
        c.revert_targets(&["dir".to_string()], &["dir".to_string()]);
        assert!(matches!(recv(&rx), AsyncSvnNotification::Revert(Ok(_))));
        assert_eq!(
            std::fs::read_to_string(repo.wc.join("dir/a.txt")).unwrap(),
            "a\n"
        );
        assert_eq!(
            std::fs::read_to_string(repo.wc.join("dir/b.txt")).unwrap(),
            "b\n"
        );
    }

    #[test]
    fn file_log_more_pages_older_revisions_of_one_file() {
        let Some(repo) = TestRepo::new() else { return };
        // a second file changes too: the path filter must still apply to
        // the older page, otherwise sibling revisions would leak in
        for (i, msg) in [(2, "bump cargo"), (3, "touch other")] {
            test_support::write_file(
                &repo
                    .wc
                    .join(if i == 2 { "Cargo.toml" } else { "other.txt" }),
                &format!("v{i}\n"),
            );
            if i == 3 {
                repo.svn(&["add", "other.txt"]);
            }
            repo.svn(&["commit", "-m", msg]);
        }
        let (tx, rx) = unbounded();
        let c = Svn::new(repo.wc.clone(), tx);
        // everything older than r2 that touched Cargo.toml: just r1
        c.file_log_more("Cargo.toml", 2, 50);
        match recv(&rx) {
            AsyncSvnNotification::FileLogAppend {
                path,
                before_rev: 2,
                result,
            } => {
                assert_eq!(path, "Cargo.toml");
                let entries = result.unwrap();
                assert_eq!(entries.len(), 1, "{entries:?}");
                assert_eq!(entries[0].revision, 1);
            }
            other => panic!("unexpected: {other:?}"),
        }
    }

    /// Below r2 there is nothing: an empty page is the normal end of
    /// history (no error popup, no retry).
    #[test]
    fn file_log_more_below_revision_two_is_end_of_history() {
        let Some(repo) = TestRepo::new() else { return };
        let (tx, rx) = unbounded();
        let c = Svn::new(repo.wc.clone(), tx);
        for before_rev in [0, 1] {
            c.file_log_more("Cargo.toml", before_rev, 50);
            match recv(&rx) {
                AsyncSvnNotification::FileLogAppend { result, .. } => {
                    let entries = result.expect("end of history is an empty page");
                    assert!(entries.is_empty(), "{entries:?}");
                }
                other => panic!("unexpected: {other:?}"),
            }
        }
    }

    /// With `--stop-on-copy`, paging over a copied file must not cross the
    /// copy point and expose the source file's older revisions.
    #[test]
    fn file_log_more_stop_on_copy_stays_at_branch_point() {
        let Some(repo) = TestRepo::new() else { return };
        test_support::write_file(&repo.wc.join("src/main.rs"), "fn main() { v2 }\n");
        repo.svn(&["commit", "-m", "change source"]);
        repo.svn(&["copy", "src/main.rs", "copied.txt"]);
        repo.svn(&["commit", "-m", "copy file"]);
        let (tx, rx) = unbounded();
        let c = Svn::new(repo.wc.clone(), tx);
        c.file_log_opts("copied.txt", 50, true);
        let oldest = match recv(&rx) {
            AsyncSvnNotification::FileLog {
                result: Ok(entries),
                ..
            } => {
                assert_eq!(entries.len(), 1, "{entries:?}");
                assert_eq!(entries[0].revision, 3);
                entries[0].revision
            }
            other => panic!("unexpected: {other:?}"),
        };
        c.file_log_more_opts("copied.txt", oldest, 50, true);
        match recv(&rx) {
            AsyncSvnNotification::FileLogAppend {
                result: Ok(entries),
                ..
            } => assert!(entries.is_empty(), "crossed copy point: {entries:?}"),
            other => panic!("unexpected: {other:?}"),
        }
    }

    #[test]
    fn commit_short_path_like_message_needs_force_log() {
        let Some(repo) = TestRepo::new() else { return };
        let (tx, rx) = unbounded();
        let c = Svn::new(repo.wc.clone(), tx);

        test_support::write_file(&repo.wc.join("Cargo.toml"), "version = 2\n");
        c.commit("docs", &["Cargo.toml".to_string()], false);
        match recv(&rx) {
            AsyncSvnNotification::Commit(Ok(out)) => {
                assert!(out.contains("Committed revision 2"), "{out}");
            }
            other => panic!("unexpected: {other:?}"),
        }
    }

    #[test]
    fn log_more_pages() {
        let Some(repo) = TestRepo::new() else { return };
        let (tx, rx) = unbounded();
        let c = Svn::new(repo.wc.clone(), tx);

        // revisions older than r2: just r1
        c.log_more(2, 50);
        match recv(&rx) {
            AsyncSvnNotification::LogAppend {
                before_rev: 2,
                result: Ok(entries),
            } => {
                assert_eq!(entries.len(), 1);
                assert_eq!(entries[0].revision, 1);
            }
            other => panic!("unexpected: {other:?}"),
        }
    }

    /// Latest-N scan: filter to one author, and return the oldest scanned
    /// revision as the cursor for older history (or `None` at history end).
    #[test]
    fn log_mine_recent_filters_author_and_returns_cursor() {
        let Some(repo) = TestRepo::new() else { return };
        let authors = ["alice-test", "bob-test"];
        for (i, who) in (0..6).map(|i| authors[i % 2]).enumerate() {
            test_support::write_file(&repo.wc.join("Cargo.toml"), &format!("version = {i}\n"));
            repo.svn(&["commit", "-m", &format!("c{i}"), "--username", who]);
        }
        let (tx, rx) = unbounded();
        let c = Svn::new(repo.wc.clone(), tx);

        // r7..r4 scanned: alice-test owns r6 and r4; older history starts < r4
        c.log_mine_recent("alice-test", 4);
        match recv(&rx) {
            AsyncSvnNotification::LogMine {
                result: Ok(page), ..
            } => {
                assert_eq!(
                    page.entries.iter().map(|e| e.revision).collect::<Vec<_>>(),
                    vec![6, 4]
                );
                assert!(page.entries.iter().all(|e| e.author == "alice-test"));
                assert_eq!(page.next_before, Some(4));
            }
            other => panic!("unexpected: {other:?}"),
        }

        // scanning more than the whole history exhausts the cursor
        c.log_mine_recent("alice-test", 100);
        match recv(&rx) {
            AsyncSvnNotification::LogMine {
                result: Ok(page), ..
            } => {
                assert_eq!(
                    page.entries.iter().map(|e| e.revision).collect::<Vec<_>>(),
                    vec![6, 4, 2]
                );
                assert_eq!(page.next_before, None);
            }
            other => panic!("unexpected: {other:?}"),
        }

        // no matches still leaves a cursor for older history
        c.log_mine_recent("nobody", 4);
        match recv(&rx) {
            AsyncSvnNotification::LogMine {
                result: Ok(page), ..
            } => {
                assert!(page.entries.is_empty());
                assert_eq!(page.next_before, Some(4));
            }
            other => panic!("unexpected: {other:?}"),
        }
    }

    /// Older author-filtered batches scan below the cursor, cap the page at
    /// the requested count, and do not skip leftover matches within a chunk.
    #[test]
    fn log_mine_more_scans_chunks_and_resumes_cursor() {
        let Some(repo) = TestRepo::new() else { return };
        let authors = ["alice-test", "bob-test"];
        for (i, who) in (0..6).map(|i| authors[i % 2]).enumerate() {
            test_support::write_file(&repo.wc.join("Cargo.toml"), &format!("version = {i}\n"));
            repo.svn(&["commit", "-m", &format!("c{i}"), "--username", who]);
        }
        let (tx, rx) = unbounded();
        let c = Svn::new(repo.wc.clone(), tx);

        // below r4: only r2 is alice-test; history ends (seed r1 is other)
        c.log_mine_more("alice-test", 4, 10);
        match recv(&rx) {
            AsyncSvnNotification::LogMineAppend {
                result: Ok(page), ..
            } => {
                assert_eq!(page.entries.len(), 1);
                assert_eq!(page.entries[0].revision, 2);
                assert_eq!(page.next_before, None);
            }
            other => panic!("unexpected: {other:?}"),
        }

        // one at a time: matches left inside a chunk must not be skipped
        c.log_mine_more("alice-test", 7, 1);
        match recv(&rx) {
            AsyncSvnNotification::LogMineAppend {
                result: Ok(page), ..
            } => {
                assert_eq!(page.entries[0].revision, 6);
                assert_eq!(page.next_before, Some(6));
            }
            other => panic!("unexpected: {other:?}"),
        }
        c.log_mine_more("alice-test", 6, 1);
        match recv(&rx) {
            AsyncSvnNotification::LogMineAppend {
                result: Ok(page), ..
            } => {
                assert_eq!(page.entries[0].revision, 4);
                assert_eq!(page.next_before, Some(4));
            }
            other => panic!("unexpected: {other:?}"),
        }
        c.log_mine_more("alice-test", 4, 1);
        match recv(&rx) {
            AsyncSvnNotification::LogMineAppend {
                result: Ok(page), ..
            } => {
                assert_eq!(page.entries[0].revision, 2);
                assert_eq!(page.next_before, None);
            }
            other => panic!("unexpected: {other:?}"),
        }

        // no revisions below r1
        c.log_mine_more("alice-test", 1, 20);
        match recv(&rx) {
            AsyncSvnNotification::LogMineAppend {
                result: Ok(page), ..
            } => {
                assert!(page.entries.is_empty());
                assert_eq!(page.next_before, None);
            }
            other => panic!("unexpected: {other:?}"),
        }
    }

    /// `log_search` must not pass `-l`: combined with --search, -l limits
    /// the revisions *scanned*, not the matches shown. On a real repo the
    /// search therefore covers all history.
    #[test]
    fn log_search_covers_full_history() {
        let Some(repo) = TestRepo::new() else { return };
        let (tx, rx) = unbounded();
        let c = Svn::new(repo.wc.clone(), tx);
        c.log_search("initial");
        match recv(&rx) {
            AsyncSvnNotification::LogSearch { pattern, result } => {
                assert_eq!(pattern, "initial");
                let entries = result.unwrap();
                assert_eq!(entries.len(), 1);
                assert_eq!(entries[0].revision, 1);
            }
            other => panic!("unexpected: {other:?}"),
        }
        c.log_search("no-such-word-xyz");
        match recv(&rx) {
            AsyncSvnNotification::LogSearch { pattern, result } => {
                assert_eq!(pattern, "no-such-word-xyz");
                assert!(result.unwrap().is_empty());
            }
            other => panic!("unexpected: {other:?}"),
        }
    }

    #[test]
    fn diff_missing_file_falls_back_to_empty() {
        let Some(repo) = TestRepo::new() else { return };
        let (tx, rx) = unbounded();
        Svn::new(repo.wc.clone(), tx).diff("does-not-exist.txt", None);
        match recv(&rx) {
            AsyncSvnNotification::Diff {
                result: Ok(content),
                ..
            } => {
                assert!(diff_text(&content).is_empty());
            }
            other => panic!("unexpected: {other:?}"),
        }
    }

    #[test]
    fn file_log_lists_only_touching_revisions() {
        let Some(repo) = TestRepo::new() else { return };
        test_support::write_file(&repo.wc.join("Cargo.toml"), "version = 2\n");
        repo.svn(&["commit", "-m", "bump cargo"]);
        let (tx, rx) = unbounded();
        let c = Svn::new(repo.wc.clone(), tx);
        c.file_log("Cargo.toml", 50);
        match recv(&rx) {
            AsyncSvnNotification::FileLog { path, result } => {
                assert_eq!(path, "Cargo.toml");
                let entries = result.unwrap();
                // both r1 (add) and r2 (bump) touched Cargo.toml
                assert_eq!(entries.len(), 2);
                assert_eq!(entries[0].revision, 2);
                assert_eq!(entries[0].message, "bump cargo");
            }
            other => panic!("unexpected: {other:?}"),
        }
        // error path: unversioned file
        c.file_log("no-such-file.txt", 50);
        assert!(matches!(
            recv(&rx),
            AsyncSvnNotification::FileLog { result: Err(_), .. }
        ));
    }

    #[test]
    fn auth_runs_locally_and_never_fails_the_app() {
        let Some(repo) = TestRepo::new() else { return };
        let (tx, rx) = unbounded();
        Svn::new(repo.wc.clone(), tx).auth();
        // `svn auth` reads the local credential cache only (no network).
        // svn >= 1.9 succeeds; older clients report an unknown subcommand,
        // which the app swallows (own/other marking is just unavailable).
        match recv(&rx) {
            AsyncSvnNotification::Auth(Ok(_)) => {}
            AsyncSvnNotification::Auth(Err(e)) => {
                assert!(e.to_lowercase().contains("auth"), "{e}");
            }
            other => panic!("unexpected: {other:?}"),
        }
    }

    #[test]
    fn list_files_returns_versioned_files_only() {
        let Some(repo) = TestRepo::new() else { return };
        test_support::write_file(&repo.wc.join("unversioned.txt"), "x\n");
        let (tx, rx) = unbounded();
        Svn::new(repo.wc.clone(), tx).list_files();
        match recv(&rx) {
            AsyncSvnNotification::ListFiles(Ok(files)) => {
                assert!(files.contains(&"Cargo.toml".to_string()), "{files:?}");
                assert!(files.contains(&"src/main.rs".to_string()), "{files:?}");
                assert!(files.contains(&"docs/readme.md".to_string()), "{files:?}");
                // dirs are stripped, unversioned files absent
                assert!(!files.iter().any(|f| f.ends_with('/')));
                assert!(!files.contains(&"unversioned.txt".to_string()));
            }
            other => panic!("unexpected: {other:?}"),
        }
    }

    #[test]
    fn list_files_reflects_working_copy_changes() {
        let Some(repo) = TestRepo::new() else { return };
        test_support::write_file(&repo.wc.join("newfile.txt"), "new\n");
        test_support::write_file(&repo.wc.join("unversioned.txt"), "x\n");
        repo.svn(&["rm", "Cargo.toml"]);
        let (tx, rx) = unbounded();
        let c = Svn::new(repo.wc.clone(), tx);
        c.add(&["newfile.txt".to_string()]);
        assert!(matches!(recv(&rx), AsyncSvnNotification::Add(Ok(_))));
        c.list_files();
        match recv(&rx) {
            AsyncSvnNotification::ListFiles(Ok(files)) => {
                // A locally added file is in the working copy but not at
                // HEAD; a locally deleted file is at HEAD but no longer in
                // the working copy. Neither may confuse the finder.
                assert!(files.contains(&"newfile.txt".to_string()), "{files:?}");
                assert!(!files.contains(&"Cargo.toml".to_string()), "{files:?}");
                assert!(!files.contains(&"unversioned.txt".to_string()), "{files:?}");
            }
            other => panic!("unexpected: {other:?}"),
        }
    }

    #[test]
    fn range_diff_combines_revisions() {
        let Some(repo) = TestRepo::new() else { return };
        test_support::write_file(&repo.wc.join("Cargo.toml"), "version = 2\n");
        repo.svn(&["commit", "-m", "r2"]);
        test_support::write_file(&repo.wc.join("Cargo.toml"), "version = 3\n");
        repo.svn(&["commit", "-m", "r3"]);
        let (tx, rx) = unbounded();
        let c = Svn::new(repo.wc.clone(), tx);
        c.range_diff(2, 3, None);
        match recv(&rx) {
            AsyncSvnNotification::RangeDiff {
                from,
                to,
                req,
                result,
            } => {
                assert_eq!((from, to), (2, 3));
                assert_eq!(req, None);
                let content = diff_text(&result.unwrap());
                assert!(content.contains("Index: Cargo.toml"), "{content}");
                // combined diff goes straight from r1 content to r3 content
                assert!(content.contains("-version = 1"), "{content}");
                assert!(content.contains("+version = 3"), "{content}");
            }
            other => panic!("unexpected: {other:?}"),
        }
    }

    #[test]
    fn revision_diff_can_be_limited_to_one_file() {
        let Some(repo) = TestRepo::new() else { return };
        // one commit touching two files
        test_support::write_file(&repo.wc.join("Cargo.toml"), "version = 2\n");
        test_support::write_file(&repo.wc.join("src/main.rs"), "fn main() {}\n");
        repo.svn(&["commit", "-m", "bump both"]);
        let (tx, rx) = unbounded();
        let c = Svn::new(repo.wc.clone(), tx);
        // path-limited: only that file's section comes back
        c.revision_diff(2, Some("Cargo.toml"), None);
        match recv(&rx) {
            AsyncSvnNotification::RevisionDiff { result: Ok(d), .. } => {
                let d = diff_text(&d);
                assert!(d.contains("Index: Cargo.toml"), "{d}");
                assert!(!d.contains("src/main.rs"), "{d}");
            }
            other => panic!("unexpected: {other:?}"),
        }
    }

    /// A changed path from `svn log -v` is repository-root-relative. In a
    /// working copy checked out from a branch subdirectory (`^/trunk`),
    /// `trunk/a.txt` must resolve to the branch's `a.txt`, not to a local
    /// nested `trunk/a.txt` or fail with E155010.
    #[test]
    fn revision_diff_repo_path_resolves_from_branch_checkout() {
        let Some(repo) = TestRepo::new() else { return };
        let url = format!("file://{}", repo.repo.display());
        let wc2 = repo.repo.with_file_name("wc2");
        let _ = std::fs::remove_dir_all(&wc2);
        test_support::svn(
            &repo.repo,
            &["mkdir", "-m", "layout", &format!("{url}/trunk")],
        );
        test_support::svn(
            &repo.repo,
            &["checkout", &format!("{url}/trunk"), wc2.to_str().unwrap()],
        );
        test_support::write_file(&wc2.join("a.txt"), "old first\n");
        test_support::write_file(&wc2.join("trunk/a.txt"), "old nested\n");
        test_support::svn(&wc2, &["add", "a.txt", "trunk"]);
        test_support::svn(&wc2, &["commit", "-m", "add files"]);
        test_support::write_file(&wc2.join("a.txt"), "new first\n");
        test_support::write_file(&wc2.join("trunk/a.txt"), "new nested\n");
        test_support::svn(&wc2, &["commit", "-m", "modify both"]);

        let (tx, rx) = unbounded();
        let c = Svn::new(wc2.clone(), tx);
        c.revision_diff_repo(4, 'M', "trunk/a.txt", None);
        match recv(&rx) {
            AsyncSvnNotification::RevisionDiff {
                result: Ok(diff), ..
            } => {
                let text = diff_text(&diff);
                assert!(text.contains("old first"), "{text}");
                assert!(text.contains("new first"), "{text}");
                assert!(!text.contains("nested"), "{text}");
            }
            other => panic!("unexpected: {other:?}"),
        }

        // deleted changed path: peg must be the pre-deletion revision
        std::fs::remove_file(wc2.join("a.txt")).unwrap();
        test_support::svn(&wc2, &["rm", "a.txt"]);
        test_support::svn(&wc2, &["commit", "-m", "delete a"]);
        c.revision_diff_repo(5, 'D', "trunk/a.txt", None);
        match recv(&rx) {
            AsyncSvnNotification::RevisionDiff {
                result: Ok(diff), ..
            } => {
                let text = diff_text(&diff);
                assert!(text.contains("-new first"), "{text}");
            }
            other => panic!("unexpected: {other:?}"),
        }
        let _ = std::fs::remove_dir_all(&wc2);
    }

    #[test]
    fn revision_diff_with_at_sign_path_is_pegged() {
        let Some(repo) = TestRepo::new() else { return };
        let name = "unit@.service";
        test_support::write_file(&repo.wc.join(name), "[Unit]\nDescription=t\n");
        let (tx, rx) = unbounded();
        let c = Svn::new(repo.wc.clone(), tx);
        c.add(&[name.to_string()]);
        assert!(matches!(recv(&rx), AsyncSvnNotification::Add(Ok(_))));
        c.commit("add unit template", &[name.to_string()], false);
        assert!(matches!(recv(&rx), AsyncSvnNotification::Commit(Ok(_))));
        // File history / blame use a path-limited revision diff; without
        // a peg suffix svn parses ".service" as a revision and fails.
        c.revision_diff(2, Some(name), None);
        match recv(&rx) {
            AsyncSvnNotification::RevisionDiff {
                result: Ok(diff), ..
            } => {
                let diff = diff_text(&diff);
                assert!(diff.contains(name), "{diff}");
                assert!(diff.contains("+[Unit]"), "{diff}");
            }
            other => panic!("unexpected: {other:?}"),
        }
    }

    #[test]
    fn revision_diff_error_reports_stderr() {
        let Some(repo) = TestRepo::new() else { return };
        let (tx, rx) = unbounded();
        Svn::new(repo.wc.clone(), tx).revision_diff(999_999, None, None);
        match recv(&rx) {
            AsyncSvnNotification::RevisionDiff { result: Err(e), .. } => {
                assert!(!e.is_empty(), "expected an error message");
            }
            other => panic!("unexpected: {other:?}"),
        }
    }

    #[test]
    fn create_patch_captures_working_copy_diff() {
        let Some(repo) = TestRepo::new() else { return };
        let (tx, rx) = unbounded();
        let c = Svn::new(repo.wc.clone(), tx);
        // clean working copy → empty diff
        c.create_patch();
        match recv(&rx) {
            AsyncSvnNotification::CreatePatch(Ok(diff)) => {
                assert!(diff.iter().all(u8::is_ascii_whitespace), "{diff:?}");
            }
            other => panic!("unexpected: {other:?}"),
        }
        // a modification shows up in the whole-wc diff
        test_support::write_file(&repo.wc.join("Cargo.toml"), "version = 42\n");
        c.create_patch();
        match recv(&rx) {
            AsyncSvnNotification::CreatePatch(Ok(diff)) => {
                let diff = String::from_utf8_lossy(&diff);
                assert!(diff.contains("Index: Cargo.toml"), "{diff}");
                assert!(diff.contains("+version = 42"), "{diff}");
            }
            other => panic!("unexpected: {other:?}"),
        }
    }

    #[test]
    fn create_patch_preserves_non_utf8_bytes() {
        let Some(repo) = TestRepo::new() else { return };
        let path = repo.wc.join("Cargo.toml");
        std::fs::write(&path, b"version = 1\ncaf\xe9\n").unwrap();
        let (tx, rx) = unbounded();
        let c = Svn::new(repo.wc.clone(), tx);
        c.create_patch();
        let diff = match recv(&rx) {
            AsyncSvnNotification::CreatePatch(Ok(diff)) => diff,
            other => panic!("unexpected: {other:?}"),
        };
        assert!(diff.windows(5).any(|w| w == b"caf\xe9\n"), "{diff:?}");
        assert!(!diff.windows(3).any(|w| w == b"\xef\xbf\xbd"), "{diff:?}");

        // saving the raw diff and applying it back must preserve the byte
        let patch_file = repo.repo.with_file_name("svnui-non-utf8.patch");
        std::fs::write(&patch_file, &diff).unwrap();
        repo.svn(&["revert", "-R", "Cargo.toml"]);
        let (tx, rx) = unbounded();
        Svn::new(repo.wc.clone(), tx).apply_patch(&patch_file);
        assert!(matches!(recv(&rx), AsyncSvnNotification::ApplyPatch(Ok(_))));
        assert_eq!(std::fs::read(&path).unwrap(), b"version = 1\ncaf\xe9\n");
        let _ = std::fs::remove_file(&patch_file);
    }

    #[test]
    fn apply_patch_applies_saved_diff() {
        let Some(repo) = TestRepo::new() else { return };
        let (tx, rx) = unbounded();
        let c = Svn::new(repo.wc.clone(), tx);

        // capture a diff, revert, then apply it back via `svn patch`
        test_support::write_file(&repo.wc.join("Cargo.toml"), "version = 42\n");
        c.create_patch();
        let diff = match recv(&rx) {
            AsyncSvnNotification::CreatePatch(Ok(diff)) => diff,
            other => panic!("unexpected: {other:?}"),
        };
        let patch_file = repo.repo.with_file_name("svnui-test.patch");
        std::fs::write(&patch_file, &diff).unwrap();
        repo.svn(&["revert", "-R", "Cargo.toml"]);
        assert_eq!(
            std::fs::read_to_string(repo.wc.join("Cargo.toml")).unwrap(),
            "version = 1\n"
        );

        c.apply_patch(&patch_file);
        match recv(&rx) {
            AsyncSvnNotification::ApplyPatch(Ok(out)) => {
                assert!(out.contains("Cargo.toml"), "{out}");
            }
            other => panic!("unexpected: {other:?}"),
        }
        assert_eq!(
            std::fs::read_to_string(repo.wc.join("Cargo.toml")).unwrap(),
            "version = 42\n"
        );
        let _ = std::fs::remove_file(&patch_file);

        // error path: a nonexistent patch file fails
        c.apply_patch(Path::new("/no/such/patch.patch"));
        assert!(matches!(
            recv(&rx),
            AsyncSvnNotification::ApplyPatch(Err(_))
        ));
    }

    /// Guard for the `HEAD:0` trick in `log()`: a fresh r0 repository (no
    /// commits at all) must yield an empty log, not an E160006 error.
    /// `TestRepo` always seeds a commit, so this builds the repo by hand.
    #[test]
    fn log_on_empty_r0_repo_returns_empty_ok() {
        let dir = std::env::temp_dir().join(format!("svnui-r0-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let repo = dir.join("repo");
        let wc = dir.join("wc");
        let ok = std::process::Command::new("svnadmin")
            .arg("create")
            .arg(&repo)
            .output()
            .map(|o| o.status.success())
            .unwrap_or(false)
            && std::process::Command::new("svn")
                .arg("co")
                .arg(format!("file://{}", repo.display()))
                .arg(&wc)
                .output()
                .map(|o| o.status.success())
                .unwrap_or(false);
        if !ok {
            // svn unavailable: skip like the TestRepo-based tests
            let _ = std::fs::remove_dir_all(&dir);
            return;
        }
        let (tx, rx) = unbounded();
        Svn::new(wc, tx).log(50);
        match recv(&rx) {
            AsyncSvnNotification::Log(_, Ok(entries)) => {
                assert!(entries.is_empty(), "{entries:?}");
            }
            other => panic!("unexpected: {other:?}"),
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Blame merges the plain output (content) with `--xml` (exact
    /// authors): names with spaces / CJK / longer than 10 bytes survive.
    #[test]
    fn blame_merges_exact_xml_authors() {
        let Some(repo) = TestRepo::new() else { return };
        test_support::write_file(&repo.wc.join("f.txt"), "one\ntwo\n");
        repo.svn(&["add", "f.txt"]);
        repo.svn(&["commit", "-m", "c1", "--username", "Gabi Melman"]);
        test_support::write_file(&repo.wc.join("f.txt"), "one\ntwo\nthree\n");
        repo.svn(&["commit", "-m", "c2", "--username", "张三李四王五"]);
        let (tx, rx) = unbounded();
        Svn::new(repo.wc.clone(), tx).blame("f.txt");
        match recv(&rx) {
            AsyncSvnNotification::Blame { result, .. } => {
                let lines = result.unwrap();
                assert_eq!(lines.len(), 3);
                assert_eq!(lines[0].author, "Gabi Melman", "{lines:?}");
                assert_eq!(lines[0].content, "one");
                assert_eq!(lines[2].author, "张三李四王五", "{lines:?}");
                assert_eq!(lines[2].content, "three");
            }
            other => panic!("unexpected: {other:?}"),
        }
    }

    #[test]
    fn blame_unversioned_file_errors() {
        let Some(repo) = TestRepo::new() else { return };
        test_support::write_file(&repo.wc.join("untracked.txt"), "x\n");
        let (tx, rx) = unbounded();
        Svn::new(repo.wc.clone(), tx).blame("untracked.txt");
        match recv(&rx) {
            AsyncSvnNotification::Blame { path, result } => {
                assert_eq!(path, "untracked.txt");
                assert!(result.is_err(), "blame of unversioned file must fail");
            }
            other => panic!("unexpected: {other:?}"),
        }
    }

    /// Paths containing '@' (systemd unit templates like `foo@.service`)
    /// must survive all svn subcommands: without the empty peg suffix svn
    /// parses `@...` as a peg revision and fails with E200009/E205000.
    #[test]
    fn at_sign_paths_work_everywhere() {
        let Some(repo) = TestRepo::new() else { return };
        let name = "systemd-redis_multiple_servers@.service";
        test_support::write_file(&repo.wc.join(name), "[Unit]\nDescription=t\n");
        let (tx, rx) = unbounded();
        let c = Svn::new(repo.wc.clone(), tx);
        c.add(&[name.to_string()]);
        assert!(matches!(recv(&rx), AsyncSvnNotification::Add(Ok(_))));
        c.commit("add unit template", &[name.to_string()], false);
        match recv(&rx) {
            AsyncSvnNotification::Commit(Ok(out)) => {
                assert!(out.contains("Committed revision"), "{out}");
            }
            other => panic!("unexpected: {other:?}"),
        }
        // modify -> diff
        test_support::write_file(&repo.wc.join(name), "[Unit]\nDescription=t2\n");
        c.diff(name, None);
        match recv(&rx) {
            AsyncSvnNotification::Diff { result, .. } => {
                assert!(diff_text(&result.unwrap()).contains("+Description=t2"));
            }
            other => panic!("unexpected: {other:?}"),
        }
        // blame and file history on the pegged path
        c.blame(name);
        match recv(&rx) {
            AsyncSvnNotification::Blame { result, .. } => {
                assert!(!result.unwrap().is_empty());
            }
            other => panic!("unexpected: {other:?}"),
        }
        c.file_log(name, 10);
        match recv(&rx) {
            AsyncSvnNotification::FileLog { result, .. } => {
                assert_eq!(result.unwrap().len(), 1);
            }
            other => panic!("unexpected: {other:?}"),
        }
        // revert clears the modification
        c.revert(&[name.to_string()]);
        assert!(matches!(recv(&rx), AsyncSvnNotification::Revert(Ok(_))));
        c.status();
        match recv(&rx) {
            AsyncSvnNotification::Status(_, Ok(entries)) => {
                assert!(entries.is_empty(), "{entries:?}");
            }
            other => panic!("unexpected: {other:?}"),
        }
    }

    #[test]
    fn add_already_versioned_file_errors() {
        let Some(repo) = TestRepo::new() else { return };
        let (tx, rx) = unbounded();
        Svn::new(repo.wc.clone(), tx).add(&["Cargo.toml".to_string()]);
        assert!(matches!(recv(&rx), AsyncSvnNotification::Add(Err(_))));
    }

    /// A versioned file deleted from disk (status `!`) is skipped silently
    /// by `svn commit`; `svn rm` schedules its deletion so it can be
    /// committed.
    #[test]
    fn remove_missing_file_schedules_deletion() {
        let Some(repo) = TestRepo::new() else { return };
        std::fs::remove_file(repo.wc.join("Cargo.toml")).unwrap();
        let (tx, rx) = unbounded();
        Svn::new(repo.wc.clone(), tx).remove(&["Cargo.toml".to_string()]);
        assert!(matches!(
            recv(&rx),
            AsyncSvnNotification::Remove(Ok(paths)) if paths == vec!["Cargo.toml"]
        ));
        let st = repo.svn(&["status"]);
        assert!(st.starts_with('D'), "{st}");
    }

    /// `svn rm` of a missing directory schedules the whole subtree, and
    /// overlapping dir + child targets (what the staged set contains when
    /// a missing directory is staged) are accepted. Status folds the
    /// deleted tree into the directory's single `D` entry.
    #[test]
    fn remove_missing_dir_schedules_the_whole_tree() {
        let Some(repo) = TestRepo::new() else { return };
        std::fs::remove_dir_all(repo.wc.join("docs")).unwrap();
        let (tx, rx) = unbounded();
        Svn::new(repo.wc.clone(), tx).remove(&["docs".to_string(), "docs/readme.md".to_string()]);
        assert!(matches!(recv(&rx), AsyncSvnNotification::Remove(Ok(_))));
        let st = repo.svn(&["status"]);
        assert_eq!(st, "D       docs\n", "{st}");
    }

    #[test]
    fn remove_unversioned_path_errors() {
        let Some(repo) = TestRepo::new() else { return };
        let (tx, rx) = unbounded();
        Svn::new(repo.wc.clone(), tx).remove(&["nosuch.txt".to_string()]);
        assert!(matches!(recv(&rx), AsyncSvnNotification::Remove(Err(_))));
    }

    #[test]
    fn large_path_lists_use_a_targets_file() {
        let Some(repo) = TestRepo::new() else { return };
        // More than TARGETS_THRESHOLD: both add and commit must switch to
        // --targets instead of argv (which would hit ARG_MAX on a real
        // 100k-file stage-all).
        let mut names: Vec<String> = (0..TARGETS_THRESHOLD + 2)
            .map(|i| format!("bulk_{i:03}.txt"))
            .collect();
        // Also exercise the peg handling inside the --targets file.
        names.push("unit@.service".to_string());
        for name in &names {
            test_support::write_file(&repo.wc.join(name), "x\n");
        }
        let (tx, rx) = unbounded();
        let c = Svn::new(repo.wc.clone(), tx);
        c.add(&names);
        match recv(&rx) {
            AsyncSvnNotification::Add(Ok(added)) => assert_eq!(added.len(), names.len()),
            other => panic!("unexpected: {other:?}"),
        }
        c.commit("add bulk files", &names, false);
        match recv(&rx) {
            AsyncSvnNotification::Commit(Ok(out)) => {
                assert!(out.contains("Committed revision"), "{out}");
            }
            other => panic!("unexpected: {other:?}"),
        }
        for name in &names {
            test_support::write_file(&repo.wc.join(name), "changed\n");
        }
        c.revert(&names);
        match recv(&rx) {
            AsyncSvnNotification::Revert(Ok(reverted)) => assert_eq!(reverted.len(), names.len()),
            other => panic!("unexpected: {other:?}"),
        }
    }

    /// A panicking worker must still deliver exactly one notification;
    /// otherwise the caller's `pending` never comes back down and the
    /// spinner wedges forever.
    #[test]
    fn worker_panic_still_notifies() {
        let (tx, rx) = unbounded();
        let c = Svn::new(PathBuf::from("."), tx);
        // panic with a &'static str payload
        c.spawn(
            || panic!("boom"),
            |e| AsyncSvnNotification::Status(0, Err(e)),
        );
        match recv(&rx) {
            AsyncSvnNotification::Status(_, Err(e)) => {
                assert!(e.contains("boom"), "{e}");
            }
            other => panic!("unexpected: {other:?}"),
        }
        // panic with a String payload
        c.spawn(
            || std::panic::panic_any(String::from("kaboom")),
            |e| AsyncSvnNotification::Status(0, Err(e)),
        );
        match recv(&rx) {
            AsyncSvnNotification::Status(_, Err(e)) => {
                assert!(e.contains("kaboom"), "{e}");
            }
            other => panic!("unexpected: {other:?}"),
        }
    }

    /// The mutation worker must run `svn add` and a following
    /// `svn commit` one at a time in issue order, even when both are
    /// issued back-to-back; concurrent or reordered execution fails with
    /// E155004/E155010.
    #[test]
    fn add_and_commit_are_serialized() {
        let Some(repo) = TestRepo::new() else { return };
        let (tx, rx) = unbounded();
        let c = Svn::new(repo.wc.clone(), tx);
        test_support::write_file(&repo.wc.join("staged.txt"), "x\n");
        c.add(&["staged.txt".to_string()]);
        c.commit("add staged", &["staged.txt".to_string()], false);
        let (mut added, mut committed) = (false, false);
        for _ in 0..2 {
            match recv(&rx) {
                AsyncSvnNotification::Add(Ok(paths)) => {
                    assert_eq!(paths, vec!["staged.txt"]);
                    added = true;
                }
                AsyncSvnNotification::Commit(Ok(out)) => {
                    assert!(out.contains("Committed revision 2"), "{out}");
                    committed = true;
                }
                other => panic!("unexpected: {other:?}"),
            }
        }
        assert!(added && committed);
        // the file is versioned and clean now
        assert!(!repo.svn(&["status"]).contains("staged.txt"));
    }

    /// An empty successful diff is legitimate (the change was reverted
    /// between status fetch and diff request) and must stay empty —
    /// falling back to the raw file content would show the whole file
    /// as added.
    #[test]
    fn diff_clean_file_stays_empty() {
        let Some(repo) = TestRepo::new() else { return };
        let (tx, rx) = unbounded();
        Svn::new(repo.wc.clone(), tx).diff("src/main.rs", None);
        match recv(&rx) {
            AsyncSvnNotification::Diff {
                result: Ok(content),
                ..
            } => {
                let content = diff_text(&content);
                assert!(content.is_empty(), "{content}");
            }
            other => panic!("unexpected: {other:?}"),
        }
    }

    /// The size-capped fallback must say *why* nothing is shown instead
    /// of returning an empty string (which the UI renders as a misleading
    /// "no textual diff").
    #[test]
    fn diff_large_unversioned_file_shows_placeholder() {
        let Some(repo) = TestRepo::new() else { return };
        let big = "x".repeat(2_100_000);
        test_support::write_file(&repo.wc.join("big.bin"), &big);
        let (tx, rx) = unbounded();
        Svn::new(repo.wc.clone(), tx).diff("big.bin", None);
        match recv(&rx) {
            AsyncSvnNotification::Diff {
                result: Ok(content),
                ..
            } => {
                let content = diff_text(&content);
                assert!(content.contains("file too large to display"), "{content}");
            }
            other => panic!("unexpected: {other:?}"),
        }
    }

    /// A non-UTF-8 unversioned file must not turn into an error
    /// notification (the user may have just moved the selection onto it):
    /// show a placeholder, like the size-capped branch.
    #[test]
    fn diff_binary_unversioned_file_shows_placeholder() {
        let Some(repo) = TestRepo::new() else { return };
        std::fs::write(repo.wc.join("bin.dat"), [0xff, 0xfe, 0x00, 0x41]).unwrap();
        let (tx, rx) = unbounded();
        Svn::new(repo.wc.clone(), tx).diff("bin.dat", None);
        match recv(&rx) {
            AsyncSvnNotification::Diff {
                result: Ok(content),
                ..
            } => {
                let content = diff_text(&content);
                assert!(content.contains("binary or unreadable"), "{content}");
            }
            other => panic!("unexpected: {other:?}"),
        }
    }

    /// A patch file whose path contains '@' (e.g. `fix@HEAD.patch`, or a
    /// patch dir under `user@host/...`) must still apply: without the empty
    /// peg suffix svn misparses it as `path@REV` (E200009).
    #[test]
    fn apply_patch_with_at_sign_in_path() {
        let Some(repo) = TestRepo::new() else { return };
        let (tx, rx) = unbounded();
        let c = Svn::new(repo.wc.clone(), tx);

        test_support::write_file(&repo.wc.join("Cargo.toml"), "version = 42\n");
        c.create_patch();
        let diff = match recv(&rx) {
            AsyncSvnNotification::CreatePatch(Ok(diff)) => diff,
            other => panic!("unexpected: {other:?}"),
        };
        // "@HEAD" is the suffix svn would otherwise parse as a peg revision
        let patch_file = repo.repo.with_file_name("svnui-test@HEAD.patch");
        std::fs::write(&patch_file, &diff).unwrap();
        repo.svn(&["revert", "-R", "Cargo.toml"]);

        c.apply_patch(&patch_file);
        match recv(&rx) {
            AsyncSvnNotification::ApplyPatch(Ok(out)) => {
                assert!(out.contains("Cargo.toml"), "{out}");
            }
            other => panic!("unexpected: {other:?}"),
        }
        assert_eq!(
            std::fs::read_to_string(repo.wc.join("Cargo.toml")).unwrap(),
            "version = 42\n"
        );
        let _ = std::fs::remove_file(&patch_file);
    }

    /// `log_more` computes `before_rev - 1`; at the boundary (0/1) that must
    /// saturate to the empty range `0:0` instead of underflowing.
    #[test]
    fn log_more_saturates_at_revision_zero() {
        let Some(repo) = TestRepo::new() else { return };
        let (tx, rx) = unbounded();
        let c = Svn::new(repo.wc.clone(), tx);
        for before_rev in [0, 1] {
            c.log_more(before_rev, 50);
            match recv(&rx) {
                AsyncSvnNotification::LogAppend { result, .. } => {
                    assert!(result.unwrap().is_empty());
                }
                other => panic!("unexpected: {other:?}"),
            }
        }
    }

    /// With `depth_empty`, a directory target commits only the directory
    /// itself (props/deletions) — unstaged descendant changes stay in the
    /// working copy — while an explicitly listed file target is committed
    /// fully (verified against svn 1.14.5).
    #[test]
    fn commit_depth_empty_keeps_unstaged_descendants() {
        let Some(repo) = TestRepo::new() else { return };
        let (tx, rx) = unbounded();
        let c = Svn::new(repo.wc.clone(), tx);

        // seed a directory with two files
        test_support::write_file(&repo.wc.join("d/f1.txt"), "one\n");
        test_support::write_file(&repo.wc.join("d/f2.txt"), "two\n");
        repo.svn(&["add", "d"]);
        repo.svn(&["commit", "-m", "seed d"]);
        // dir prop change + modify both children
        repo.svn(&["propset", "myprop", "myval", "d"]);
        test_support::write_file(&repo.wc.join("d/f1.txt"), "one v2\n");
        test_support::write_file(&repo.wc.join("d/f2.txt"), "two v2\n");

        c.commit(
            "dir props + f1",
            &["d".to_string(), "d/f1.txt".to_string()],
            true,
        );
        match recv(&rx) {
            AsyncSvnNotification::Commit(Ok(out)) => {
                assert!(out.contains("Committed revision"), "{out}");
            }
            other => panic!("unexpected: {other:?}"),
        }

        // the dir props and f1 were committed; f2's change stayed local
        let status = repo.svn(&["status"]);
        assert!(status.contains("d/f2.txt"), "{status}");
        assert!(!status.contains("d/f1.txt"), "{status}");
        assert_eq!(
            repo.svn(&["propget", "myprop", "-r", "HEAD", "d"]).trim(),
            "myval"
        );
        assert_eq!(repo.svn(&["cat", "-r", "HEAD", "d/f1.txt"]), "one v2\n");
        assert_eq!(repo.svn(&["cat", "-r", "HEAD", "d/f2.txt"]), "two\n");
    }

    /// Status/Log notifications carry request sequence numbers allocated at
    /// issue time from one counter shared by all clones (read-only and
    /// mutation workers alike). Arrival order may differ from issue order,
    /// so compare the sorted set.
    #[test]
    fn status_log_ids_come_from_one_shared_counter() {
        let Some(repo) = TestRepo::new() else { return };
        let (tx, rx) = unbounded();
        let c = Svn::new(repo.wc.clone(), tx);
        c.status();
        c.log(1);
        c.clone().status();
        let mut ids = Vec::new();
        for _ in 0..3 {
            match recv(&rx) {
                AsyncSvnNotification::Status(id, _) | AsyncSvnNotification::Log(id, _) => {
                    ids.push(id);
                }
                other => panic!("unexpected: {other:?}"),
            }
        }
        ids.sort_unstable();
        assert_eq!(ids, vec![0, 1, 2]);
    }
}
