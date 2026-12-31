//! The application state: tabs, popup stack, async operation dispatch.
//! Modeled on gitui's `App` + `Gitui`.

use crate::components::{
    Context, DrawableComponent,
    commit::{HISTORY_SCAN_LEN, HistoryEntry},
    diff_view,
    file_log::FileLogPopup,
    ignore_editor::{self, IgnoreEditor},
    log::{self, LogComponent},
    patches::{self, PatchesComponent},
    repo::{self, RepoBrowser},
    repo_info,
    which_key::{self, WhichKeyState},
};
use crate::keys::{HintContext, HintState, KeyAction, key_match};
use crate::popups::diff::DiffSource;
use crate::popups::{DiffPopup, OutputPopup, Popup};
use crate::queue::{ConfirmAction, InternalEvent, NeedsUpdate, Queue, Tab};
use crate::status::{PaneFocus, StatusTab};
use crate::strings::MSG;
use crate::svn::models::{
    BlameLine, ConflictDetails, Credential, LogEntry, PreparedDiff, RemoteStatus,
    RemoteStatusEntry, SvnInfo,
};
use crate::svn::{AsyncSvnNotification, Svn};
use crate::ui;
use crossterm::event::Event;
use ratatui::Frame;
use ratatui::layout::Rect;
use ratatui::text::{Line, Span};
use std::cell::Cell;
use std::path::PathBuf;
use std::time::{Instant, SystemTime};

/// Cap for file lists in confirmation messages: beyond it a
/// "… and N more" tail is appended, so reverting a huge directory cannot
/// build an MB-scale popup.
const MAX_CONFIRM_LISTED: usize = 8;

/// One `  <status> <path>` line per file (commit and revert confirmations),
/// capped at [`MAX_CONFIRM_LISTED`] lines. Empty for an empty list.
fn file_list_lines(targets: &[(char, String)]) -> String {
    let mut out = String::new();
    for (status, path) in targets.iter().take(MAX_CONFIRM_LISTED) {
        out.push_str(&format!("  {status} {path}\n"));
    }
    if targets.len() > MAX_CONFIRM_LISTED {
        out.push_str(&format!(
            "  … and {} more\n",
            targets.len() - MAX_CONFIRM_LISTED
        ));
    }
    out
}

/// Extra hint for svn errors that ask the user to clean the working copy.
///
/// svn reports E155004 ("locked; try performing 'svn cleanup'") for a lock
/// left by an interrupted operation and E155037 ("previous operation has
/// not finished") — the two cases `C` repairs. The hint is a single funnel
/// in `show_error`, so every svn error path gets it for free.
fn svn_error_hint(msg: &str) -> Option<&'static str> {
    (msg.contains("E155004") || msg.contains("E155037")).then_some(crate::strings::MSG.cleanup_hint)
}

/// Render the read-only conflict summary shown by `x`.
fn conflict_details_text(d: &ConflictDetails) -> String {
    let mut out = format!("Path: {}\n", d.path);
    if !d.properties.is_empty() {
        out.push_str(&format!(
            "Conflicted properties: {}\n",
            d.properties.join(", ")
        ));
    }
    for line in &d.summary {
        out.push_str(line);
        out.push('\n');
    }
    if !d.sources.is_empty() {
        out.push('\n');
        for line in &d.sources {
            out.push_str(line);
            out.push('\n');
        }
    }
    out.push_str(
        "\nThis tool does not resolve conflicts. Edit the file, then resolve it \
         with svn (e.g. `svn resolve --accept=working <path>`) or your merge tool.",
    );
    out
}

/// Cap for each section of the update preview: a huge remote change set
/// must not build an unbounded confirmation message.
const MAX_UPDATE_PREVIEW: usize = 200;

/// Status char for an XML `item`/`props` pair.
fn remote_item_char(item: &str, props: &str) -> char {
    match item {
        "added" => 'A',
        "modified" => 'M',
        "deleted" => 'D',
        "replaced" => 'R',
        "conflicted" => 'C',
        "missing" => '!',
        "unversioned" => '?',
        "obstructed" => '~',
        "normal" | "none" | "" => match props {
            "modified" => 'M',
            "conflicted" => 'C',
            _ => ' ',
        },
        _ => '?',
    }
}

fn remote_preview_lines(
    entries: impl Iterator<Item = RemoteStatusEntry>,
    remote_side: bool,
    out: &mut String,
) -> usize {
    let mut n = 0;
    for e in entries {
        if n >= MAX_UPDATE_PREVIEW {
            break;
        }
        let code = if remote_side {
            match &e.remote_item {
                Some(item) => remote_item_char(item, e.remote_props.as_deref().unwrap_or("none")),
                None => remote_item_char("normal", e.remote_props.as_deref().unwrap_or("none")),
            }
        } else {
            remote_item_char(&e.local_item, &e.local_props)
        };
        out.push_str(&format!("  {code} {}\n", e.path));
        n += 1;
    }
    n
}

/// Confirmation text for `u`: what the server would bring in, plus local
/// changes that could conflict.
fn update_preview_message(status: &RemoteStatus, wc: &str, local_rev: Option<u64>) -> String {
    let incoming: Vec<_> = status.incoming().cloned().collect();
    let local: Vec<_> = status.local().cloned().collect();
    let mut out = format!("{}\nWorking copy: {wc}\n", MSG.update_confirm);
    match (status.head_revision, local_rev) {
        (Some(head), Some(local)) => {
            let behind = head.saturating_sub(local);
            out.push_str(&format!(
                "Remote HEAD: r{head} (working copy r{local}, {behind} revision(s) behind)\n"
            ));
        }
        (Some(head), None) => out.push_str(&format!("Remote HEAD: r{head}\n")),
        _ => out.push_str("Remote HEAD: unknown\n"),
    }
    if incoming.is_empty() {
        out.push_str("\nNo incoming changes — update would be a no-op.\n");
    } else {
        out.push_str(&format!("\nIncoming changes ({}):\n", incoming.len()));
        let shown = remote_preview_lines(incoming.iter().cloned(), true, &mut out);
        if incoming.len() > shown {
            out.push_str(&format!("  … and {} more\n", incoming.len() - shown));
        }
    }
    if !local.is_empty() {
        out.push_str(&format!("\nLocal changes ({}):\n", local.len()));
        let shown = remote_preview_lines(local.iter().cloned(), false, &mut out);
        if local.len() > shown {
            out.push_str(&format!("  … and {} more\n", local.len() - shown));
        }
    }
    out.push_str("\nRun svn update?");
    out
}

/// Revision created by a successful `svn commit` (`Committed revision
/// 42.`). The output is English because the svn layer pins
/// `LC_MESSAGES=C`.
fn committed_revision(output: &str) -> Option<u64> {
    let rest = output.split_once("Committed revision ")?.1;
    rest.split('.').next()?.trim().parse().ok()
}

/// Display name of a patch file path.
fn patch_name(path: &std::path::Path) -> String {
    path.file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| path.display().to_string())
}

/// Topmost file-history popup for `path`, if it is still open. Pops are a
/// stack, so the same path can appear more than once (history re-opened
/// from the finder while an older popup is underneath).
fn file_log_mut<'a>(popups: &'a mut [Popup], path: &str) -> Option<&'a mut FileLogPopup> {
    popups.iter_mut().rev().find_map(|p| match p {
        Popup::FileLog(fl) if fl.path == path => Some(fl),
        _ => None,
    })
}

/// Cap for the patch preview: the file is read and parsed synchronously
/// on the UI thread, so a pathological patch (hundreds of MB) would
/// freeze the app. 8 MB is far beyond any reasonable hand-written patch.
const MAX_PATCH_PREVIEW_BYTES: u64 = 8 * 1024 * 1024;

/// Read a patch file for the preview popup; the error is user-facing.
fn read_patch_content(path: &std::path::Path) -> Result<String, String> {
    match std::fs::metadata(path) {
        Ok(meta) if meta.len() > MAX_PATCH_PREVIEW_BYTES => Err(format!(
            "{} is too large to preview ({})",
            patch_name(path),
            patches::human_size(meta.len())
        )),
        _ => std::fs::read_to_string(path)
            .map_err(|e| format!("cannot read {}: {e}", path.display())),
    }
}

/// Header line of a patch preview: file name and size.
fn patch_header(path: &std::path::Path, content: &str) -> Vec<String> {
    vec![format!(
        "{} ({})",
        patch_name(path),
        patches::human_size(content.len() as u64)
    )]
}

/// Whether a running mutation label can be cancelled via `Ctrl+x`
/// (`svn update` / `svn switch` / `svn cleanup`, see
/// `App::request_cancel_operation`).
fn is_cancellable_label(label: &str) -> bool {
    label.starts_with("svn update")
        || label.starts_with("svn switch")
        || label.starts_with("svn cleanup")
}

pub struct App {
    pub svn: Svn,
    pub queue: Queue,
    pub ctx: Context,
    pub status: StatusTab,
    pub log: LogComponent,
    pub patches: PatchesComponent,
    /// Read-only repository browser tab
    pub repo: RepoBrowser,
    /// `.svnignore` editor tab
    pub ignore: IgnoreEditor,
    pub active_tab: Tab,
    pub popups: Vec<Popup>,
    /// Working copy info (URL / branch / revision), loaded at startup
    pub svn_info: Option<SvnInfo>,
    /// svn client version ("1.14.5"), checked against MIN_SVN_VERSION at
    /// startup; also shown in the repo-info popup
    pub svn_version: Option<String>,
    /// Directory the app was started on (fallback working-copy label)
    pub cwd: PathBuf,
    /// Number of outstanding async operations (drives the spinner)
    pub pending: usize,
    pub quitting: bool,
    pub fatal_error: Option<String>,
    pub spinner_frame: Cell<usize>,
    /// A diff request that will turn into a fullscreen popup when loaded.
    /// Token semantics: the request id (`next_req_id`) is handed to the svn
    /// layer, which echoes it back on the notification. Only a notification
    /// whose token equals the pending one opens the popup / clears the error
    /// — a stale result for a superseded request (same file/revision asked
    /// twice in a row) would otherwise hijack the newer request.
    pending_fullscreen: Option<(u64, DiffSource)>,
    /// Token of an in-flight F5 reload of the open diff popup: its result
    /// replaces that popup's content instead of opening a new one
    reload_token: Option<u64>,
    /// Next token for a fullscreen diff request
    next_req_id: u64,
    /// Highest applied `svn status` request id; older results arriving
    /// out of order are dropped (a stale snapshot would overwrite newer
    /// state and its staged-pruning would silently unstale fresh paths)
    last_status_id: u64,
    /// Highest applied `svn log` request id, as above
    last_log_id: u64,
    /// File-content request in flight (`f` in a diff view): a second press
    /// before the answer arrives would stack a duplicate popup. The last
    /// element is the line to open the whole-file view at (the diff row
    /// the `f` came from); `None` keeps the top (F5 re-reads keep their
    /// scroll through `reload`, so they pass no anchor).
    pending_file: Option<(
        String,
        Option<u64>,
        crate::svn::models::FileOverlay,
        Option<u64>,
    )>,
    /// Request id of the active full-history search. Plain `svn log`
    /// requests issued before this search must not clear its results when
    /// they finish late.
    search_request_id: Option<u64>,
    /// Request id of the in-flight initial "my commits" scan
    mine_request_id: Option<u64>,
    /// Request id of the in-flight background older-own-commits prefetch
    mine_append_id: Option<u64>,
    /// Working-copy mutations currently queued/running. `q` is refused
    /// while this is non-zero so an in-flight commit/update is not killed
    /// by process exit mid-transaction.
    pending_mutations: usize,
    /// Labels/ids of mutations waiting behind the currently running one.
    /// The running label stays in `operation`/`operation_id`, so Ctrl+x
    /// cannot mistake a queued cleanup for the active commit and a stale
    /// cancel confirmation cannot hit a later job.
    mutation_queue: std::collections::VecDeque<(u64, String)>,
    /// Id of the currently running mutation
    operation_id: Option<u64>,
    next_mutation_id: u64,
    /// A switch succeeded / was queued and its post-switch `svn info` (the
    /// cache commit confirmations display) has not arrived yet.
    switching_until_info: bool,
    /// Post-switch `svn info` refreshes still in flight (more than one only
    /// when switches are queued back-to-back).
    pending_switch_refreshes: usize,
    /// FIFO of `svn add` batches in flight (mutations run serialized, so
    /// notifications arrive in issue order); a failed add un-stages its
    /// paths so they cannot poison the next commit
    pending_adds: std::collections::VecDeque<Vec<String>>,
    /// FIFO of `svn rm` batches in flight, mirroring `pending_adds`; a
    /// failed remove un-stages its paths the same way
    pending_removes: std::collections::VecDeque<Vec<String>>,
    /// `svn status -u` request in flight for the update preview; `u` is
    /// ignored until it finishes so repeated presses cannot stack popups.
    update_preview_pending: bool,
    /// Running working-copy mutation (label + start time), shown in the
    /// status bar so a long update/commit is not just a spinner.
    operation: Option<(String, Instant)>,
    /// Cached `svn auth` credentials (fetched once after `svn info`);
    /// `None` while the request is in flight or when it was never issued
    auth_creds: Option<Vec<Credential>>,
    /// Revision created by the last successful commit: its author is
    /// therefore this client's account, which lets `me` be learned when
    /// the credential cache reveals nothing
    learn_author_from: Option<u64>,
    /// The SVN author this client commits as, used by the commit-message
    /// picker to separate the user's own commits from everyone else's
    pub me: Option<String>,
    /// Non-modal shortcut hint panel (toggled by Ctrl+h)
    which_key: WhichKeyState,
}

impl App {
    pub fn new(cwd: PathBuf, svn: Svn, ctx: Context) -> Self {
        let mut status = StatusTab::new(&ctx);
        // Status paths are relative to the launch directory (re-rooted to
        // the working-copy root once `svn info` arrives): the tree reads
        // unversioned directories from disk relative to the same base.
        status.tree.set_root(cwd.clone());
        let log = LogComponent::new(&ctx);
        let patches = PatchesComponent::new(&ctx);
        let repo = RepoBrowser::new(&ctx);
        let ignore = IgnoreEditor::new(&ctx, cwd.clone());
        Self {
            svn,
            queue: ctx.queue.clone(),
            status,
            log,
            patches,
            repo,
            ignore,
            ctx,
            active_tab: Tab::Status,
            popups: Vec::new(),
            svn_info: None,
            svn_version: None,
            cwd,
            pending: 0,
            quitting: false,
            fatal_error: None,
            spinner_frame: Cell::new(0),
            pending_fullscreen: None,
            reload_token: None,
            next_req_id: 1,
            last_status_id: 0,
            last_log_id: 0,
            pending_file: None,
            search_request_id: None,
            mine_request_id: None,
            mine_append_id: None,
            pending_mutations: 0,
            mutation_queue: std::collections::VecDeque::new(),
            operation_id: None,
            next_mutation_id: 1,
            switching_until_info: false,
            pending_switch_refreshes: 0,
            pending_adds: std::collections::VecDeque::new(),
            pending_removes: std::collections::VecDeque::new(),
            update_preview_pending: false,
            operation: None,
            auth_creds: None,
            learn_author_from: None,
            me: None,
            which_key: WhichKeyState::new(),
        }
    }

    // ----- popup helpers -----

    fn push_popup(&mut self, popup: Popup) {
        self.popups.push(popup);
    }

    fn pop_popup(&mut self) {
        self.popups.pop();
    }

    /// Take the pending fullscreen diff request when the notification's
    /// token matches it; a stale or token-less (`None` = status-pane
    /// preview) notification leaves the pending request untouched.
    /// Also reports whether the request was an F5 reload of the open popup.
    fn take_pending_fullscreen(&mut self, req: Option<u64>) -> Option<(DiffSource, bool)> {
        if matches!(&self.pending_fullscreen, Some((id, _)) if Some(*id) == req) {
            // a reload's token is also recorded in `reload_token` (set only
            // together with `pending_fullscreen`), so this is exact
            let reload = self.reload_token.take() == req;
            self.pending_fullscreen.take().map(|(_, p)| (p, reload))
        } else {
            None
        }
    }

    /// The source of the diff popup on top of the stack, if it can be
    /// reloaded (F5). Static content (no source) yields `None`.
    /// Ask for the whole file behind a diff (`f`). One request at a time:
    /// a second press before the answer arrives would open a duplicate.
    fn request_file_content(
        &mut self,
        path: String,
        revision: Option<u64>,
        overlay: crate::svn::models::FileOverlay,
        anchor: Option<u64>,
    ) {
        if self.pending_file.is_some() {
            return;
        }
        self.pending_file = Some((path.clone(), revision, overlay, anchor));
        self.svn.file_content(&path, revision);
        self.pending += 1;
    }

    fn open_diff_source(&self) -> Option<DiffSource> {
        match self.popups.last() {
            Some(Popup::Diff(d)) => d.source.clone(),
            _ => None,
        }
    }

    /// Replace the content of the diff popup loaded from `source` in place,
    /// the topmost one when several match. Does nothing when it was closed.
    fn replace_open_diff(
        &mut self,
        source: &DiffSource,
        prepared: PreparedDiff,
        header: Vec<String>,
    ) {
        let target = self.popups.iter_mut().rev().find_map(|p| match p {
            Popup::Diff(d) if d.source.as_ref() == Some(source) => Some(d),
            _ => None,
        });
        if let Some(d) = target {
            d.reload(prepared, header);
        }
    }

    /// Deliver a loaded fullscreen diff: an F5 reload replaces the open
    /// popup (see `replace_open_diff`), anything else opens a new popup.
    fn deliver_diff(
        &mut self,
        reload: bool,
        source: DiffSource,
        title: String,
        prepared: PreparedDiff,
        header: Vec<String>,
    ) {
        if reload {
            self.replace_open_diff(&source, prepared, header);
        } else {
            self.show_diff_popup_prepared(source, title, prepared, header);
        }
    }

    fn show_error(&mut self, msg: String) {
        if msg.contains("operation cancelled") {
            self.show_info(
                "Operation cancelled. If the working copy reports a lock, press C (svn cleanup)."
                    .to_string(),
            );
            return;
        }
        let msg = match svn_error_hint(&msg) {
            Some(hint) => format!("{msg}\n{hint}"),
            None => msg,
        };
        let ctx = self.ctx.clone();
        self.push_popup(Popup::msg(&ctx, msg, true));
    }

    fn show_info(&mut self, msg: String) {
        let ctx = self.ctx.clone();
        self.push_popup(Popup::msg(&ctx, msg, false));
    }

    fn show_confirm(&mut self, message: String, action: ConfirmAction) {
        let ctx = self.ctx.clone();
        self.push_popup(Popup::confirm(&ctx, message, action));
    }

    fn show_output(&mut self, title: String, content: &str) {
        let ctx = self.ctx.clone();
        self.push_popup(Popup::output(&ctx, title, content));
    }

    fn show_diff_popup(
        &mut self,
        source: DiffSource,
        title: String,
        content: &str,
        header: Vec<String>,
    ) {
        let ctx = self.ctx.clone();
        let mut popup = DiffPopup::new(&ctx, title, content);
        popup.view.set_header(header);
        popup.source = Some(source);
        self.push_popup(Popup::Diff(popup));
    }

    /// Open a fullscreen diff popup for a diff already parsed on the svn
    /// worker thread (repository diffs only).
    fn show_diff_popup_prepared(
        &mut self,
        source: DiffSource,
        title: String,
        prepared: PreparedDiff,
        header: Vec<String>,
    ) {
        let ctx = self.ctx.clone();
        let mut popup = DiffPopup::new_prepared(&ctx, title, prepared);
        popup.view.set_header(header);
        popup.source = Some(source);
        self.push_popup(Popup::Diff(popup));
    }

    /// Re-run an svn-backed fullscreen diff under a fresh token; its result
    /// replaces the open popup (see `deliver_diff`). Shares the single
    /// in-flight fullscreen slot with the other diff requests.
    fn request_diff_reload(&mut self, source: DiffSource) {
        if self.pending_fullscreen.is_some() {
            return;
        }
        let id = self.next_req_id;
        self.next_req_id += 1;
        match &source {
            DiffSource::File(path) => self.svn.diff(path, Some(id)),
            DiffSource::Revision(rev, path) => {
                self.svn.revision_diff(*rev, path.as_deref(), Some(id))
            }
            DiffSource::RepositoryRevision {
                revision,
                action,
                path,
            } => self
                .svn
                .revision_diff_repo(*revision, *action, path, Some(id)),
            DiffSource::Range(from, to) => self.svn.range_diff(*from, *to, Some(id)),
            // patches and whole-file views never reach this path (see
            // `RefreshDiff`, which re-reads them directly)
            DiffSource::Patch(_) | DiffSource::Blob { .. } => return,
        }
        self.pending_fullscreen = Some((id, source));
        self.reload_token = Some(id);
        self.pending += 1;
    }

    /// Re-read a patch preview from disk into the open popup (F5).
    fn reload_patch_preview(&mut self, path: &std::path::Path) {
        match read_patch_content(path) {
            Ok(content) => {
                let header = patch_header(path, &content);
                let prepared = crate::svn::parser::parse_diff_content(&content);
                let source = DiffSource::Patch(path.to_path_buf());
                self.replace_open_diff(&source, prepared, header);
            }
            Err(e) => {
                self.show_error(e);
                // the file may be gone; drop it from the list (as the preview does)
                self.patches.refresh();
            }
        }
    }

    /// Full commit info of a log entry: revision, author, date, the
    /// complete message and the changed paths (scrollable popup). Shares
    /// the line building of the log tab's detail pane
    /// (`log::log_entry_lines`).
    fn show_commit_info(&mut self, entry: &LogEntry) {
        let lines = log::log_entry_lines(entry, &self.ctx.theme);
        let ctx = self.ctx.clone();
        self.push_popup(Popup::Output(OutputPopup::from_lines(
            &ctx,
            format!("Commit r{}", entry.revision),
            lines,
        )));
    }

    // ----- startup -----

    pub fn start(&mut self) {
        self.svn.check_info();
        self.svn.version();
        self.pending += 2;
    }

    // ----- event dispatch -----

    pub fn handle_input(&mut self, ev: &Event) -> Result<(), String> {
        // The hint panel is non-modal: any input hides it and then continues
        // through the normal dispatch. Ctrl+h toggles it globally, before
        // popups and text inputs get a chance to swallow/typing the key.
        if let Event::Key(k) = ev
            && key_match(k, KeyAction::ToggleWhichKey)
        {
            self.which_key.toggle();
            return Ok(());
        }
        self.which_key.hide();
        // Popups get the first chance; while one is open, tab interaction
        // is blocked entirely.
        if let Some(popup) = self.popups.last_mut() {
            popup.event(ev)?;
            // process popup actions (ClosePopup, Confirmed, ...)
            self.handle_queue_events();
            // Fatal errors: quit once the user dismissed the message
            if self.fatal_error.is_some() && self.popups.is_empty() {
                self.quitting = true;
            }
            return Ok(());
        }
        if self.fatal_error.is_some() {
            self.quitting = true;
            return Ok(());
        }

        // Active tab
        let consumed = match self.active_tab {
            Tab::Status => self.status.event(ev)?.consumed || self.status.handle_global_key(ev),
            Tab::Log => self.log.event(ev)?.consumed,
            Tab::Patches => self.patches.event(ev)?.consumed,
            Tab::Ignore => self.ignore.event(ev)?.consumed,
            Tab::Repo => self.repo.event(ev)?.consumed,
        };
        if consumed {
            return Ok(());
        }

        // App-level keys
        let Event::Key(k) = ev else {
            return Ok(());
        };
        if key_match(k, KeyAction::Quit) {
            if self.pending_mutations > 0 {
                self.show_info(
                    "A working-copy operation is still running — wait for it to finish before quitting"
                        .to_string(),
                );
            } else {
                self.quitting = true;
            }
        } else if key_match(k, KeyAction::Help) {
            let ctx = self.ctx.clone();
            self.push_popup(Popup::help(&ctx));
        } else if key_match(k, KeyAction::OpenFileFinder) {
            // routed through the queue like every other component request
            // (drained by `handle_queue_events` right after `handle_input`)
            self.queue.push(InternalEvent::OpenFileFinder);
        } else if key_match(k, KeyAction::SavePatch) {
            self.svn.create_patch();
            self.pending += 1;
        } else if key_match(k, KeyAction::CancelOperation) {
            self.request_cancel_operation();
        } else if key_match(k, KeyAction::CleanupWc) {
            // working-copy repair, not tied to the status view: a lock left
            // by an interrupted operation surfaces on whichever tab issued
            // it. Routed through the queue so the confirmation message is
            // built in the same place as every other confirmation.
            self.queue
                .push(InternalEvent::Confirm(ConfirmAction::Cleanup));
        } else if key_match(k, KeyAction::RepoInfo) {
            self.svn.repo_info();
            self.pending += 1;
        } else if key_match(k, KeyAction::SwitchTabStatus) {
            self.activate_tab(Tab::Status);
        } else if key_match(k, KeyAction::SwitchTabLog) {
            self.activate_tab(Tab::Log);
        } else if key_match(k, KeyAction::SwitchTabPatches) {
            self.activate_tab(Tab::Patches);
        } else if key_match(k, KeyAction::SwitchTabIgnore) {
            self.activate_tab(Tab::Ignore);
        } else if key_match(k, KeyAction::SwitchTabRepo) {
            self.activate_tab(Tab::Repo);
        }
        // Tab / Shift+Tab are pane-focus keys, handled per tab (status:
        // handle_global_key; log: its own event); they never switch tabs
        // — that's what 1/2/3 are for
        Ok(())
    }

    /// The shortcut context for the which-key panel. Popups take precedence
    /// (they are modal); otherwise it follows the active tab and its focused
    /// pane (including the commit input's modal message picker).
    fn which_key_context(&self) -> HintContext {
        if let Some(popup) = self.popups.last() {
            return match popup {
                Popup::Confirm(_) => HintContext::PopupConfirm,
                Popup::Msg(_) => HintContext::PopupMessage,
                Popup::Help(_) => HintContext::PopupHelp,
                Popup::Output(_) => HintContext::PopupOutput,
                Popup::Diff(_) => HintContext::PopupDiff,
                Popup::Blame(_) => HintContext::PopupBlame,
                Popup::FileLog(_) => HintContext::PopupFileLog,
                Popup::FileFinder(_) => HintContext::PopupFileFinder,
                Popup::LogSearch(_) => HintContext::PopupLogSearch,
                Popup::StatusFilter(_) => HintContext::PopupStatusFilter,
                Popup::Switch(_) => HintContext::PopupSwitch,
                Popup::ChangedPaths(_) => HintContext::PopupChangedPaths,
            };
        }
        match self.active_tab {
            Tab::Status => match self.status.focus {
                PaneFocus::Tree => HintContext::StatusTree,
                PaneFocus::Diff => HintContext::StatusDiff,
                PaneFocus::Commit => {
                    if self.status.commit.history_picker_open() {
                        HintContext::CommitHistory
                    } else {
                        HintContext::StatusCommit
                    }
                }
            },
            Tab::Log => match self.log.focus {
                log::LogPane::List => HintContext::LogList,
                log::LogPane::Detail => HintContext::LogDetail,
            },
            Tab::Patches => HintContext::Patches,
            Tab::Ignore => HintContext::IgnoreEditor,
            Tab::Repo => match self.repo.focus {
                repo::RepoPane::Tree => HintContext::RepoTree,
                repo::RepoPane::Preview => HintContext::RepoPreview,
            },
        }
    }

    /// Read-only availability snapshot for the which-key panel. Per-tab
    /// fields only carry the active context's state (tree state for Status,
    /// visible log rows for Log, patch entries for Patches) so predicates
    /// from one tab never leak into another; cross-tab fields (commit
    /// history / cancellable operation / ignore-clean) are always filled.
    fn which_key_state(&self) -> HintState {
        let mut state = HintState {
            has_commit_history: self.status.commit.has_history(),
            cancellable_operation: self.has_cancellable_operation(),
            ignore_clean: !self.ignore.is_dirty(),
            ..HintState::default()
        };
        match self.active_tab {
            Tab::Status => {
                state = self.status.tree.hint_state();
                state.has_commit_history = self.status.commit.has_history();
                state.cancellable_operation = self.has_cancellable_operation();
                state.ignore_clean = !self.ignore.is_dirty();
                state.has_diff = self.status.diff.has_content();
            }
            Tab::Log => {
                state.has_items = self.log.visible_len() > 0;
                state.has_selection = self.log.selection_entry().is_some();
            }
            Tab::Patches => {
                state.has_items = !self.patches.entries.is_empty();
                state.has_selection = self.patches.selection_entry().is_some();
            }
            Tab::Ignore | Tab::Repo => {}
        }
        state
    }

    /// Whether a currently running working-copy mutation can be cancelled
    /// (`svn update` / `switch` / `cleanup`, see `request_cancel_operation`).
    fn has_cancellable_operation(&self) -> bool {
        self.pending_mutations > 0
            && self
                .operation
                .as_ref()
                .is_some_and(|(label, _)| is_cancellable_label(label))
    }

    /// Switch the active tab; entering the patches tab reloads the list
    /// (a cheap local dir read) so it never shows stale entries. Entering
    /// the ignore tab likewise reloads the file from disk (refused while
    /// it holds unsaved edits).
    fn activate_tab(&mut self, tab: Tab) {
        self.active_tab = tab;
        if tab == Tab::Patches {
            self.patches.refresh();
        }
        if tab == Tab::Repo {
            self.repo.activate();
        }
        if tab == Tab::Ignore {
            self.ignore.reload();
        }
    }

    /// Called after every input event and after status updates.
    pub fn maybe_request_diff(&mut self) {
        if self.active_tab != Tab::Status {
            return;
        }
        if let Some(path) = self.status.maybe_request_diff() {
            // status-pane preview: no token, never opens a popup
            self.svn.diff(&path, None);
            self.pending += 1;
        }
    }

    pub fn tick(&mut self) {
        self.spinner_frame
            .set(self.spinner_frame.get().saturating_add(1));
    }

    /// Account for a working-copy mutation. Mutations are tracked
    /// separately from read-only requests so quitting can be deferred
    /// while a commit/update is in flight.
    fn begin_mutation(&mut self, label: &str) {
        let id = self.next_mutation_id;
        self.next_mutation_id = self.next_mutation_id.saturating_add(1);
        self.pending_mutations = self.pending_mutations.saturating_add(1);
        self.pending += 1;
        if self.operation.is_none() || self.pending_mutations == 1 {
            self.operation = Some((label.to_string(), Instant::now()));
            self.operation_id = Some(id);
        } else {
            self.mutation_queue.push_back((id, label.to_string()));
        }
    }

    /// A commit cannot safely be queued while a branch switch is pending,
    /// running, or waiting for its post-switch `svn info` refresh: it would
    /// execute on the new branch while the confirmation still shows the old
    /// one. Other queued mutations (e.g. auto-add before commit) are safe
    /// because the mutation worker runs them in issue order.
    fn switch_in_flight(&self) -> bool {
        self.operation
            .as_ref()
            .is_some_and(|(label, _)| label.starts_with("svn switch"))
            || self
                .mutation_queue
                .iter()
                .any(|(_, label)| label.starts_with("svn switch"))
    }

    fn commit_is_blocked(&self) -> bool {
        self.switching_until_info || self.pending_switch_refreshes > 0 || self.switch_in_flight()
    }

    /// `Ctrl+x`: cancel only operations that are safe to abort. Commits and
    /// patch applications must run to completion; queued-but-not-started
    /// jobs cannot be targeted yet (the mutation queue is FIFO).
    fn request_cancel_operation(&mut self) {
        if self.pending_mutations == 0 {
            self.show_info("No working-copy operation is running".to_string());
            return;
        }
        let Some((label, _)) = &self.operation else {
            self.show_info("No cancellable operation is running".to_string());
            return;
        };
        if !is_cancellable_label(label) {
            self.show_info(format!(
                "{label} cannot be cancelled safely — wait for it to finish"
            ));
            return;
        }
        let Some(id) = self.operation_id else {
            self.show_info("No cancellable operation is running".to_string());
            return;
        };
        self.queue
            .push(InternalEvent::Confirm(ConfirmAction::CancelOperation(id)));
    }

    // ----- queue events (pushed by components) -----

    pub fn handle_queue_events(&mut self) {
        for ev in self.queue.drain() {
            self.handle_internal(ev);
        }
    }

    fn handle_internal(&mut self, ev: InternalEvent) {
        match ev {
            InternalEvent::Update(flags) => {
                // ALL = STATUS | LOG, so a plain `contains` covers it
                if flags.contains(NeedsUpdate::STATUS) {
                    self.svn.status();
                    self.pending += 1;
                }
                if flags.contains(NeedsUpdate::LOG) {
                    if let Some(author) = self.log.my_author().map(str::to_owned) {
                        self.start_mine_log(author);
                    } else {
                        self.request_plain_log(HISTORY_SCAN_LEN);
                    }
                }
            }
            InternalEvent::ShowInfoMsg(msg) => self.show_info(msg),
            InternalEvent::OpenHelp => {
                let ctx = self.ctx.clone();
                self.push_popup(Popup::help(&ctx));
            }
            InternalEvent::ClosePopup => self.pop_popup(),
            InternalEvent::OpenCommit => {
                self.status.set_focus(crate::status::PaneFocus::Commit);
                self.status.commit.focus();
            }
            InternalEvent::OpenLogSearch => {
                let ctx = self.ctx.clone();
                let current = self.log.filter().to_string();
                self.push_popup(Popup::log_search(&ctx, &current));
            }
            InternalEvent::LogSearchInput(text) => {
                // Esc closing an unchanged pre-filled popup re-sends the
                // current filter: a no-op that must NOT drop an active
                // server-side search (entries that only matched via
                // changed paths would vanish from the list)
                if text != self.log.filter() {
                    // while server-side search results are shown the live
                    // filter is ignored; drop search mode so typing in the
                    // popup filters what is on screen again
                    let was_searching = self.log.search_pattern().is_some();
                    self.log.clear_search();
                    self.log.set_filter(text);
                    if was_searching {
                        // the entries are non-contiguous search results;
                        // reload the plain log so pagination cannot append
                        // pages onto a gapped, fake full history
                        self.request_plain_log(HISTORY_SCAN_LEN);
                    }
                }
            }
            InternalEvent::OpenStatusFilter => {
                let ctx = self.ctx.clone();
                let current = self.status.tree.filter().to_string();
                self.push_popup(Popup::status_filter(&ctx, &current));
            }
            InternalEvent::StatusFilterInput(text) => {
                self.status.tree.set_filter(text);
            }
            InternalEvent::ToggleMyCommits => {
                if self.log.my_author().is_some() {
                    self.request_plain_log(HISTORY_SCAN_LEN);
                } else if let Some(author) = self.me.clone() {
                    self.start_mine_log(author);
                } else {
                    self.show_info(MSG.unknown_author.to_string());
                }
            }
            InternalEvent::SearchLog(pattern) => {
                // a full-history search replaces the mine view and its
                // in-flight initial/prefetch requests
                self.cancel_mine_log();
                self.log.set_search_active(pattern.clone());
                self.search_request_id = Some(self.svn.log_search(&pattern));
                self.pending += 1;
            }
            InternalEvent::LogLoadMore => {
                if self.log.my_author().is_some() {
                    self.request_mine_prefetch();
                } else {
                    let oldest = self.log.entries.last().map(|e| e.revision).unwrap_or(1);
                    if oldest > 1 {
                        self.svn.log_more(oldest, 50);
                        self.pending += 1;
                    }
                }
            }
            InternalEvent::FileLogLoadMore {
                path,
                before_rev,
                stop_on_copy,
            } => {
                if before_rev > 1 {
                    self.svn.file_log_more_opts(
                        &path,
                        before_rev,
                        crate::components::file_log::FILE_LOG_PAGE,
                        stop_on_copy,
                    );
                    self.pending += 1;
                }
            }
            InternalEvent::ReloadFileLog { path, stop_on_copy } => {
                self.svn.file_log_opts(
                    &path,
                    crate::components::file_log::FILE_LOG_PAGE,
                    stop_on_copy,
                );
                self.pending += 1;
            }
            InternalEvent::ShowCommitInfo(entry) => {
                self.show_commit_info(&entry);
            }
            InternalEvent::OpenChangedPaths(rev, paths) => {
                let ctx = self.ctx.clone();
                self.push_popup(Popup::changed_paths(&ctx, rev, paths));
            }
            InternalEvent::Confirm(action) => {
                if matches!(action, ConfirmAction::Commit { .. }) && self.commit_is_blocked() {
                    self.show_error(MSG.commit_busy.to_string());
                    return;
                }
                let message = match &action {
                    ConfirmAction::Commit { message, paths } => {
                        if message.trim().is_empty() {
                            self.show_error("Commit message is empty".to_string());
                            return;
                        }
                        // Refuse to commit with an empty commit set: without
                        // explicit targets `svn commit` would sweep up every
                        // change in the working copy, which is too easy to
                        // trigger by accident.
                        if paths.is_empty() && self.status.tree.staged_count() == 0 {
                            self.show_error(MSG.commit_nothing_staged.to_string());
                            return;
                        }
                        self.commit_confirm_message(message, paths)
                    }
                    ConfirmAction::Revert(paths) => {
                        let targets: Vec<(char, String)> = paths
                            .iter()
                            .map(|p| (self.status.tree.status_char(p), p.clone()))
                            .collect();
                        // Reverting a scheduled add ('A') is not a revert to
                        // a previous version: svn only un-schedules the add.
                        // The generic "discards modifications" warning reads
                        // as "your new file will be deleted" and hides the
                        // only way to undo a mistaken `svn add`.
                        let headline = if !targets.is_empty()
                            && targets.iter().all(|(status, _)| *status == 'A')
                        {
                            MSG.undo_add_confirm
                        } else {
                            MSG.revert_confirm
                        };
                        format!("{headline}\n\nFiles:\n{}", file_list_lines(&targets))
                    }
                    ConfirmAction::Update => format!(
                        "{}\nWorking copy: {}",
                        MSG.update_confirm,
                        self.working_copy_label()
                    ),
                    ConfirmAction::Cleanup => format!(
                        "{}\nWorking copy: {}",
                        MSG.cleanup_confirm,
                        self.working_copy_label()
                    ),
                    ConfirmAction::CancelOperation(_) => {
                        let label = self
                            .operation
                            .as_ref()
                            .map(|(l, _)| l.as_str())
                            .unwrap_or("operation");
                        format!(
                            "Cancel the running {label}?\nThe working copy may need `svn cleanup` (C) afterwards."
                        )
                    }
                    ConfirmAction::Switch(target) => {
                        let current = self.svn_info.as_ref().map(|i| i.branch_label().to_string());
                        match current {
                            Some(c) if !c.is_empty() => {
                                format!("{}\nCurrent: {c}\nTarget: {target}", MSG.switch_confirm)
                            }
                            _ => format!("{}\nTarget: {target}", MSG.switch_confirm),
                        }
                    }
                    ConfirmAction::UpdateToRevision(rev) => format!(
                        "{} (r{rev})\nWorking copy: {}",
                        MSG.update_to_rev_confirm,
                        self.working_copy_label()
                    ),
                    ConfirmAction::ApplyPatch(path) => {
                        format!("{}\n{}", MSG.apply_patch_confirm, patch_name(path))
                    }
                    ConfirmAction::DeletePatch(path) => {
                        format!("{}\n{}", MSG.delete_patch_confirm, patch_name(path))
                    }
                };
                self.show_confirm(message, action);
            }
            InternalEvent::Confirmed(action) => {
                self.perform_confirmed(action);
            }
            InternalEvent::SwitchTab(tab) => {
                self.activate_tab(tab);
            }
            InternalEvent::RefreshStatus => {
                self.svn.status();
                self.pending += 1;
            }
            InternalEvent::RequestUpdatePreview => {
                if self.update_preview_pending {
                    return;
                }
                self.update_preview_pending = true;
                self.svn.remote_status();
                self.pending += 1;
            }
            InternalEvent::OpenSwitch => {
                let ctx = self.ctx.clone();
                let current = self
                    .svn_info
                    .as_ref()
                    .map(|i| i.branch.clone())
                    .unwrap_or_default();
                self.push_popup(Popup::switch(&ctx, &current));
                self.svn.switch_targets();
                self.pending += 1;
            }
            InternalEvent::RequestFileContent {
                path,
                revision,
                overlay,
                anchor,
            } => self.request_file_content(path, revision, overlay, anchor),
            InternalEvent::RefreshDiff => match self.open_diff_source() {
                // a patch is a file on disk: re-read it, like the preview
                Some(DiffSource::Patch(path)) => self.reload_patch_preview(&path),
                // a whole-file view: re-read the file (replaces in place);
                // no anchor — the reload keeps the current scroll position
                Some(DiffSource::Blob {
                    path,
                    revision,
                    overlay,
                }) => self.request_file_content(path, revision, overlay, None),
                Some(source) => self.request_diff_reload(source),
                None => {}
            },
            InternalEvent::AddFiles(paths) => {
                if !paths.is_empty() {
                    // remembered (the full staged set) so a failed add can
                    // un-stage its paths; the command itself gets collapsed
                    // targets — svn rejects a batch that names both a new
                    // dir and its children (E200009)
                    self.pending_adds.push_back(paths.clone());
                    self.svn.add(&self.status.tree.collapse_add_targets(&paths));
                    self.begin_mutation("svn add");
                }
            }
            InternalEvent::RemoveFiles(paths) => {
                if !paths.is_empty() {
                    // remembered so a failed remove can un-stage its
                    // paths (mutations run serialized: results arrive
                    // in order)
                    self.pending_removes.push_back(paths.clone());
                    self.svn.remove(&paths);
                    self.begin_mutation("svn rm");
                }
            }
            InternalEvent::RequestFileDiff => {
                // one fullscreen diff at a time: a second request while
                // one is in flight would orphan the first (its result
                // would be silently discarded), so ignore it entirely
                if self.pending_fullscreen.is_some() {
                    return;
                }
                if let (Some(path), true) = (
                    self.status.tree.selection_path(),
                    self.status.tree.selection_entry().is_some(),
                ) {
                    let id = self.next_req_id;
                    self.next_req_id += 1;
                    self.pending_fullscreen = Some((id, DiffSource::File(path.clone())));
                    self.svn.diff(&path, Some(id));
                    self.pending += 1;
                }
            }
            InternalEvent::RequestBlame(path) => {
                // Reject only paths known to be unversioned (status '?');
                // files from the finder / file log have no status entry at
                // all and are versioned by construction, so blame proceeds.
                if self.status.tree.status_char(&path) == '?' {
                    self.show_error("svn blame: file is not under version control".to_string());
                } else {
                    let ctx = self.ctx.clone();
                    self.push_popup(Popup::blame(&ctx, &path));
                    self.svn.blame(&path);
                    self.pending += 1;
                }
            }
            InternalEvent::RequestRevisionDiff(rev, path) => {
                // single in-flight fullscreen slot (see RequestFileDiff)
                if self.pending_fullscreen.is_some() {
                    return;
                }
                let id = self.next_req_id;
                self.next_req_id += 1;
                self.pending_fullscreen = Some((id, DiffSource::Revision(rev, path.clone())));
                self.svn.revision_diff(rev, path.as_deref(), Some(id));
                self.pending += 1;
            }
            InternalEvent::RequestRepositoryPathDiff {
                revision,
                action,
                path,
            } => {
                if self.pending_fullscreen.is_some() {
                    return;
                }
                let id = self.next_req_id;
                self.next_req_id += 1;
                let source = DiffSource::RepositoryRevision {
                    revision,
                    action,
                    path: path.clone(),
                };
                self.pending_fullscreen = Some((id, source));
                self.svn
                    .revision_diff_repo(revision, action, &path, Some(id));
                self.pending += 1;
            }
            InternalEvent::RequestRangeDiff(revs) => {
                // single in-flight fullscreen slot (see RequestFileDiff)
                if self.pending_fullscreen.is_some() {
                    return;
                }
                if let (Some(&from), Some(&to)) = (revs.iter().min(), revs.iter().max()) {
                    let id = self.next_req_id;
                    self.next_req_id += 1;
                    self.pending_fullscreen = Some((id, DiffSource::Range(from, to)));
                    self.svn.range_diff(from, to, Some(id));
                    self.pending += 1;
                }
            }
            InternalEvent::ShowConflictDetails(path) => {
                self.svn.conflict_details(&path);
                self.pending += 1;
            }
            InternalEvent::RequestFileHistory => {
                if let Some(path) = self.status.tree.selection_path() {
                    // A plain directory has no status entry but is versioned
                    // by construction; reject only known-unversioned paths.
                    if self
                        .status
                        .tree
                        .selection_entry()
                        .is_some_and(|e| e.status == '?')
                    {
                        self.show_error("svn log: path is not under version control".to_string());
                    } else {
                        self.open_file_history(&path);
                    }
                }
            }
            InternalEvent::OpenFileHistory(path) => {
                self.open_file_history(&path);
            }
            InternalEvent::OpenFileFinder => {
                let ctx = self.ctx.clone();
                self.push_popup(Popup::file_finder(&ctx));
                self.svn.list_files();
                self.pending += 1;
            }
            InternalEvent::RepoLoad(url) => {
                self.svn.repo_list(&url);
                self.pending += 1;
            }
            InternalEvent::RepoPreview(url) => {
                self.svn.repo_cat(&url);
                self.pending += 1;
            }
            InternalEvent::RepoLog(url) => {
                self.svn.repo_log(&url);
                self.pending += 1;
            }
            InternalEvent::PreviewPatch(path) => {
                // a patch file IS a unified diff: reuse the diff popup
                // (syntax highlighting + search) with the name as header
                match read_patch_content(&path) {
                    Ok(content) => {
                        let name = patch_name(&path);
                        let header = patch_header(&path, &content);
                        let title = format!("Patch: {name}");
                        self.show_diff_popup(DiffSource::Patch(path), title, &content, header);
                    }
                    Err(e) => {
                        self.show_error(e);
                        // the file may be gone; drop it from the list
                        self.patches.refresh();
                    }
                }
            }
        }
    }

    /// Push the file-history popup and load its log asynchronously.
    fn open_file_history(&mut self, path: &str) {
        let ctx = self.ctx.clone();
        self.push_popup(Popup::file_log(&ctx, path));
        self.svn
            .file_log(path, crate::components::file_log::FILE_LOG_PAGE);
        self.pending += 1;
    }

    /// Directory whose `.svnignore` applies: the working-copy root once
    /// `svn info` has reported it, else the launch directory (the status
    /// paths are launch-relative, so a subdir launch must still filter
    /// against the root's rules with the right prefix).
    fn ignore_root(&self) -> PathBuf {
        self.svn_info
            .as_ref()
            .map(|i| PathBuf::from(i.wc_root.as_str()))
            .filter(|p| !p.as_os_str().is_empty())
            .unwrap_or_else(|| self.cwd.clone())
    }

    /// The working-copy label shown in the status bar / update
    /// confirmations: the path from `svn info` when loaded, otherwise the
    /// directory the app was started in.
    fn working_copy_label(&self) -> String {
        self.svn_info
            .as_ref()
            .map(|i| i.wc_root.as_str())
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| self.cwd.to_str().unwrap_or("?"))
            .to_string()
    }

    /// The commit confirmation message: target branch, the files that will
    /// be committed, and the commit message.
    fn commit_confirm_message(&self, message: &str, paths: &[String]) -> String {
        let branch = self
            .svn_info
            .as_ref()
            .map(|i| i.branch_label().to_string())
            .unwrap_or_else(|| "(unknown branch)".to_string());
        // what will actually be committed mirrors `perform_confirmed`:
        // explicit paths > staged set (an empty staged set is refused
        // before this popup is ever shown), expanded with the scheduled-add
        // ancestors/descendants the commit will include
        let base: Vec<String> = if !paths.is_empty() {
            paths.to_vec()
        } else {
            self.status.tree.staged.iter().cloned().collect()
        };
        let targets: Vec<(char, String)> = self.status.tree.expanded_commit_targets(&base);
        let what = format!("{} ({} files)", MSG.commit_staged, targets.len());
        let mut out = format!("{what}\nTarget branch: {branch}\n");
        if !targets.is_empty() {
            out.push_str("\nFiles:\n");
            out.push_str(&file_list_lines(&targets));
        }
        out.push_str(&format!("\n\"{}\"", message.trim()));
        out
    }

    fn perform_confirmed(&mut self, action: ConfirmAction) {
        match action {
            ConfirmAction::Commit { message, mut paths } => {
                if self.commit_is_blocked() {
                    self.show_error(MSG.commit_busy.to_string());
                    return;
                }
                let from_staged = paths.is_empty();
                if from_staged {
                    paths = self.status.tree.staged.iter().cloned().collect();
                }
                // last-line guard: never hand svn an empty target list,
                // which would commit every change in the working copy
                if paths.is_empty() {
                    self.show_error(MSG.commit_nothing_staged.to_string());
                    return;
                }
                // pull in scheduled-add ancestors (svn rejects the commit
                // with E200009 when a file under a newly added directory is
                // committed without the directory) and the descendants of
                // staged added directories (they would be stranded by the
                // --depth empty below)
                paths = self.status.tree.expand_commit_paths(&paths);
                // a directory target must commit only its own changes:
                // --depth empty keeps unlisted descendants out of the
                // commit (file targets are unaffected by it)
                let depth_empty = from_staged && self.status.tree.any_dir(&paths);
                self.svn.commit(&message, &paths, depth_empty);
                self.begin_mutation("svn commit");
            }
            ConfirmAction::Revert(paths) => {
                let recursive = self.status.tree.revert_recursive_paths(&paths);
                self.svn.revert_targets(&paths, &recursive);
                self.begin_mutation("svn revert");
            }
            ConfirmAction::Update => {
                self.svn.update();
                self.begin_mutation("svn update");
            }
            ConfirmAction::Cleanup => {
                // repair the whole working copy, not just the start
                // directory: the confirmation names the wc root, and a
                // lock left in a sibling subtree must go too (no info yet →
                // fall back to the start directory)
                let root = self.svn_info.as_ref().map(|i| i.wc_root.as_str());
                self.svn.cleanup(root);
                self.begin_mutation("svn cleanup");
            }
            ConfirmAction::CancelOperation(id) => {
                // Re-check at execution time: the job may have finished (or
                // been replaced) while the confirmation popup was open, so
                // a stale confirmation must not signal a later commit.
                let cancellable = self.operation_id == Some(id)
                    && self.pending_mutations > 0
                    && self
                        .operation
                        .as_ref()
                        .is_some_and(|(label, _)| is_cancellable_label(label));
                if !cancellable {
                    self.show_info("The operation already finished".to_string());
                } else if self.svn.cancel() {
                    self.show_info("Cancelling the running operation...".to_string());
                } else {
                    self.show_info("The operation already finished".to_string());
                }
            }
            ConfirmAction::Switch(target) => {
                self.switching_until_info = true;
                self.svn.switch(&target);
                self.begin_mutation("svn switch");
            }
            ConfirmAction::UpdateToRevision(rev) => {
                self.svn.update_to_revision(rev);
                self.begin_mutation("svn update -r");
            }
            ConfirmAction::ApplyPatch(path) => {
                self.svn.apply_patch(&path);
                self.begin_mutation("svn patch");
            }
            ConfirmAction::DeletePatch(path) => {
                let name = patch_name(&path);
                match std::fs::remove_file(&path) {
                    Ok(()) => self.show_info(format!("{}: {name}", MSG.patch_deleted)),
                    Err(e) => self.show_error(format!("cannot delete {name}: {e}")),
                }
                self.patches.refresh();
            }
        }
    }

    /// Save a whole-working-copy diff as a timestamped patch file. This is
    /// a snapshot: the working copy is left untouched. An empty diff (clean
    /// working copy) only shows an info message — no file is written.
    fn save_patch(&mut self, diff: &[u8]) {
        if diff.iter().all(u8::is_ascii_whitespace) {
            self.show_info(MSG.patch_nothing_to_save.to_string());
            return;
        }
        let dir = self.patches.dir().to_path_buf();
        if let Err(e) = std::fs::create_dir_all(&dir) {
            self.show_error(format!("cannot create {}: {e}", dir.display()));
            return;
        }
        let path = patches::fresh_patch_path(&dir, SystemTime::now());
        let name = patch_name(&path);
        match std::fs::write(&path, diff) {
            Ok(()) => {
                self.show_info(format!("{}: {name}", MSG.patch_saved));
                self.patches.refresh();
            }
            Err(e) => self.show_error(format!("cannot write {}: {e}", path.display())),
        }
    }

    /// Drop any in-flight "my commits" requests and leave that view.
    fn cancel_mine_log(&mut self) {
        self.mine_request_id = None;
        self.mine_append_id = None;
        self.log.clear_mine();
    }

    /// Issue a plain `svn log` reload, superseding any mine/search mode.
    fn request_plain_log(&mut self, limit: usize) {
        self.cancel_mine_log();
        self.svn.log(limit);
        self.pending += 1;
    }

    /// Start (or restart) the latest-N my-commits scan for `author`.
    fn start_mine_log(&mut self, author: String) {
        self.cancel_mine_log();
        // a stale full-history result would mismatch the cleared search
        // pattern anyway; forget its request id as well
        self.search_request_id = None;
        self.log.begin_mine(author.clone());
        let id = self
            .svn
            .log_mine_recent(&author, crate::components::log::MY_LOG_RECENT);
        self.mine_request_id = Some(id);
        self.pending += 1;
    }

    /// Start the next background batch of older own commits, if the
    /// component has a cursor and no request/buffer already pending.
    fn request_mine_prefetch(&mut self) {
        if self.mine_append_id.is_some() {
            return;
        }
        let Some((author, before_rev)) = self.log.begin_mine_prefetch() else {
            return;
        };
        let id = self
            .svn
            .log_mine_more(&author, before_rev, crate::components::log::MY_LOG_PAGE);
        self.mine_append_id = Some(id);
        self.pending += 1;
    }

    // ----- async results -----

    pub fn handle_async(&mut self, notif: AsyncSvnNotification) {
        self.pending = self.pending.saturating_sub(1);
        if matches!(
            &notif,
            AsyncSvnNotification::Add(_)
                | AsyncSvnNotification::Remove(_)
                | AsyncSvnNotification::Revert(_)
                | AsyncSvnNotification::Update(_)
                | AsyncSvnNotification::UpdateToRevision(_)
                | AsyncSvnNotification::Commit(_)
                | AsyncSvnNotification::Cleanup(_)
                | AsyncSvnNotification::Switch(_)
                | AsyncSvnNotification::ApplyPatch(_)
        ) {
            self.pending_mutations = self.pending_mutations.saturating_sub(1);
            if self.pending_mutations == 0 {
                self.operation = None;
                self.operation_id = None;
                self.mutation_queue.clear();
            } else if let Some((id, label)) = self.mutation_queue.pop_front() {
                self.operation = Some((label, Instant::now()));
                self.operation_id = Some(id);
            }
        }
        match notif {
            AsyncSvnNotification::Version(result) => {
                // check_info fails fatally on its own when svn is missing;
                // a version-query failure alone is not fatal
                if let Ok(text) = result {
                    let ver = crate::svn::parser::parse_version(&text);
                    self.svn_version = ver.map(|(a, b, c)| format!("{a}.{b}.{c}"));
                    let ok = ver.is_some_and(|v| {
                        crate::svn::parser::version_at_least(v, crate::svn::MIN_SVN_VERSION)
                    });
                    if !ok {
                        let (a, b, c) = crate::svn::MIN_SVN_VERSION;
                        self.show_error(format!(
                            "svn client is too old: found {}, need >= {a}.{b}.{c}\n\
                             (svn log --search needs 1.8, svn patch needs 1.7)\n\
                             svnui may misbehave; please upgrade subversion",
                            ver.map(|(a, b, c)| format!("{a}.{b}.{c}"))
                                .unwrap_or_else(|| format!("unparseable {:?}", text.trim())),
                        ));
                    }
                }
            }
            AsyncSvnNotification::Info(result) => match result {
                Ok(info) => {
                    // The CLI accepts any directory inside a working copy,
                    // but all status/log paths are relative to the *working
                    // copy root*. Re-root once here so the tree, the
                    // `.svnignore` file and the confirmation labels all use
                    // the same directory. The `.svn` probe also keeps tests
                    // with synthetic info from switching away from their
                    // temporary repository.
                    if !info.wc_root.is_empty() {
                        let root = PathBuf::from(&info.wc_root);
                        if root != self.cwd && root.join(".svn").is_dir() {
                            self.svn.set_cwd(root.clone());
                            self.cwd = root;
                        }
                    }
                    self.svn_info = Some(info);
                    // the working-copy root is only known here; re-point
                    // the ignore editor (launched from a subdir, it may
                    // have been editing the wrong .svnignore) and the
                    // tree's on-disk expansion base
                    self.ignore.set_root(&self.ignore_root());
                    self.status.tree.set_root(self.cwd.clone());
                    self.svn.status();
                    self.svn.log(HISTORY_SCAN_LEN);
                    // cached credentials: the realm→host match needs the
                    // repository URL, so this cannot run before the info
                    self.svn.auth();
                    self.pending += 3;
                    // credentials may have arrived first (tests, races)
                    self.resolve_me();
                }
                Err(e) => {
                    let msg = format!("{}\n{e}", MSG.no_working_copy);
                    self.fatal_error = Some(msg.clone());
                    self.show_error(msg);
                }
            },
            AsyncSvnNotification::Auth(result) => {
                // a failed `svn auth` (svn < 1.9 has no such subcommand, or
                // an unreadable cache) is not a user-visible error: the
                // picker simply cannot tell own from other commits
                self.auth_creds = Some(result.unwrap_or_default());
                self.resolve_me();
            }
            AsyncSvnNotification::Status(id, result) => {
                // two concurrent `svn status` runs can finish out of
                // order; an older snapshot must not overwrite newer state
                // (its staged-pruning would silently drop paths that were
                // staged against the newer data)
                if id < self.last_status_id {
                    return;
                }
                self.last_status_id = id;
                match result {
                    Ok(entries) => {
                        // reloaded on every refresh, so edits to the file
                        // take effect without restarting the TUI; patterns
                        // are relative to the wc root, entries to the cwd
                        let root = self.ignore_root();
                        let ignore = crate::ignore_filter::IgnoreFilter::load_for(&root, &self.cwd);
                        self.status.update_status(entries, ignore.as_ref());
                        self.maybe_request_diff();
                    }
                    Err(e) => {
                        // leave the tree out of its Loading state
                        self.status.tree.pending = false;
                        self.show_error(format!("svn status: {e}"));
                    }
                }
            }
            AsyncSvnNotification::RemoteStatus(result) => {
                self.update_preview_pending = false;
                match result {
                    Ok(status) => {
                        let local_rev = self.svn_info.as_ref().map(|i| i.revision);
                        let msg =
                            update_preview_message(&status, &self.working_copy_label(), local_rev);
                        self.show_confirm(msg, ConfirmAction::Update);
                    }
                    Err(e) => {
                        // offline/auth failure must not dead-end the update:
                        // show the reason and let the user decide.
                        self.show_confirm(
                            format!(
                                "Could not read remote status:\n{e}\n\nRun svn update anyway?\nWorking copy: {}",
                                self.working_copy_label()
                            ),
                            ConfirmAction::Update,
                        );
                    }
                }
            }
            AsyncSvnNotification::RepoInfo(result) => match result {
                Ok(pair) => {
                    let (local, head) = *pair;
                    let lines = repo_info::repo_info_lines(
                        &local,
                        head.as_ref(),
                        &self.status.tree.changed_files(),
                        self.status.tree.staged_count(),
                        self.svn_version.as_deref(),
                        &self.ctx.theme,
                    );
                    let ctx = self.ctx.clone();
                    self.push_popup(Popup::Output(OutputPopup::from_lines(
                        &ctx,
                        "Repo info".to_string(),
                        lines,
                    )));
                }
                Err(e) => self.show_error(format!("svn info: {e}")),
            },
            AsyncSvnNotification::Diff { path, req, result } => match result {
                Ok(prepared) => {
                    // the token guarantees the pending request is this one,
                    // so its payload carries the title; file diffs have no
                    // associated commit, hence no header. The common
                    // status-pane preview (req None) takes the payload by
                    // move; only a fullscreen diff clones before installing
                    // the pane copy.
                    let fullscreen = self.take_pending_fullscreen(req);
                    if let Some((DiffSource::File(p), reload)) = fullscreen {
                        self.status.apply_diff(&path, prepared.clone());
                        self.deliver_diff(
                            reload,
                            DiffSource::File(p.clone()),
                            p,
                            prepared,
                            Vec::new(),
                        );
                    } else {
                        self.status.apply_diff(&path, prepared);
                    }
                }
                Err(e) => {
                    self.take_pending_fullscreen(req);
                    // a failed status-pane preview (no token) must not
                    // leave the diff panel on "Loading…" forever; the dedup
                    // key stays armed so the failure cannot auto-retry into
                    // an endless spawn loop (see `StatusTab::diff_failed`)
                    if req.is_none() {
                        self.status.diff_failed(&path);
                    }
                    // identical repeated failures must not pile up one Msg
                    // popup per svn round-trip
                    let msg = format!("svn diff {path}: {e}");
                    if !matches!(self.popups.last(), Some(Popup::Msg(m)) if m.message == msg) {
                        self.show_error(msg);
                    }
                }
            },
            AsyncSvnNotification::Log(id, result) => {
                // out-of-order completion (as on `Status`): an older plain
                // `svn log` must not clear_search + overwrite the newer
                // list — e.g. full-history search results on screen
                if id < self.last_log_id {
                    return;
                }
                // A plain log issued before the active search may finish
                // after it started (large repo / startup): it must not
                // discard the search state, or the later LogSearch result
                // would be dropped as "stale". A plain log issued *after*
                // the search (refresh) still supersedes it.
                if let Some(search_id) = self.search_request_id {
                    if id < search_id {
                        return;
                    }
                    self.search_request_id = None;
                }
                // Same rule for "my commits": an older plain log must not
                // overwrite the pending/loaded filtered view; a newer one
                // (branch switch, refresh, full reload) supersedes it.
                if let Some(mine_id) = self.mine_request_id {
                    if id < mine_id {
                        return;
                    }
                    self.mine_request_id = None;
                    self.mine_append_id = None;
                    self.log.clear_mine();
                } else if self.log.my_author().is_some() {
                    self.mine_append_id = None;
                    self.log.clear_mine();
                }
                self.last_log_id = id;
                match result {
                    Ok(entries) => {
                        // keep the commit input's Tab picker stocked with the
                        // most recent commit messages (and their authors, so
                        // the picker can put the user's own commits first)
                        let history: Vec<HistoryEntry> = entries
                            .iter()
                            .map(|e| HistoryEntry {
                                message: e.summary(),
                                author: e.author.clone(),
                            })
                            .filter(|h| !h.message.is_empty())
                            .collect();
                        self.status.commit.set_history(history);
                        // a log page containing our own new commit is the
                        // most reliable identity signal there is
                        self.learn_author(&entries);
                        self.log.clear_search();
                        self.log.update(entries);
                        self.resolve_me();
                    }
                    Err(e) => {
                        // leave the log tab out of its Loading state (the
                        // status error arm does the same for the tree)
                        self.log.fail_load();
                        self.show_error(format!("svn log: {e}"));
                    }
                }
            }
            AsyncSvnNotification::LogMine { id, result } => {
                if self.mine_request_id != Some(id) {
                    return;
                }
                self.mine_request_id = None;
                // marks this request as the newest applied whole-list
                // title page so older plain log responses are dropped
                self.last_log_id = id;
                match result {
                    Ok(page) => {
                        self.log.update_mine(page);
                        // prefetch the next 20 own commits right away in the
                        // background; they stay hidden until the bottom
                        self.request_mine_prefetch();
                    }
                    Err(e) => {
                        self.log.fail_mine_load();
                        self.show_error(format!("svn log: {e}"));
                    }
                }
            }
            AsyncSvnNotification::LogMineAppend { id, result } => {
                if self.mine_append_id != Some(id) {
                    return;
                }
                self.mine_append_id = None;
                if self.log.my_author().is_none() {
                    return;
                }
                match result {
                    Ok(page) => self.log.update_mine_prefetch(page),
                    Err(e) => {
                        if e.contains("E195012") {
                            self.log.mark_mine_exhausted();
                        } else {
                            self.log.fail_mine_prefetch();
                            self.show_error(format!("svn log: {e}"));
                        }
                    }
                }
            }
            AsyncSvnNotification::LogSearch { pattern, result } => {
                // one thread per op: results can arrive out of order, and
                // a full-history search is usually slower than a plain
                // `log -l 100`. A result whose pattern no longer matches the
                // active search (refresh/Esc or a newer search superseded
                // it) must not overwrite the current list.
                if self.log.search_pattern() != Some(pattern.as_str()) {
                    return;
                }
                match result {
                    Ok(entries) => self.log.update(entries),
                    Err(e) => {
                        // the search did not happen; don't leave the list in
                        // "unfiltered server results" mode
                        self.search_request_id = None;
                        self.log.clear_search();
                        self.show_error(format!("svn log --search: {e}"));
                    }
                }
            }
            AsyncSvnNotification::LogAppend { before_rev, result } => {
                // apply only if the list is still exactly where the request
                // was issued from; a search/mine/refresh in between makes
                // this stale (appending old pages into filtered results
                // corrupts the list — they pass `visible_indices` unfiltered)
                let tail = self.log.entries.last().map(|e| e.revision);
                if self.log.search_pattern().is_some()
                    || self.log.my_author().is_some()
                    || tail != Some(before_rev)
                {
                    // dropping the result must still release the pagination
                    // guard, otherwise `loading_more` stays true and paging
                    // is wedged once the search is cleared
                    self.log.append_failed();
                    return;
                }
                match result {
                    Ok(entries) => self.log.append(entries),
                    Err(e) => {
                        // E195012: the path did not exist before the oldest
                        // loaded revision — the normal end of history when
                        // the wc root is a repo subdirectory, not an error;
                        // stop paginating instead of retrying on every
                        // scroll to the bottom
                        if e.contains("E195012") {
                            self.log.mark_history_exhausted();
                        } else {
                            self.log.append_failed();
                            self.show_error(format!("svn log: {e}"));
                        }
                    }
                }
            }
            AsyncSvnNotification::FileLog { path, result } => match result {
                Ok(entries) => {
                    if let Some(fl) = file_log_mut(&mut self.popups, &path) {
                        fl.update(entries);
                    }
                }
                Err(e) => {
                    // leave no popup stuck on "Loading..."
                    if let Some(fl) = file_log_mut(&mut self.popups, &path) {
                        fl.pending = false;
                    }
                    self.show_error(format!("svn log {path}: {e}"));
                }
            },
            AsyncSvnNotification::FileLogAppend {
                path,
                before_rev,
                result,
            } => {
                // the popup may have been closed while the page was in
                // flight; the list may also have been replaced by a fresh
                // first page, in which case appending would mix histories
                let mut error = None;
                if let Some(fl) = file_log_mut(&mut self.popups, &path) {
                    if fl.oldest_revision() != Some(before_rev) {
                        fl.append_failed();
                    } else {
                        match result {
                            Ok(entries) => fl.append(entries),
                            // E195012: nothing older than the loaded page —
                            // the end of the history, not an error
                            Err(e) if e.contains("E195012") => fl.mark_history_exhausted(),
                            Err(e) => {
                                fl.append_failed();
                                error = Some(e);
                            }
                        }
                    }
                }
                if let Some(e) = error {
                    self.show_error(format!("svn log {path}: {e}"));
                }
            }
            AsyncSvnNotification::ListFiles(result) => match result {
                Ok(files) => {
                    for popup in self.popups.iter_mut().rev() {
                        if let Popup::FileFinder(ff) = popup {
                            ff.update(files);
                            break;
                        }
                    }
                }
                Err(e) => {
                    for popup in self.popups.iter_mut().rev() {
                        if let Popup::FileFinder(ff) = popup {
                            ff.pending = false;
                            break;
                        }
                    }
                    self.show_error(format!("svn list: {e}"));
                }
            },
            AsyncSvnNotification::RangeDiff {
                from,
                to,
                req,
                result,
            } => match result {
                Ok(prepared) => {
                    if let Some((DiffSource::Range(f, t), reload)) =
                        self.take_pending_fullscreen(req)
                    {
                        let header = diff_view::range_header(f, t, &self.log.entries);
                        let title = format!("Diff r{f}..r{t}");
                        self.deliver_diff(reload, DiffSource::Range(f, t), title, prepared, header);
                    }
                }
                Err(e) => {
                    self.take_pending_fullscreen(req);
                    self.show_error(format!("svn diff -r {from}:{to}: {e}"));
                }
            },
            AsyncSvnNotification::RevisionDiff {
                revision,
                req,
                result,
            } => match result {
                Ok(prepared) => {
                    if let Some((source, reload)) = self.take_pending_fullscreen(req) {
                        match source {
                            DiffSource::Revision(r, path) => {
                                // commit info: for file-scoped diffs prefer the
                                // open file-history popup; else the loaded log
                                // when it happens to list the revision
                                let entry = path
                                    .as_deref()
                                    .and_then(|p| {
                                        self.popups.iter().find_map(|pp| match pp {
                                            Popup::FileLog(fl) if fl.path == p => {
                                                fl.entries.iter().find(|e| e.revision == r)
                                            }
                                            _ => None,
                                        })
                                    })
                                    .or_else(|| self.log.entries.iter().find(|e| e.revision == r));
                                let header =
                                    entry.map(diff_view::revision_header).unwrap_or_default();
                                let title = match &path {
                                    Some(p) => format!("Diff r{r}: {p}"),
                                    None => format!("Diff r{r}"),
                                };
                                self.deliver_diff(
                                    reload,
                                    DiffSource::Revision(r, path),
                                    title,
                                    prepared,
                                    header,
                                );
                            }
                            DiffSource::RepositoryRevision {
                                revision: r,
                                action,
                                path,
                            } => {
                                let entry = self.log.entries.iter().find(|e| e.revision == r);
                                let header =
                                    entry.map(diff_view::revision_header).unwrap_or_default();
                                let title = format!("Diff r{r}: {path}");
                                self.deliver_diff(
                                    reload,
                                    DiffSource::RepositoryRevision {
                                        revision: r,
                                        action,
                                        path,
                                    },
                                    title,
                                    prepared,
                                    header,
                                );
                            }
                            other => {
                                let _ = other;
                            }
                        }
                    }
                }
                Err(e) => {
                    // name the file for file-scoped diffs (file history)
                    let target = match self.take_pending_fullscreen(req) {
                        Some((DiffSource::Revision(_, Some(p)), _))
                        | Some((DiffSource::RepositoryRevision { path: p, .. }, _)) => {
                            format!(" -- {p}")
                        }
                        _ => String::new(),
                    };
                    self.show_error(format!("svn diff -c {revision}{target}: {e}"));
                }
            },
            AsyncSvnNotification::Blame { path, result } => match result {
                Ok(lines) => self.update_blame_popup(&path, lines),
                Err(e) => {
                    // leave no popup stuck on "Loading..."
                    for popup in self.popups.iter_mut().rev() {
                        if let Popup::Blame(blame) = popup
                            && blame.path == path
                        {
                            blame.pending = false;
                            break;
                        }
                    }
                    self.show_error(format!("svn blame {path}: {e}"));
                }
            },
            AsyncSvnNotification::Update(result) => match result {
                Ok(out) => {
                    self.show_output("svn update".to_string(), &out);
                    self.refresh_after_op();
                }
                Err(e) => {
                    self.show_error(format!("svn update: {e}"));
                    self.refresh_after_op();
                }
            },
            AsyncSvnNotification::Cleanup(result) => match result {
                Ok(()) => {
                    self.show_info(MSG.cleanup_done.to_string());
                    self.refresh_after_op();
                }
                Err(e) => {
                    self.show_error(format!("svn cleanup: {e}"));
                    // a failed cleanup may still have unlocked part of the
                    // working copy: show what the tree looks like now
                    self.refresh_after_op();
                }
            },
            AsyncSvnNotification::FileContent {
                path,
                revision,
                result,
            } => {
                let (overlay, anchor) = self
                    .pending_file
                    .take()
                    .map(|(_, _, overlay, anchor)| (overlay, anchor))
                    .unwrap_or_default();
                match result {
                    Ok(mut prepared) => {
                        // a full-context diff: every file line stays, added
                        // lines keep the added colour and the removed ones
                        // are inserted in red at their position
                        crate::components::diff_view::apply_file_overlay(
                            &mut prepared.parsed,
                            &overlay,
                        );
                        let source = DiffSource::Blob {
                            path: path.clone(),
                            revision,
                            overlay,
                        };
                        // F5 re-reads into the open view instead of stacking
                        if self.open_diff_source().as_ref() == Some(&source) {
                            self.replace_open_diff(&source, prepared, Vec::new());
                        } else {
                            let title = match revision {
                                Some(rev) => format!("{path} (r{rev})"),
                                None => format!("{path} (working copy)"),
                            };
                            self.show_diff_popup_prepared(source, title, prepared, Vec::new());
                            // open where the diff was being read (`f` keeps
                            // the reader's place); after the overlay each
                            // file line carries its number in `new`
                            if let Some(n) = anchor
                                && let Some(Popup::Diff(d)) = self.popups.last_mut()
                                && let Some(row) =
                                    d.view.parsed.lines.iter().position(|dl| dl.new == Some(n))
                            {
                                d.view.tv.scroll.set(row);
                            }
                        }
                    }
                    Err(e) => self.show_error(e),
                }
            }
            AsyncSvnNotification::UpdateToRevision(result) => match result {
                Ok(out) => {
                    self.show_output("svn update -r".to_string(), &out);
                    self.refresh_after_op();
                }
                Err(e) => {
                    self.show_error(format!("svn update: {e}"));
                    self.refresh_after_op();
                }
            },
            AsyncSvnNotification::SwitchTargets(result) => {
                for popup in self.popups.iter_mut().rev() {
                    if let Popup::Switch(p) = popup {
                        p.update(result);
                        break;
                    }
                }
            }
            AsyncSvnNotification::Switch(result) => match result {
                Ok(target) => {
                    self.show_info(format!("{}: {target}", MSG.switch_done));
                    // branch, URL and history all changed: reload svn info
                    // (status-bar label), status, and the log even when the
                    // log tab is not visible — it would otherwise show the
                    // previous branch's revisions when opened
                    self.cancel_mine_log();
                    self.pending_switch_refreshes = self.pending_switch_refreshes.saturating_add(1);
                    self.switching_until_info = true;
                    self.svn.refresh_info();
                    self.svn.status();
                    self.svn.log(HISTORY_SCAN_LEN);
                    self.pending += 3;
                }
                Err(e) => {
                    self.switching_until_info =
                        self.pending_switch_refreshes > 0 || self.switch_in_flight();
                    self.show_error(format!("svn switch: {e}"));
                }
            },
            AsyncSvnNotification::RefreshInfo(result) => {
                // switch info refresh finished (successfully or not): stop
                // blocking commits on a stale branch label once every
                // queued switch/refresh has drained
                self.pending_switch_refreshes = self.pending_switch_refreshes.saturating_sub(1);
                self.switching_until_info =
                    self.pending_switch_refreshes > 0 || self.switch_in_flight();
                // non-fatal: the switch already reported success, and a
                // transient `svn info` failure must not kill the app
                if let Ok(info) = result {
                    self.svn_info = Some(info);
                    // the repository URL may be new with this info: retry
                    // the author resolution if it is still unknown
                    self.resolve_me();
                }
            }
            AsyncSvnNotification::Commit(result) => match result {
                Ok(out) => {
                    self.status.clear_staged();
                    self.status.commit.clear();
                    self.status.commit.unfocus();
                    // the new revision's author is definitively this
                    // client's account: remember the revision so the
                    // picker can learn `me` from the log refresh below
                    if let Some(rev) = committed_revision(&out) {
                        self.learn_author_from = Some(rev);
                    }
                    self.show_output("svn commit".to_string(), &out);
                    self.refresh_after_op();
                    // the commit input's Tab picker is fed from the log —
                    // refresh it so the new commit shows up there too
                    // (refresh_after_op only reloads the log in the log tab)
                    if self.active_tab != Tab::Log {
                        self.request_plain_log(HISTORY_SCAN_LEN);
                    }
                }
                Err(e) => self.show_error(format!("svn commit: {e}")),
            },
            AsyncSvnNotification::Add(result) => match result {
                Ok(_) => {
                    self.pending_adds.pop_front();
                    // no set_staged write-back: the tree's staged set is
                    // authoritative (the user may have unstaged meanwhile)
                    self.show_info(MSG.add_done.to_string());
                    self.refresh_after_op();
                }
                Err(e) => {
                    // roll the failed paths out of the commit set: left
                    // staged, they would poison the next commit
                    let paths = self.pending_adds.pop_front().unwrap_or_default();
                    self.status.unset_staged(&paths);
                    self.show_error(format!("svn add: {e}"));
                }
            },
            AsyncSvnNotification::Remove(result) => match result {
                Ok(_) => {
                    self.pending_removes.pop_front();
                    // no set_staged write-back, as on Add
                    self.show_info(MSG.remove_done.to_string());
                    self.refresh_after_op();
                }
                Err(e) => {
                    // roll the failed paths out of the commit set, as on
                    // Add: left staged, a path svn would not delete
                    // would poison the next commit
                    let paths = self.pending_removes.pop_front().unwrap_or_default();
                    self.status.unset_staged(&paths);
                    self.show_error(format!("svn rm: {e}"));
                }
            },
            AsyncSvnNotification::Revert(result) => match result {
                Ok(paths) => {
                    self.status.unset_staged(&paths);
                    self.show_info(MSG.revert_done.to_string());
                    self.refresh_after_op();
                }
                Err(e) => self.show_error(format!("svn revert: {e}")),
            },
            AsyncSvnNotification::ConflictDetails { path, result } => match result {
                Ok(Some(details)) => {
                    let title = format!("Conflict: {path}");
                    self.show_output(title, &conflict_details_text(&details));
                }
                Ok(None) => {
                    self.show_info(format!("{path}: no conflict details (already resolved?)"));
                }
                Err(e) => self.show_error(format!("svn info {path}: {e}")),
            },
            AsyncSvnNotification::RepoList { url, result } => {
                self.repo.apply_list(&url, result);
            }
            AsyncSvnNotification::RepoFile { url, result } => {
                self.repo.apply_file(&url, result);
            }
            AsyncSvnNotification::RepoLog { url, result } => match result {
                Ok(text) => self.show_output(format!("svn log {url}"), &text),
                Err(e) => self.show_error(format!("svn log {url}: {e}")),
            },
            AsyncSvnNotification::CreatePatch(result) => match result {
                Ok(diff) => self.save_patch(&diff),
                Err(e) => self.show_error(format!("svn diff: {e}")),
            },
            AsyncSvnNotification::ApplyPatch(result) => match result {
                Ok(out) => {
                    self.show_output("svn patch".to_string(), &out);
                    self.refresh_after_op();
                }
                Err(e) => {
                    self.show_error(format!("svn patch: {e}"));
                    self.refresh_after_op();
                }
            },
        }
    }

    fn update_blame_popup(&mut self, path: &str, lines: Vec<BlameLine>) {
        for popup in self.popups.iter_mut().rev() {
            if let Popup::Blame(blame) = popup
                && blame.path == path
            {
                blame.update(lines);
                return;
            }
        }
    }

    fn refresh_after_op(&mut self) {
        self.svn.status();
        self.pending += 1;
        if self.active_tab == Tab::Log {
            self.request_plain_log(HISTORY_SCAN_LEN);
        }
    }

    /// Resolve the author this client commits as, once the cached
    /// credentials and the working-copy info are known.
    ///
    /// Runs once successfully; while nothing resolves it is retried
    /// (cheaply) as data arrives. The picker receives the result via
    /// `set_me` and re-sorts its rows; `None` keeps the plain newest-first
    /// list. [`learn_author`] can replace a guess with the author of our
    /// own commit, which is authoritative.
    fn resolve_me(&mut self) {
        if self.me.is_some() {
            return;
        }
        let (Some(creds), Some(info)) = (self.auth_creds.as_ref(), self.svn_info.as_ref()) else {
            return;
        };
        self.me = crate::identity::resolve_author(
            creds,
            &info.repo_root,
            crate::identity::os_user().as_deref(),
        );
        self.status.commit.set_me(self.me.clone());
    }

    /// Adopt the author of the revision this client just committed.
    ///
    /// `svn auth` is the primary detector but does not expose every kind
    /// of account (svn < 1.9 has no subcommand; SSPI/GSSAPI and external
    /// credential helpers keep the account outside svn's cache). The
    /// author `svn commit` recorded for our own revision is exact, so it
    /// is learned as soon as a log page contains that revision — and it
    /// also corrects a wrong guess from the credential cache.
    fn learn_author(&mut self, entries: &[LogEntry]) {
        let Some(rev) = self.learn_author_from else {
            return;
        };
        let Some(author) = entries
            .iter()
            .find(|e| e.revision == rev)
            .map(|e| e.author.trim())
            .filter(|author| !author.is_empty())
        else {
            return;
        };
        self.learn_author_from = None;
        if self.me.as_deref() != Some(author) {
            self.me = Some(author.to_string());
            self.status.commit.set_me(self.me.clone());
        }
    }

    // ----- drawing -----

    pub fn draw(&mut self, f: &mut Frame) -> Result<(), String> {
        let area = f.area();
        // A degenerate terminal (0 rows — e.g. a collapsed pane or a
        // resize race) would make the status-bar `set_line` index a cell
        // outside the ratatui buffer, which panics unconditionally. This
        // guard is the single gate: it runs before any component draws.
        if area.width == 0 || area.height == 0 {
            return Ok(());
        }
        let status_bar_h = 1u16;
        let main = Rect::new(
            area.x,
            area.y,
            area.width,
            area.height.saturating_sub(status_bar_h),
        );

        match self.active_tab {
            Tab::Status => self.status.draw(f, main)?,
            Tab::Log => self.log.draw(f, main)?,
            Tab::Patches => self.patches.draw(f, main)?,
            Tab::Ignore => self.ignore.draw(f, main)?,
            Tab::Repo => self.repo.draw(f, main)?,
        }

        // status bar
        self.draw_status_bar(
            f,
            Rect::new(area.x, area.y + main.height, area.width, status_bar_h),
        );

        // popups
        for popup in &self.popups {
            let rect = popup.rect(area);
            popup.draw(f, rect)?;
        }

        // which-key shortcut panel: non-modal top layer, bottom-aligned
        // above the status bar (main excludes the status bar row)
        if self.which_key.is_visible() {
            let ctx = self.which_key_context();
            let state = self.which_key_state();
            which_key::draw_which_key(f, main, &self.ctx.theme, ctx, &state);
        }

        // The commit input renders its own unicode-width aware cursor via
        // tui-textarea; the terminal caret stays hidden.
        Ok(())
    }

    fn draw_status_bar(&self, f: &mut Frame, area: Rect) {
        if area.width == 0 || area.height == 0 {
            return;
        }
        let theme = &self.ctx.theme;
        let mut spans = Vec::new();
        // current branch, always visible
        if let Some(info) = &self.svn_info {
            spans.push(Span::styled(
                format!("[{}] ", ui::truncate(info.branch_label(), 40)),
                theme.log_revision,
            ));
        }
        if self.pending > 0 {
            let frame = ui::spinner_frame(self.spinner_frame.get());
            spans.push(Span::styled(format!("{frame} "), theme.info));
            if let Some((label, started)) = &self.operation {
                let elapsed = started.elapsed().as_secs();
                spans.push(Span::styled(format!("{label} {elapsed}s"), theme.info));
                if is_cancellable_label(label) {
                    spans.push(Span::styled(" (ctrl+x cancel)", theme.dim));
                }
            } else {
                spans.push(Span::styled(format!("{} op", self.pending), theme.info));
            }
            spans.push(Span::raw(" "));
        }
        let staged = self.status.tree.staged_count();
        if staged > 0 {
            spans.push(Span::styled(
                format!("staged {staged} "),
                theme.status_added,
            ));
        }
        // each tab advertises only the keys that work in it; the suffix
        // holds the truly global keys (help / quit / tab switching)
        let hints = match self.active_tab {
            Tab::Status => crate::status::HINTS,
            Tab::Log => crate::components::log::HINTS,
            Tab::Patches => patches::HINTS,
            Tab::Ignore => ignore_editor::HINTS,
            Tab::Repo => repo::HINTS,
        };
        spans.push(Span::styled(
            format!("{hints}  ? help  i info  q quit  [1]status [2]log [3]patches [4]ignore"),
            theme.dim,
        ));
        let line = Line::from(spans);
        f.buffer_mut().set_line(area.x, area.y, &line, area.width);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::components::Context;
    use crate::queue::{ConfirmAction, InternalEvent, NeedsUpdate, Tab};
    use crate::svn::models::{
        BlameLine, Credential, LogEntry, LogPage, PreparedDiff, RemoteStatus, RemoteStatusEntry,
        StatusEntry, SvnInfo,
    };
    use crate::svn::parser::parse_diff_content;
    use crate::test_support::{self, TestRepo};
    use crate::ui::style::Theme;
    use crossbeam_channel::unbounded;
    use crossterm::event::KeyCode;

    /// A parsed diff payload for notification-construction in tests.
    fn diff_ok(content: &str) -> Result<PreparedDiff, String> {
        Ok(parse_diff_content(content))
    }
    use ratatui::backend::TestBackend;
    use std::time::Duration;

    fn test_info() -> SvnInfo {
        SvnInfo {
            url: "file:///repo/trunk".into(),
            branch: "trunk".into(),
            revision: 3,
            wc_root: "/home/user/wc".into(),
            repo_root: "file:///repo".into(),
            uuid: "12345678-1234-1234-1234-123456789012".into(),
            last_author: "alice".into(),
            last_rev: 3,
            last_date: "2026-01-01 10:00:00 +0000".into(),
        }
    }

    fn entry(status: char, path: &str) -> StatusEntry {
        StatusEntry {
            status,
            props_status: ' ',
            tree_conflict: ' ',
            path: path.to_string(),
            is_dir: std::path::Path::new(path).is_dir(),
            ..Default::default()
        }
    }

    fn log_entry(rev: u64, msg: &str) -> LogEntry {
        LogEntry {
            revision: rev,
            author: "alice".into(),
            date: "2026-01-01".into(),
            line_count: 1,
            changed: vec![('M', "src/main.rs".into())],
            message: msg.into(),
        }
    }

    fn app_with(repo: &TestRepo) -> (App, crossbeam_channel::Receiver<AsyncSvnNotification>) {
        let (tx, rx) = unbounded();
        let queue = Queue::new();
        let ctx = Context {
            queue: queue.clone(),
            theme: Theme::default(),
        };
        let svn = Svn::new(repo.wc.clone(), tx);
        let app = App::new(repo.wc.clone(), svn, ctx);
        (app, rx)
    }

    fn recv<T>(rx: &crossbeam_channel::Receiver<T>) -> T {
        rx.recv_timeout(Duration::from_secs(15))
            .expect("timeout waiting for svn result")
    }

    #[test]
    fn start_checks_info_and_loads() {
        let Some(repo) = TestRepo::new() else { return };
        let (mut app, rx) = app_with(&repo);
        app.start();
        // startup issues the working-copy check AND the version gate
        // (concurrent; order not guaranteed)
        let first = recv(&rx);
        let second = recv(&rx);
        assert!(matches!(
            (&first, &second),
            (
                AsyncSvnNotification::Info(Ok(_)),
                AsyncSvnNotification::Version(Ok(_))
            ) | (
                AsyncSvnNotification::Version(Ok(_)),
                AsyncSvnNotification::Info(Ok(_))
            )
        ));
        // the version gate stores the client version (and stays quiet for
        // a recent svn)
        let version = [&first, &second].iter().find_map(|n| match n {
            AsyncSvnNotification::Version(Ok(v)) => Some(v.clone()),
            _ => None,
        });
        if let Some(v) = version {
            app.handle_async(AsyncSvnNotification::Version(Ok(v)));
            assert!(app.svn_version.is_some());
            assert!(app.popups.is_empty());
        } else {
            panic!("startup did not issue the version check");
        }
        // processing info triggers the status, log and credentials
        // fetches (concurrent: order not guaranteed)
        app.handle_async(AsyncSvnNotification::Info(Ok(test_info())));
        let mut kinds = Vec::new();
        for _ in 0..3 {
            kinds.push(match recv(&rx) {
                AsyncSvnNotification::Status(..) => "status",
                AsyncSvnNotification::Log(..) => "log",
                AsyncSvnNotification::Auth(..) => "auth",
                other => panic!("unexpected {other:?}"),
            });
        }
        kinds.sort_unstable();
        assert_eq!(kinds, ["auth", "log", "status"]);
        assert!(app.pending > 0);
    }

    /// Cached credentials as `svn auth` reports them for a file:// test
    /// repository: a bare UUID realm, no URL to match.
    fn creds(username: &str) -> Vec<Credential> {
        vec![Credential {
            realm: "1ade6360-ec55-45ac-9177-18cb56e17359".into(),
            username: username.into(),
        }]
    }

    fn log_entry_by(rev: u64, msg: &str, author: &str) -> LogEntry {
        let mut e = log_entry(rev, msg);
        e.author = author.into();
        e
    }

    #[test]
    fn auth_after_the_log_sorts_own_commits_first() {
        let Some(repo) = TestRepo::new() else { return };
        let (mut app, _rx) = app_with(&repo);
        app.handle_async(AsyncSvnNotification::Info(Ok(test_info())));
        app.handle_async(AsyncSvnNotification::Log(
            0,
            Ok(vec![
                log_entry_by(4, "bob: newest", "bob"),
                log_entry_by(3, "alice: mine", "alice"),
            ]),
        ));
        // no author known yet: plain newest-first list, nothing marked
        assert!(app.status.commit.history().iter().all(|r| !r.own));
        // one cached account (the realm is a bare UUID for file:// repos)
        app.handle_async(AsyncSvnNotification::Auth(Ok(creds("alice"))));
        assert_eq!(app.me.as_deref(), Some("alice"));
        // the picker re-sorted in place
        let rows = app.status.commit.history();
        assert_eq!(rows[0].message, "alice: mine");
        assert!(rows[0].own);
        assert_eq!(rows[1].message, "bob: newest");
        assert!(!rows[1].own);
    }

    #[test]
    fn auth_before_the_log_marks_own_commits_too() {
        let Some(repo) = TestRepo::new() else { return };
        let (mut app, _rx) = app_with(&repo);
        app.handle_async(AsyncSvnNotification::Info(Ok(test_info())));
        app.handle_async(AsyncSvnNotification::Auth(Ok(creds("alice"))));
        app.handle_async(AsyncSvnNotification::Log(
            0,
            Ok(vec![
                log_entry_by(4, "bob: newest", "bob"),
                log_entry_by(3, "alice: mine", "alice"),
            ]),
        ));
        let rows = app.status.commit.history();
        assert_eq!(rows[0].message, "alice: mine");
        assert_eq!(rows[1].message, "bob: newest");
    }

    #[test]
    fn real_log_feeds_the_picker_with_own_commits_first() {
        let Some(repo) = TestRepo::new() else { return };
        // Interleaved authors, distinct enough that the test repo's seed
        // commit (authored by the OS user) can never collide with them.
        let authors = ["alice-test", "bob-test"];
        for (i, who) in (0..6).map(|i| authors[i % 2]).enumerate() {
            test_support::write_file(&repo.wc.join("Cargo.toml"), &format!("version = {i}\n"));
            repo.svn(&["commit", "-m", &format!("{who}: c{i}"), "--username", who]);
        }
        let (mut app, rx) = app_with(&repo);
        app.start();
        // wait for `svn info` (the version gate may come first)
        loop {
            let n = recv(&rx);
            if matches!(n, AsyncSvnNotification::Info(_)) {
                app.handle_async(n);
                break;
            }
        }
        // pin the author: the machine's real `svn auth` cache is ambient
        app.handle_async(AsyncSvnNotification::Auth(Ok(creds("alice-test"))));
        assert_eq!(app.me.as_deref(), Some("alice-test"));
        // apply the real `svn log` page the app requested
        loop {
            let n = recv(&rx);
            if matches!(n, AsyncSvnNotification::Log(..)) {
                app.handle_async(n);
                break;
            }
        }
        // alice-test's commits first (newest first), then bob-test's,
        // newest first, then the test repo's seed commit (OS user)
        let rows = app.status.commit.history();
        assert_eq!(
            rows.iter().map(|r| r.message.as_str()).collect::<Vec<_>>(),
            vec![
                "alice-test: c4",
                "alice-test: c2",
                "alice-test: c0",
                "bob-test: c5",
                "bob-test: c3",
                "bob-test: c1",
                "initial commit",
            ]
        );
        assert!(rows[..3].iter().all(|r| r.own), "{rows:?}");
        assert!(rows[3..].iter().all(|r| !r.own), "{rows:?}");
    }

    #[test]
    fn credentials_arriving_before_the_info_still_resolve() {
        let Some(repo) = TestRepo::new() else { return };
        let (mut app, _rx) = app_with(&repo);
        app.handle_async(AsyncSvnNotification::Auth(Ok(creds("alice"))));
        // no repository URL yet: nothing to resolve against
        assert_eq!(app.me, None);
        app.handle_async(AsyncSvnNotification::Info(Ok(test_info())));
        assert_eq!(app.me.as_deref(), Some("alice"));
    }

    #[test]
    fn failed_auth_is_silent_and_falls_back_to_the_os_user() {
        let Some(repo) = TestRepo::new() else { return };
        let (mut app, _rx) = app_with(&repo);
        app.handle_async(AsyncSvnNotification::Info(Ok(test_info())));
        // svn < 1.9 has no `auth` subcommand: no popup, no fatal error —
        // the OS account name is the last-resort author
        app.handle_async(AsyncSvnNotification::Auth(Err(
            "svn: E205000: Unknown subcommand 'auth'".into(),
        )));
        assert!(app.popups.is_empty());
        assert!(app.fatal_error.is_none());
        assert_eq!(app.me, crate::identity::os_user());
        // the picker still lists the recent messages
        app.handle_async(AsyncSvnNotification::Log(
            0,
            Ok(vec![log_entry(3, "newest"), log_entry(2, "older")]),
        ));
        assert_eq!(app.status.commit.history().len(), 2);
    }

    #[test]
    fn committed_revision_parses_svn_output() {
        assert_eq!(committed_revision("Committed revision 42.\n"), Some(42));
        assert_eq!(
            committed_revision(
                "Sending        Cargo.toml\nTransmitting file data .\nCommitted revision 7.\n"
            ),
            Some(7)
        );
        assert_eq!(committed_revision(""), None);
        assert_eq!(committed_revision("svn: E170001: commit failed\n"), None);
        assert_eq!(committed_revision("Committed revision ???.\n"), None);
    }

    #[test]
    fn a_commit_teaches_the_author_and_corrects_a_wrong_guess() {
        let Some(repo) = TestRepo::new() else { return };
        let (mut app, _rx) = app_with(&repo);
        app.handle_async(AsyncSvnNotification::Info(Ok(test_info())));
        // the credential cache only offers a guess — here a wrong one
        app.handle_async(AsyncSvnNotification::Auth(Ok(creds("wrong-user"))));
        assert_eq!(app.me.as_deref(), Some("wrong-user"));
        app.handle_async(AsyncSvnNotification::Commit(Ok(
            "Sending        Cargo.toml\nCommitted revision 7.\n".to_string(),
        )));
        // a log page without revision 7 leaves the guess alone
        app.handle_async(AsyncSvnNotification::Log(
            0,
            Ok(vec![log_entry_by(6, "older", "bob")]),
        ));
        assert_eq!(app.me.as_deref(), Some("wrong-user"));
        // a blank author for our revision is not knowledge either
        app.handle_async(AsyncSvnNotification::Log(
            1,
            Ok(vec![log_entry_by(7, "mine", "  ")]),
        ));
        assert_eq!(app.me.as_deref(), Some("wrong-user"));
        // revision 7 is ours: its author is authoritative
        app.handle_async(AsyncSvnNotification::Log(
            2,
            Ok(vec![
                log_entry_by(7, "mine", "gabi"),
                log_entry_by(6, "older", "bob"),
            ]),
        ));
        assert_eq!(app.me.as_deref(), Some("gabi"));
        assert!(app.status.commit.history()[0].own);
    }

    #[test]
    fn a_failed_commit_teaches_nothing() {
        let Some(repo) = TestRepo::new() else { return };
        let (mut app, _rx) = app_with(&repo);
        app.handle_async(AsyncSvnNotification::Commit(Err(
            "svn: E170001: Authorization failed".into(),
        )));
        assert_eq!(app.learn_author_from, None);
    }

    #[test]
    fn info_reroots_a_subdirectory_launch() {
        let Some(repo) = TestRepo::new() else { return };
        let sub = repo.wc.join("src");
        // One change in the subtree and one at the root: only the latter
        // proves that status is now executed at the working-copy root.
        test_support::write_file(&sub.join("main.rs"), "fn main() {}\n");
        test_support::write_file(&repo.wc.join("Cargo.toml"), "version = 2\n");

        let (tx, rx) = unbounded();
        let q = Queue::new();
        let ctx = Context {
            queue: q.clone(),
            theme: Theme::default(),
        };
        let svn = Svn::new(sub.clone(), tx);
        let mut app = App::new(sub.clone(), svn, ctx);
        // `svn info` from the subdirectory reports the real WC root.
        let info = crate::svn::parser::parse_info(&test_support::svn(&sub, &["info"]));
        let expected_root = std::fs::canonicalize(&repo.wc).unwrap();
        assert_eq!(
            std::fs::canonicalize(&info.wc_root).unwrap(),
            expected_root,
            "svn info must report the working-copy root"
        );
        let info_root = info.wc_root.clone();
        app.handle_async(AsyncSvnNotification::Info(Ok(info)));

        assert_eq!(std::fs::canonicalize(&app.cwd).unwrap(), expected_root);
        assert_eq!(
            app.ignore.path(),
            PathBuf::from(&info_root).join(".svnignore")
        );
        while app.pending > 0 {
            let notif = rx
                .recv_timeout(Duration::from_secs(15))
                .expect("timed out waiting for the re-rooted status/log");
            app.handle_async(notif);
        }
        assert_eq!(app.status.tree.status_char("Cargo.toml"), 'M');
        assert_eq!(app.status.tree.status_char("src/main.rs"), 'M');
    }

    #[test]
    fn quit_is_deferred_while_a_mutation_runs() {
        let Some(repo) = TestRepo::new() else { return };
        let (mut app, rx) = app_with(&repo);
        app.perform_confirmed(ConfirmAction::Revert(vec!["Cargo.toml".to_string()]));
        assert_eq!(app.pending_mutations, 1);

        app.handle_input(&ts_key(KeyCode::Char('q'))).unwrap();
        assert!(!app.quitting, "q must not quit during a mutation");
        assert!(matches!(app.popups.last(), Some(Popup::Msg(_))));

        let notif = recv(&rx);
        app.handle_async(notif);
        assert_eq!(app.pending_mutations, 0);
        app.popups.clear();
        app.handle_input(&ts_key(KeyCode::Char('q'))).unwrap();
        assert!(app.quitting);
    }

    #[test]
    fn remove_cleanup_and_switch_also_defer_quit() {
        let Some(repo) = TestRepo::new() else { return };
        let (mut app, rx) = app_with(&repo);
        app.handle_internal(InternalEvent::RemoveFiles(vec!["Cargo.toml".to_string()]));
        assert_eq!(app.pending_mutations, 1, "svn rm is a mutation");
        app.perform_confirmed(ConfirmAction::Cleanup);
        assert_eq!(app.pending_mutations, 2, "svn cleanup is a mutation");
        app.perform_confirmed(ConfirmAction::Switch("^/branches/does-not-exist".into()));
        assert_eq!(app.pending_mutations, 3, "svn switch is a mutation");
        // mutations run serialized: drain them so the temporary repo is
        // not dropped while svn is still writing to it
        // each mutation refreshes the status/diff, so drain until every
        // follow-up read is done too
        while app.pending > 0 {
            let notif = recv(&rx);
            app.handle_async(notif);
        }
        assert_eq!(app.pending_mutations, 0);
    }

    #[test]
    fn ctrl_c_quits_like_q() {
        let Some(repo) = TestRepo::new() else { return };
        let (mut app, _rx) = app_with(&repo);
        let ctrl_c = crossterm::event::Event::Key(crossterm::event::KeyEvent::new(
            KeyCode::Char('c'),
            crossterm::event::KeyModifiers::CONTROL,
        ));
        app.handle_input(&ctrl_c).unwrap();
        assert!(app.quitting);
    }

    #[test]
    fn old_svn_version_warns() {
        let Some(repo) = TestRepo::new() else { return };
        let (mut app, _rx) = app_with(&repo);
        // below MIN_SVN_VERSION (1.8): non-fatal error popup
        app.handle_async(AsyncSvnNotification::Version(Ok("1.7.19".into())));
        assert_eq!(app.svn_version.as_deref(), Some("1.7.19"));
        let Some(Popup::Msg(m)) = app.popups.last() else {
            panic!("expected version warning");
        };
        assert!(m.is_error);
        assert!(m.message.contains("too old"), "{}", m.message);
        assert!(app.fatal_error.is_none(), "version gate is not fatal");
        // unparseable output still warns (better safe than silent)
        app.popups.clear();
        app.handle_async(AsyncSvnNotification::Version(Ok("???".into())));
        assert!(matches!(app.popups.last(), Some(Popup::Msg(_))));
        // a failing version query alone is not fatal either
        app.popups.clear();
        app.handle_async(AsyncSvnNotification::Version(Err("no svn".into())));
        assert!(app.popups.is_empty());
    }

    #[test]
    fn fatal_info_error_sets_flag_and_msg() {
        let Some(repo) = TestRepo::new() else { return };
        let dir = std::env::temp_dir().join(format!("svnui-fatal-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let (tx, rx) = unbounded();
        let queue = Queue::new();
        let ctx = Context {
            queue,
            theme: Theme::default(),
        };
        let mut app = App::new(dir.clone(), Svn::new(dir.clone(), tx), ctx);
        app.handle_async(AsyncSvnNotification::Info(Err("not a wc".into())));
        assert!(app.fatal_error.is_some());
        assert_eq!(app.popups.len(), 1);
        let _ = rx;
        let _ = std::fs::remove_dir_all(&dir);
        let _ = repo;
    }

    #[test]
    fn status_log_diff_updates_components() {
        let Some(repo) = TestRepo::new() else { return };
        let (mut app, rx) = app_with(&repo);
        app.handle_async(AsyncSvnNotification::Status(
            0,
            Ok(vec![entry('M', "a.txt"), entry('?', "b.txt")]),
        ));
        assert_eq!(app.status.tree.selection_path().as_deref(), Some("a.txt"));
        // diff gets requested (async) and applies when it arrives
        assert!(matches!(recv(&rx), AsyncSvnNotification::Diff { .. }));
        app.handle_async(AsyncSvnNotification::Diff {
            path: "a.txt".into(),
            req: None,
            result: diff_ok("Index: a.txt\n@@ -1 +1 @@\n-old\n+new\n"),
        });
        assert!(!app.status.diff.pending);

        app.handle_async(AsyncSvnNotification::Log(
            0,
            Ok(vec![log_entry(3, "three"), log_entry(2, "two")]),
        ));
        assert_eq!(app.log.selection_revision(), Some(3));

        // error paths
        app.handle_async(AsyncSvnNotification::Status(0, Err("boom".into())));
        assert!(matches!(app.popups.last(), Some(Popup::Msg(_))));
        app.handle_async(AsyncSvnNotification::Log(0, Err("boom".into())));
        app.handle_async(AsyncSvnNotification::Diff {
            path: "a.txt".into(),
            req: None,
            result: Err("boom".into()),
        });
    }

    #[test]
    fn revision_diff_and_blame_flow() {
        let Some(repo) = TestRepo::new() else { return };
        let (mut app, rx) = app_with(&repo);
        // load a status so the tree has a selected file (top-level so the
        // dir-collapsed tree selects it directly)
        app.handle_async(AsyncSvnNotification::Status(
            0,
            Ok(vec![entry('M', "main.rs")]),
        ));
        // that triggers a diff request for the selection; consume it
        assert!(matches!(recv(&rx), AsyncSvnNotification::Diff { path, .. } if path == "main.rs"));
        // request revision diff through the queue
        app.queue.push(InternalEvent::RequestRevisionDiff(1, None));
        app.handle_queue_events();
        assert!(matches!(
            recv(&rx),
            AsyncSvnNotification::RevisionDiff { revision: 1, .. }
        ));
        app.handle_async(AsyncSvnNotification::RevisionDiff {
            revision: 1,
            req: Some(1),
            result: diff_ok("Index: x\n===\n@@ -1 +1 @@\n-a\n+b\n"),
        });
        assert!(matches!(app.popups.last(), Some(Popup::Diff(_))));

        // blame request → popup + async load
        app.popups.clear();
        app.queue
            .push(InternalEvent::RequestBlame("main.rs".into()));
        app.handle_queue_events();
        assert!(matches!(app.popups.last(), Some(Popup::Blame(_))));
        assert!(matches!(recv(&rx), AsyncSvnNotification::Blame { .. }));
        app.handle_async(AsyncSvnNotification::Blame {
            path: "main.rs".into(),
            result: Ok(vec![BlameLine {
                revision: Some(1),
                author: "kenshin".into(),
                content: "fn main() {}".into(),
            }]),
        });

        // blame popup got the data
        let has_data = app.popups.iter().any(|p| match p {
            Popup::Blame(b) => !b.pending && b.lines.len() == 1,
            _ => false,
        });
        assert!(has_data);
    }

    #[test]
    fn blame_for_file_without_status_entry() {
        let Some(repo) = TestRepo::new() else { return };
        let (mut app, rx) = app_with(&repo);
        // no status loaded at all: paths from the file finder / file log
        // have no status entry and must still be blamed
        app.queue
            .push(InternalEvent::RequestBlame("Cargo.toml".into()));
        app.handle_queue_events();
        assert!(matches!(app.popups.last(), Some(Popup::Blame(_))));
        assert!(matches!(
            recv(&rx),
            AsyncSvnNotification::Blame { ref path, .. } if path == "Cargo.toml"
        ));
        // unversioned paths (status '?') are still rejected
        app.popups.clear();
        app.handle_async(AsyncSvnNotification::Status(
            0,
            Ok(vec![entry('?', "scratch.txt")]),
        ));
        // the status update triggers a diff request for the selection
        assert!(matches!(recv(&rx), AsyncSvnNotification::Diff { .. }));
        app.queue
            .push(InternalEvent::RequestBlame("scratch.txt".into()));
        app.handle_queue_events();
        assert!(matches!(app.popups.last(), Some(Popup::Msg(_))));
        // no blame command was dispatched
        assert!(rx.recv_timeout(Duration::from_millis(200)).is_err());
    }

    #[test]
    fn show_commit_info_opens_output_popup() {
        let Some(repo) = TestRepo::new() else { return };
        let (mut app, rx) = app_with(&repo);
        let mut e = log_entry(5, "full message\nsecond line");
        e.author = "bob".into();
        app.queue.push(InternalEvent::ShowCommitInfo(e));
        app.handle_queue_events();
        let Some(Popup::Output(p)) = app.popups.last() else {
            panic!("expected output popup");
        };
        assert_eq!(p.title, "Commit r5");
        let text: String = p.lines.iter().map(|l| l.to_string()).collect();
        assert!(text.contains("r5 | bob | 2026-01-01"), "{text}");
        assert!(text.contains("Changed paths:"), "{text}");
        assert!(text.contains("M  src/main.rs"), "{text}");
        assert!(text.contains("full message"), "{text}");
        assert!(text.contains("second line"), "{text}");
        // styling: revision/author use the identity accent, the action
        // char its status colour (M = warning)
        let theme = Theme::default();
        let header = &p.lines[0];
        assert_eq!(header.spans[0].style.fg, theme.log_revision.fg);
        assert_eq!(header.spans[2].style.fg, theme.log_author.fg);
        let changed = p
            .lines
            .iter()
            .find(|l| l.to_string().contains("src/main.rs"))
            .unwrap();
        assert_eq!(
            changed.spans[0].style.fg, theme.log_action_modified.fg,
            "M action color"
        );
        // Esc/q close the popup (OutputPopup behavior): simulate the queue
        app.popups.clear();
        let _ = rx;
    }

    /// F5 in the fullscreen diff re-runs its request; the result replaces
    /// the open popup in place (scroll kept, no second popup).
    #[test]
    fn f5_reloads_fullscreen_diff_in_place() {
        let Some(repo) = TestRepo::new() else { return };
        let (mut app, rx) = app_with(&repo);
        app.handle_async(AsyncSvnNotification::Log(
            0,
            Ok(vec![log_entry(3, "three")]),
        ));
        app.queue.push(InternalEvent::RequestRevisionDiff(3, None));
        app.handle_queue_events();
        let first = match recv(&rx) {
            AsyncSvnNotification::RevisionDiff { req, .. } => req,
            _ => panic!("expected revision diff request"),
        };
        app.handle_async(AsyncSvnNotification::RevisionDiff {
            revision: 3,
            req: first,
            result: diff_ok("Index: x\n===\n@@ -1 +1 @@\n-a\n+b\n"),
        });
        if let Some(Popup::Diff(d)) = app.popups.last() {
            d.view.tv.scroll.set(2);
        }
        // F5: a fresh request under a new token
        app.queue.push(InternalEvent::RefreshDiff);
        app.handle_queue_events();
        let reload = match recv(&rx) {
            AsyncSvnNotification::RevisionDiff { req, .. } => req,
            _ => panic!("expected revision diff request"),
        };
        assert!(reload.is_some() && reload != first);
        app.handle_async(AsyncSvnNotification::RevisionDiff {
            revision: 3,
            req: reload,
            result: diff_ok("Index: x\n===\n@@ -1 +1 @@\n-a\n+c\n"),
        });
        assert_eq!(app.popups.len(), 1, "reload must not stack a popup");
        let Some(Popup::Diff(d)) = app.popups.last() else {
            panic!("expected diff popup");
        };
        assert!(d.view.parsed.lines.iter().any(|l| l.content == "c"));
        assert!(!d.view.parsed.lines.iter().any(|l| l.content == "b"));
        assert_eq!(d.view.tv.scroll.get(), 2);
        assert_eq!(d.view.header(), &["r3 | alice | 2026-01-01", "three"]);
        assert!(app.pending_fullscreen.is_none());
        assert!(app.reload_token.is_none());
    }

    /// A reload whose popup was closed meanwhile is dropped, not reopened.
    #[test]
    fn f5_reload_result_is_dropped_after_close() {
        let Some(repo) = TestRepo::new() else { return };
        let (mut app, rx) = app_with(&repo);
        app.handle_async(AsyncSvnNotification::Log(
            0,
            Ok(vec![log_entry(3, "three")]),
        ));
        app.queue.push(InternalEvent::RequestRevisionDiff(3, None));
        app.handle_queue_events();
        let first = match recv(&rx) {
            AsyncSvnNotification::RevisionDiff { req, .. } => req,
            _ => panic!("expected revision diff request"),
        };
        app.handle_async(AsyncSvnNotification::RevisionDiff {
            revision: 3,
            req: first,
            result: diff_ok("Index: x\n===\n@@ -1 +1 @@\n-a\n+b\n"),
        });
        app.queue.push(InternalEvent::RefreshDiff);
        app.handle_queue_events();
        let reload = match recv(&rx) {
            AsyncSvnNotification::RevisionDiff { req, .. } => req,
            _ => panic!("expected revision diff request"),
        };
        app.popups.clear();
        app.handle_async(AsyncSvnNotification::RevisionDiff {
            revision: 3,
            req: reload,
            result: diff_ok("Index: x\n===\n@@ -1 +1 @@\n-a\n+c\n"),
        });
        assert!(app.popups.is_empty());
        assert!(app.pending_fullscreen.is_none());
    }

    /// F5 on a patch preview re-reads the file from disk.
    #[test]
    fn f5_rereads_patch_preview() {
        let Some(repo) = TestRepo::new() else { return };
        let (mut app, _rx) = app_with(&repo);
        let dir = patch_test_dir("reload");
        std::fs::create_dir_all(&dir).unwrap();
        let patch_path = dir.join("a.patch");
        std::fs::write(&patch_path, "Index: f\n===\n@@ -1 +1 @@\n-a\n+b\n").unwrap();
        app.patches.set_dir(dir.clone());
        assert_eq!(app.patches.entries.len(), 1);
        app.queue
            .push(InternalEvent::PreviewPatch(patch_path.clone()));
        app.handle_queue_events();
        // edited on disk after the preview opened
        std::fs::write(&patch_path, "Index: f\n===\n@@ -1 +1 @@\n-a\n+z\n").unwrap();
        app.queue.push(InternalEvent::RefreshDiff);
        app.handle_queue_events();
        assert_eq!(app.popups.len(), 1);
        let Some(Popup::Diff(d)) = app.popups.last() else {
            panic!("expected diff popup");
        };
        assert!(d.view.parsed.lines.iter().any(|l| l.content == "z"));
        // the file vanishes: F5 reports it and drops it from the patch list
        std::fs::remove_file(&patch_path).unwrap();
        app.queue.push(InternalEvent::RefreshDiff);
        app.handle_queue_events();
        let Some(Popup::Msg(m)) = app.popups.last() else {
            panic!("expected error popup");
        };
        assert!(m.is_error);
        assert!(app.patches.entries.is_empty());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn revision_diff_attaches_commit_header() {
        let Some(repo) = TestRepo::new() else { return };
        let (mut app, rx) = app_with(&repo);
        app.handle_async(AsyncSvnNotification::Log(
            0,
            Ok(vec![log_entry(3, "three")]),
        ));
        app.queue.push(InternalEvent::RequestRevisionDiff(3, None));
        app.handle_queue_events();
        assert!(matches!(
            recv(&rx),
            AsyncSvnNotification::RevisionDiff { revision: 3, .. }
        ));
        app.handle_async(AsyncSvnNotification::RevisionDiff {
            revision: 3,
            req: Some(1),
            result: diff_ok("Index: x\n===\n@@ -1 +1 @@\n-a\n+b\n"),
        });
        let Some(Popup::Diff(d)) = app.popups.last() else {
            panic!("expected diff popup");
        };
        assert_eq!(d.view.header(), &["r3 | alice | 2026-01-01", "three"]);

        // a revision not in the loaded log → no header
        app.popups.clear();
        app.queue.push(InternalEvent::RequestRevisionDiff(99, None));
        app.handle_queue_events();
        assert!(matches!(
            recv(&rx),
            AsyncSvnNotification::RevisionDiff { revision: 99, .. }
        ));
        app.handle_async(AsyncSvnNotification::RevisionDiff {
            revision: 99,
            req: Some(2),
            result: diff_ok("Index: x\n===\n@@ -1 +1 @@\n-a\n+b\n"),
        });
        let Some(Popup::Diff(d2)) = app.popups.last() else {
            panic!("expected diff popup");
        };
        assert!(d2.view.header().is_empty());
    }

    #[test]
    fn file_revision_diff_is_limited_to_the_file() {
        let Some(repo) = TestRepo::new() else { return };
        let (mut app, rx) = app_with(&repo);
        // the file history popup is open with one loaded entry
        app.push_popup(Popup::file_log(&app.ctx.clone(), "main.rs"));
        if let Some(Popup::FileLog(fl)) = app.popups.last_mut() {
            fl.update(vec![log_entry(2, "two")]);
        }
        app.queue.push(InternalEvent::RequestRevisionDiff(
            2,
            Some("main.rs".into()),
        ));
        app.handle_queue_events();
        assert!(matches!(
            recv(&rx),
            AsyncSvnNotification::RevisionDiff {
                revision: 2,
                req: Some(1),
                ..
            }
        ));
        app.handle_async(AsyncSvnNotification::RevisionDiff {
            revision: 2,
            req: Some(1),
            result: diff_ok("Index: main.rs\n===\n@@ -1 +1 @@\n-a\n+b\n"),
        });
        let Some(Popup::Diff(d)) = app.popups.last() else {
            panic!("expected diff popup");
        };
        assert_eq!(d.view.title, "Diff r2: main.rs");
        // commit info comes from the file-history popup's entries
        assert_eq!(d.view.header(), &["r2 | alice | 2026-01-01", "two"]);
    }

    #[test]
    fn file_revision_diff_error_names_the_file() {
        let Some(repo) = TestRepo::new() else { return };
        let (mut app, rx) = app_with(&repo);
        app.queue.push(InternalEvent::RequestRevisionDiff(
            2,
            Some("main.rs".into()),
        ));
        app.handle_queue_events();
        assert!(matches!(
            recv(&rx),
            AsyncSvnNotification::RevisionDiff { revision: 2, .. }
        ));
        app.handle_async(AsyncSvnNotification::RevisionDiff {
            revision: 2,
            req: Some(1),
            result: Err("E160013: path not found".into()),
        });
        assert!(app.pending_fullscreen.is_none());
        let Some(Popup::Msg(m)) = app.popups.last() else {
            panic!("expected error popup");
        };
        assert!(m.message.contains("main.rs"), "{}", m.message);
    }

    #[test]
    fn range_diff_attaches_commit_header() {
        let Some(repo) = TestRepo::new() else { return };
        let (mut app, rx) = app_with(&repo);
        app.handle_async(AsyncSvnNotification::Log(
            0,
            Ok(vec![log_entry(3, "three"), log_entry(1, "one")]),
        ));
        app.queue.push(InternalEvent::RequestRangeDiff(vec![1, 3]));
        app.handle_queue_events();
        assert!(matches!(
            recv(&rx),
            AsyncSvnNotification::RangeDiff { from: 1, to: 3, .. }
        ));
        app.handle_async(AsyncSvnNotification::RangeDiff {
            from: 1,
            to: 3,
            req: Some(1),
            result: diff_ok("Index: x\n===\n@@ -1 +1 @@\n-a\n+b\n"),
        });
        let Some(Popup::Diff(d)) = app.popups.last() else {
            panic!("expected diff popup");
        };
        let header = d.view.header();
        assert_eq!(header[0], "r1..r3 (2 commits)");
        // newest revision's message follows
        assert_eq!(header[1], "three");
    }

    #[test]
    fn file_diff_fullscreen_matches_selection() {
        let Some(repo) = TestRepo::new() else { return };
        let (mut app, rx) = app_with(&repo);
        app.handle_async(AsyncSvnNotification::Status(
            0,
            Ok(vec![entry('M', "a.txt")]),
        ));
        let _ = recv(&rx); // diff request for a.txt
        app.queue.push(InternalEvent::RequestFileDiff);
        app.handle_queue_events();
        assert!(matches!(recv(&rx), AsyncSvnNotification::Diff { .. }));
        app.handle_async(AsyncSvnNotification::Diff {
            path: "a.txt".into(),
            req: Some(1),
            result: diff_ok("Index: a.txt\n===\n@@ -1 +1 @@\n-a\n+b\n"),
        });
        assert!(matches!(app.popups.last(), Some(Popup::Diff(_))));
    }

    #[test]
    fn update_commit_add_revert_async_flows() {
        let Some(repo) = TestRepo::new() else { return };
        let (mut app, rx) = app_with(&repo);

        // update ok → output popup + refresh
        app.handle_async(AsyncSvnNotification::Update(Ok(
            "Updating '.':\nAt revision 1.\n".into(),
        )));
        assert!(matches!(app.popups.last(), Some(Popup::Output(_))));
        assert!(matches!(
            recv(&rx),
            AsyncSvnNotification::Status(..) | AsyncSvnNotification::Log(..)
        ));
        app.handle_async(AsyncSvnNotification::Update(Err("network down".into())));

        // commit ok → clears staged, output popup, refresh (status + log;
        // the failed update above also left a status result in the channel)
        app.status.set_staged(&["a.txt".into()]);
        app.handle_async(AsyncSvnNotification::Commit(Ok(
            "Committed revision 9.\n".into()
        )));
        assert_eq!(app.status.tree.staged_count(), 0);
        assert!(matches!(app.popups.last(), Some(Popup::Output(_))));
        let msgs = [recv(&rx), recv(&rx), recv(&rx)];
        assert!(
            msgs.iter()
                .any(|m| matches!(m, AsyncSvnNotification::Status(..)))
        );
        assert!(
            msgs.iter()
                .any(|m| matches!(m, AsyncSvnNotification::Log(..)))
        );

        // commit error → error popup, staged stays
        app.status.set_staged(&["a.txt".into()]);
        app.handle_async(AsyncSvnNotification::Commit(Err("E170000: stale".into())));
        assert_eq!(app.status.tree.staged_count(), 1);
        assert!(matches!(app.popups.last(), Some(Popup::Msg(_))));

        // add ok → info + refresh (the tree's staged set is authoritative,
        // no write-back); add err → error
        app.handle_async(AsyncSvnNotification::Add(Ok(vec!["b.txt".into()])));
        assert!(matches!(app.popups.last(), Some(Popup::Msg(_))));
        assert!(matches!(recv(&rx), AsyncSvnNotification::Status(..)));
        app.handle_async(AsyncSvnNotification::Add(Err("E155010".into())));

        // revert ok → unstaged + refresh
        app.status.set_staged(&["b.txt".into()]);
        app.handle_async(AsyncSvnNotification::Revert(Ok(vec!["b.txt".into()])));
        assert!(!app.status.tree.staged.contains("b.txt"));
        assert!(matches!(recv(&rx), AsyncSvnNotification::Status(..)));
        app.handle_async(AsyncSvnNotification::Revert(Err("boom".into())));

        // conflict details are read-only: showing them must not refresh
        // or mutate anything
        app.popups.clear();
        app.handle_async(AsyncSvnNotification::ConflictDetails {
            path: "c.txt".into(),
            result: Ok(Some(ConflictDetails {
                path: "c.txt".into(),
                properties: vec!["myprop".into()],
                summary: vec!["incoming file edit upon update".into()],
                sources: vec!["Source left: (file) ^/c.txt@1".into()],
            })),
        });
        match app.popups.last() {
            Some(Popup::Output(p)) => {
                let text: String = p
                    .lines
                    .iter()
                    .map(|l| {
                        l.spans
                            .iter()
                            .map(|s| s.content.as_ref())
                            .collect::<String>()
                    })
                    .collect();
                assert!(text.contains("myprop"), "{text}");
                assert!(text.contains("incoming file edit"), "{text}");
                assert!(text.contains("does not resolve"), "{text}");
            }
            _ => panic!("expected conflict details output popup"),
        }
        app.handle_async(AsyncSvnNotification::ConflictDetails {
            path: "c.txt".into(),
            result: Ok(None),
        });
        assert!(matches!(app.popups.last(), Some(Popup::Msg(_))));
        app.handle_async(AsyncSvnNotification::ConflictDetails {
            path: "c.txt".into(),
            result: Err("boom".into()),
        });
        assert!(matches!(app.popups.last(), Some(Popup::Msg(_))));

        // update to revision ok / err
        app.handle_async(AsyncSvnNotification::UpdateToRevision(Ok(
            "Updated to r1.".into()
        )));
        assert!(matches!(recv(&rx), AsyncSvnNotification::Status(..)));
        app.handle_async(AsyncSvnNotification::UpdateToRevision(Err("boom".into())));
    }

    #[test]
    fn update_preview_lists_incoming_and_local_changes() {
        let Some(repo) = TestRepo::new() else { return };
        let (mut app, _rx) = app_with(&repo);
        app.svn_info = Some(test_info());
        app.pending = 1; // remote_status bumped it
        app.handle_async(AsyncSvnNotification::RemoteStatus(Ok(RemoteStatus {
            head_revision: Some(45),
            entries: vec![
                RemoteStatusEntry {
                    path: "src/remote.rs".into(),
                    local_item: "normal".into(),
                    local_props: "none".into(),
                    remote_item: Some("modified".into()),
                    remote_props: None,
                },
                RemoteStatusEntry {
                    path: "src/local.rs".into(),
                    local_item: "modified".into(),
                    local_props: "none".into(),
                    remote_item: None,
                    remote_props: None,
                },
            ],
        })));
        let Some(Popup::Confirm(p)) = app.popups.last() else {
            panic!("expected update confirmation");
        };
        assert!(p.message.contains("Working copy"), "{}", p.message);
        assert!(p.message.contains("42 revision(s) behind"), "{}", p.message);
        assert!(p.message.contains("Incoming changes (1)"), "{}", p.message);
        assert!(p.message.contains("M src/remote.rs"), "{}", p.message);
        assert!(p.message.contains("Local changes (1)"), "{}", p.message);
        assert!(p.message.contains("M src/local.rs"), "{}", p.message);
        assert!(
            matches!(p.action, Some(ConfirmAction::Update)),
            "update must stay the confirmed action"
        );
    }

    #[test]
    fn update_preview_falls_back_on_remote_status_error() {
        let Some(repo) = TestRepo::new() else { return };
        let (mut app, _rx) = app_with(&repo);
        app.pending = 1;
        app.handle_async(AsyncSvnNotification::RemoteStatus(Err(
            "E170001: authorization failed".into(),
        )));
        let Some(Popup::Confirm(p)) = app.popups.last() else {
            panic!("expected fallback confirmation");
        };
        assert!(p.message.contains("E170001"), "{}", p.message);
        assert!(p.message.contains("update anyway"), "{}", p.message);
        assert!(matches!(p.action, Some(ConfirmAction::Update)));
    }

    #[test]
    fn confirmed_actions_run_real_svn() {
        let Some(repo) = TestRepo::new() else { return };
        let (mut app, rx) = app_with(&repo);

        // commit the staged file
        test_support::write_file(&repo.wc.join("Cargo.toml"), "version = 7\n");
        app.status.set_staged(&["Cargo.toml".into()]);
        app.perform_confirmed(ConfirmAction::Commit {
            message: "bump".into(),
            paths: vec![],
        });
        assert!(matches!(recv(&rx), AsyncSvnNotification::Commit(_)));

        // revert
        test_support::write_file(&repo.wc.join("docs/readme.md"), "# v2\n");
        app.perform_confirmed(ConfirmAction::Revert(vec!["docs/readme.md".into()]));
        assert!(matches!(recv(&rx), AsyncSvnNotification::Revert(_)));

        // update + update to revision + cleanup
        app.perform_confirmed(ConfirmAction::Update);
        assert!(matches!(recv(&rx), AsyncSvnNotification::Update(_)));
        app.perform_confirmed(ConfirmAction::UpdateToRevision(1));
        assert!(matches!(
            recv(&rx),
            AsyncSvnNotification::UpdateToRevision(_)
        ));
        app.perform_confirmed(ConfirmAction::Cleanup);
        assert!(matches!(recv(&rx), AsyncSvnNotification::Cleanup(_)));

        // commit with explicit paths
        app.perform_confirmed(ConfirmAction::Commit {
            message: "docs change".into(),
            paths: vec!["docs/readme.md".into()],
        });
        assert!(matches!(recv(&rx), AsyncSvnNotification::Commit(_)));
    }

    #[test]
    fn confirm_event_opens_popup_and_validates_message() {
        let Some(repo) = TestRepo::new() else { return };
        let (mut app, _rx) = app_with(&repo);
        app.queue
            .push(InternalEvent::Confirm(ConfirmAction::Commit {
                message: "  ".into(),
                paths: vec![],
            }));
        app.handle_queue_events();
        assert!(matches!(app.popups.last(), Some(Popup::Msg(_))));
        assert!(app.popups.len() == 1);

        app.popups.clear();
        // nothing staged -> commit is refused, no confirm popup
        app.queue
            .push(InternalEvent::Confirm(ConfirmAction::Commit {
                message: "good message".into(),
                paths: vec![],
            }));
        app.handle_queue_events();
        assert!(matches!(app.popups.last(), Some(Popup::Msg(_))));

        // staged -> confirm popup
        app.popups.clear();
        app.status.set_staged(&["a.txt".into()]);
        app.queue
            .push(InternalEvent::Confirm(ConfirmAction::Commit {
                message: "good message".into(),
                paths: vec![],
            }));
        app.handle_queue_events();
        assert!(matches!(app.popups.last(), Some(Popup::Confirm(_))));
        app.popups.clear();

        // revert / update / update-to-rev / switch confirmations
        for action in [
            ConfirmAction::Revert(vec!["a.txt".into()]),
            ConfirmAction::Update,
            ConfirmAction::UpdateToRevision(4),
            ConfirmAction::Switch("^/branches/x".into()),
            ConfirmAction::Cleanup,
        ] {
            app.queue.push(InternalEvent::Confirm(action.clone()));
            app.handle_queue_events();
            assert!(
                matches!(app.popups.last(), Some(Popup::Confirm(_))),
                "popup for {action:?}"
            );
            app.popups.clear();
        }
    }

    #[test]
    fn queue_events_update_and_refresh() {
        let Some(repo) = TestRepo::new() else { return };
        let (mut app, rx) = app_with(&repo);
        app.queue.push(InternalEvent::Update(NeedsUpdate::ALL));
        app.handle_queue_events();
        let m1 = recv(&rx);
        let m2 = recv(&rx);
        assert!(matches!(
            m1,
            AsyncSvnNotification::Status(..) | AsyncSvnNotification::Log(..)
        ));
        assert!(matches!(
            m2,
            AsyncSvnNotification::Status(..) | AsyncSvnNotification::Log(..)
        ));

        app.queue.push(InternalEvent::Update(NeedsUpdate::LOG));
        app.handle_queue_events();
        assert!(matches!(recv(&rx), AsyncSvnNotification::Log(..)));

        app.queue.push(InternalEvent::RefreshStatus);
        app.handle_queue_events();
        assert!(matches!(recv(&rx), AsyncSvnNotification::Status(..)));

        app.queue
            .push(InternalEvent::AddFiles(vec!["x.txt".into()]));
        app.handle_queue_events();
        assert!(matches!(recv(&rx), AsyncSvnNotification::Add(_)));

        // OpenCommit focuses the commit pane
        app.queue.push(InternalEvent::OpenCommit);
        app.handle_queue_events();
        assert!(app.status.commit.focused);
        assert_eq!(app.status.focus, crate::status::PaneFocus::Commit);

        // tab switching
        app.queue.push(InternalEvent::SwitchTab(Tab::Log));
        app.handle_queue_events();
        assert_eq!(app.active_tab, Tab::Log);

        // help / close popups / info
        app.queue.push(InternalEvent::OpenHelp);
        app.handle_queue_events();
        assert!(matches!(app.popups.last(), Some(Popup::Help(_))));
        app.queue.push(InternalEvent::ClosePopup);
        app.handle_queue_events();
        assert!(app.popups.is_empty());
        app.queue.push(InternalEvent::ShowInfoMsg("hi".into()));
        app.handle_queue_events();
        assert!(matches!(app.popups.last(), Some(Popup::Msg(_))));
    }

    #[test]
    fn handle_input_routing() {
        let Some(repo) = TestRepo::new() else { return };
        let (mut app, _rx) = app_with(&repo);
        app.handle_async(AsyncSvnNotification::Status(
            0,
            Ok(vec![entry('M', "a.txt")]),
        ));

        // q quits
        app.handle_input(&ts_key(KeyCode::Char('q'))).unwrap();
        assert!(app.quitting);
        app.quitting = false;

        // '?' is consumed by the tree and queues OpenHelp
        app.handle_input(&ts_key(KeyCode::Char('?'))).unwrap();
        app.handle_queue_events();
        assert!(!app.popups.is_empty());
        app.handle_input(&ts_key(KeyCode::Char('q'))).unwrap();
        assert!(!app.quitting, "popup blocks quit");

        // Esc closes the help popup
        app.handle_input(&ts_key(KeyCode::Esc)).unwrap();
        app.handle_queue_events();
        assert!(app.popups.is_empty());

        // Tab cycles focus in status tab
        app.handle_input(&ts_key(KeyCode::Tab)).unwrap();
        assert_eq!(app.status.focus, crate::status::PaneFocus::Diff);
        app.handle_input(&ts_key(KeyCode::Tab)).unwrap();
        assert_eq!(app.status.focus, crate::status::PaneFocus::Commit);

        // Esc returns focus to the tree, then number keys switch tabs
        // (queued by the tree component)
        app.handle_input(&ts_key(KeyCode::Esc)).unwrap();
        assert_eq!(app.status.focus, crate::status::PaneFocus::Tree);
        app.handle_input(&ts_key(KeyCode::Char('2'))).unwrap();
        app.handle_queue_events();
        assert_eq!(app.active_tab, Tab::Log);
        app.handle_input(&ts_key(KeyCode::Char('1'))).unwrap();
        app.handle_queue_events();
        assert_eq!(app.active_tab, Tab::Status);
    }

    #[test]
    fn ignore_tab_edit_save_flow() {
        let Some(repo) = TestRepo::new() else { return };
        let (mut app, rx) = app_with(&repo);
        // '4' opens the .svnignore editor
        app.handle_input(&ts_key(KeyCode::Char('4'))).unwrap();
        app.handle_queue_events();
        assert_eq!(app.active_tab, Tab::Ignore);
        // typing goes into the editor (digits are text, not tab switches)
        for ch in "*.log".chars() {
            app.handle_input(&ts_key(KeyCode::Char(ch))).unwrap();
        }
        assert_eq!(app.ignore.content(), "*.log");
        assert!(app.ignore.is_dirty());
        // Ctrl+s writes the file and triggers a status refresh
        app.handle_input(&crossterm::event::Event::Key(
            crossterm::event::KeyEvent::new(
                KeyCode::Char('s'),
                crossterm::event::KeyModifiers::CONTROL,
            ),
        ))
        .unwrap();
        app.handle_queue_events();
        assert!(matches!(recv(&rx), AsyncSvnNotification::Status(..)));
        assert_eq!(
            std::fs::read_to_string(repo.wc.join(".svnignore")).unwrap(),
            "*.log\n"
        );
        assert!(!app.ignore.is_dirty());
        // Esc returns to the status tab
        app.handle_input(&ts_key(KeyCode::Esc)).unwrap();
        app.handle_queue_events();
        assert_eq!(app.active_tab, Tab::Status);
    }

    #[test]
    fn fatal_error_quits_after_popup_dismissed() {
        let Some(repo) = TestRepo::new() else { return };
        let (mut app, _rx) = app_with(&repo);
        app.fatal_error = Some("fatal".into());
        // popup still open: keys go to popup; after it closes we quit
        app.push_popup(Popup::msg(&app.ctx.clone(), "fatal".into(), true));
        app.handle_input(&ts_key(KeyCode::Char('x'))).unwrap();
        app.handle_queue_events();
        assert!(app.popups.is_empty());
        assert!(app.quitting);
    }

    #[test]
    fn tick_advances_spinner() {
        let Some(repo) = TestRepo::new() else { return };
        let (mut app, _rx) = app_with(&repo);
        let before = app.spinner_frame.get();
        app.tick();
        assert_eq!(app.spinner_frame.get(), before + 1);
    }

    #[test]
    fn async_errors_clear_pending_state() {
        let Some(repo) = TestRepo::new() else { return };
        let (mut app, _rx) = app_with(&repo);
        // a failed fullscreen diff clears the pending request
        app.pending_fullscreen = Some((1, DiffSource::File("a.txt".into())));
        app.handle_async(AsyncSvnNotification::Diff {
            path: "a.txt".into(),
            req: Some(1),
            result: Err("boom".into()),
        });
        assert!(app.pending_fullscreen.is_none());
        app.pending_fullscreen = Some((1, DiffSource::Revision(3, None)));
        app.handle_async(AsyncSvnNotification::RevisionDiff {
            revision: 3,
            req: Some(1),
            result: Err("boom".into()),
        });
        assert!(app.pending_fullscreen.is_none());
        // a failed blame un-pends the matching popup (no endless Loading)
        app.push_popup(Popup::blame(&app.ctx.clone(), "f.rs"));
        app.handle_async(AsyncSvnNotification::Blame {
            path: "f.rs".into(),
            result: Err("boom".into()),
        });
        let still_pending = app
            .popups
            .iter()
            .any(|p| matches!(p, Popup::Blame(b) if b.pending));
        assert!(!still_pending);
    }

    #[test]
    fn maybe_request_diff_only_in_status_tab() {
        let Some(repo) = TestRepo::new() else { return };
        let (mut app, rx) = app_with(&repo);
        app.active_tab = Tab::Log;
        app.maybe_request_diff();
        assert!(app.pending == 0);
        app.active_tab = Tab::Status;
        app.handle_async(AsyncSvnNotification::Status(
            0,
            Ok(vec![entry('M', "a.txt")]),
        ));
        let _ = recv(&rx); // diff request
    }

    #[test]
    fn draw_status_log_and_popups() {
        let Some(repo) = TestRepo::new() else { return };
        let (mut app, _rx) = app_with(&repo);
        app.handle_async(AsyncSvnNotification::Status(
            0,
            Ok(vec![entry('M', "a.txt")]),
        ));
        app.handle_async(AsyncSvnNotification::Log(
            0,
            Ok(vec![log_entry(3, "three")]),
        ));

        // status tab
        let backend = TestBackend::new(120, 40);
        let mut terminal = ratatui::Terminal::new(backend).unwrap();
        terminal.draw(|f| app.draw(f).unwrap()).unwrap();
        let s = terminal
            .backend()
            .buffer()
            .content()
            .iter()
            .map(|c| c.symbol())
            .collect::<String>();
        assert!(s.contains("a.txt"), "{s}");
        assert!(s.contains("Commit message"), "{s}");
        assert!(s.contains("? help"), "{s}");

        // log tab
        app.active_tab = Tab::Log;
        terminal.draw(|f| app.draw(f).unwrap()).unwrap();
        let s2 = terminal
            .backend()
            .buffer()
            .content()
            .iter()
            .map(|c| c.symbol())
            .collect::<String>();
        assert!(s2.contains("three"), "{s2}");
        assert!(s2.contains("Log (svn log)"), "{s2}");

        // popup drawn on top
        app.active_tab = Tab::Status;
        app.push_popup(Popup::msg(&app.ctx.clone(), "popup text".into(), true));
        terminal.draw(|f| app.draw(f).unwrap()).unwrap();
        let s3 = terminal
            .backend()
            .buffer()
            .content()
            .iter()
            .map(|c| c.symbol())
            .collect::<String>();
        assert!(s3.contains("popup text"), "{s3}");
    }

    #[test]
    fn unstaged_child_of_added_dir_stays_out_of_commit_confirmation() {
        let Some(repo) = TestRepo::new() else { return };
        let (mut app, _rx) = app_with(&repo);
        let mut dir = entry('A', "new");
        dir.is_dir = true;
        app.handle_async(AsyncSvnNotification::Status(
            0,
            Ok(vec![dir, entry('A', "new/a.txt"), entry('A', "new/b.txt")]),
        ));
        app.status
            .tree
            .set_staged(&["new".into(), "new/a.txt".into(), "new/b.txt".into()]);
        app.status.tree.unset_staged(&["new/a.txt".to_string()]);
        app.queue
            .push(InternalEvent::Confirm(ConfirmAction::Commit {
                message: "only b".into(),
                paths: vec![],
            }));
        app.handle_queue_events();
        let Some(Popup::Confirm(p)) = app.popups.last() else {
            panic!("expected commit confirmation");
        };
        assert!(p.message.contains("new/b.txt"), "{}", p.message);
        assert!(!p.message.contains("new/a.txt"), "{}", p.message);
    }

    #[test]
    fn repository_path_diff_event_opens_and_reloads() {
        let Some(repo) = TestRepo::new() else { return };
        let (mut app, rx) = app_with(&repo);
        test_support::write_file(&repo.wc.join("Cargo.toml"), "version = 2\n");
        repo.svn(&["commit", "-m", "second"]);
        app.queue.push(InternalEvent::RequestRepositoryPathDiff {
            revision: 2,
            action: 'M',
            path: "Cargo.toml".into(),
        });
        app.handle_queue_events();
        let n = recv(&rx);
        assert!(matches!(
            n,
            AsyncSvnNotification::RevisionDiff { revision: 2, .. }
        ));
        app.handle_async(n);
        let Some(Popup::Diff(p)) = app.popups.last() else {
            panic!("expected diff popup");
        };
        assert_eq!(p.view.title, "Diff r2: Cargo.toml");
        // F5 reloads through the repository-path source as well
        app.queue.push(InternalEvent::RefreshDiff);
        app.handle_queue_events();
        assert!(matches!(
            recv(&rx),
            AsyncSvnNotification::RevisionDiff { revision: 2, .. }
        ));
    }

    #[test]
    fn switch_flow_opens_picker_loads_targets_and_switches() {
        let Some(repo) = TestRepo::new() else { return };
        let (mut app, rx) = app_with(&repo);
        // the branch label in the confirmation comes from `svn info`
        app.svn_info = Some(crate::svn::parser::parse_info(
            "URL: file:///repo/trunk\nRelative URL: ^/trunk\n",
        ));

        app.queue.push(InternalEvent::OpenSwitch);
        app.handle_queue_events();
        assert!(matches!(app.popups.last(), Some(Popup::Switch(_))));
        // opening the picker asked svn for the repository's targets
        assert!(matches!(recv(&rx), AsyncSvnNotification::SwitchTargets(_)));

        // targets arrive: the open popup is filled in place
        app.handle_async(AsyncSvnNotification::SwitchTargets(Ok(vec![
            "^/trunk".into(),
            "^/branches/x".into(),
        ])));
        match app.popups.last() {
            Some(Popup::Switch(p)) => {
                assert!(!p.pending);
                assert_eq!(p.target_count(), 2);
            }
            _ => panic!("expected the switch popup"),
        }

        // the popup's Enter closes it and asks for confirmation; the
        // message names the current and the new branch
        app.queue.push(InternalEvent::ClosePopup);
        app.queue.push(InternalEvent::Confirm(ConfirmAction::Switch(
            "^/branches/x".into(),
        )));
        app.handle_queue_events();
        match app.popups.last() {
            Some(Popup::Confirm(c)) => {
                assert!(c.message.contains("Current: trunk"), "{}", c.message);
                assert!(c.message.contains("Target: ^/branches/x"), "{}", c.message);
            }
            _ => panic!("expected a confirm popup"),
        }
        app.popups.clear();

        // confirming runs svn switch and blocks commits until info refreshes
        app.perform_confirmed(ConfirmAction::Switch("^/branches/x".into()));
        assert!(app.switching_until_info);
        assert!(matches!(recv(&rx), AsyncSvnNotification::Switch(_)));

        // success: info popup + status, log and branch-info refresh
        app.handle_async(AsyncSvnNotification::Switch(Ok("^/branches/x".into())));
        assert!(app.switching_until_info);
        assert!(matches!(app.popups.last(), Some(Popup::Msg(m)) if !m.is_error));
        for _ in 0..3 {
            let m = recv(&rx);
            assert!(
                matches!(
                    m,
                    AsyncSvnNotification::Status(..)
                        | AsyncSvnNotification::Log(..)
                        | AsyncSvnNotification::RefreshInfo(_)
                ),
                "unexpected refresh: {m:?}"
            );
        }

        // failure: error popup and no refresh
        app.popups.clear();
        app.handle_async(AsyncSvnNotification::Switch(Err("boom".into())));
        assert!(matches!(app.popups.last(), Some(Popup::Msg(m)) if m.is_error));

        // the reloaded info replaces the stale branch label; a failed
        // reload is silent (the switch itself already succeeded)
        app.handle_async(AsyncSvnNotification::RefreshInfo(Ok(
            crate::svn::parser::parse_info("Relative URL: ^/branches/x\n"),
        )));
        assert!(!app.switching_until_info);
        assert_eq!(app.svn_info.as_ref().unwrap().branch, "branches/x");
        app.popups.clear();
        app.handle_async(AsyncSvnNotification::RefreshInfo(Err("gone".into())));
        assert!(app.popups.is_empty());
    }

    #[test]
    fn cleanup_flow_confirms_cleans_and_refreshes() {
        let Some(repo) = TestRepo::new() else { return };
        let (mut app, rx) = app_with(&repo);
        let root = repo.wc.to_str().unwrap().to_string();
        app.svn_info = Some(crate::svn::parser::parse_info(&format!(
            "URL: file:///repo\nWorking Copy Root Path: {root}\n"
        )));

        // the confirmation names the working copy it is about to clean
        app.queue
            .push(InternalEvent::Confirm(ConfirmAction::Cleanup));
        app.handle_queue_events();
        match app.popups.last() {
            Some(Popup::Confirm(c)) => {
                assert!(c.message.contains("svn cleanup"), "{}", c.message);
                assert!(c.message.contains(&root), "{}", c.message);
            }
            _ => panic!("expected a confirm popup"),
        }
        app.popups.clear();

        // confirming cleans the working-copy root, not just the start dir
        app.perform_confirmed(ConfirmAction::Cleanup);
        assert!(matches!(recv(&rx), AsyncSvnNotification::Cleanup(Ok(()))));

        // success: info popup + status refresh (no output popup: svn
        // prints nothing on success)
        app.handle_async(AsyncSvnNotification::Cleanup(Ok(())));
        assert!(matches!(app.popups.last(), Some(Popup::Msg(m)) if !m.is_error));
        assert!(matches!(recv(&rx), AsyncSvnNotification::Status(..)));

        // failure: error popup and a refresh anyway (a partial cleanup
        // may have unlocked part of the working copy)
        app.popups.clear();
        app.handle_async(AsyncSvnNotification::Cleanup(Err(
            "svn: E155004: Working copy locked".into(),
        )));
        assert!(matches!(app.popups.last(), Some(Popup::Msg(m)) if m.is_error));
        assert!(matches!(recv(&rx), AsyncSvnNotification::Status(..)));
    }

    #[test]
    fn lock_errors_point_at_the_cleanup_key() {
        let Some(repo) = TestRepo::new() else { return };
        let (mut app, _rx) = app_with(&repo);

        app.show_error("svn commit: svn: E155004: Working copy locked".into());
        match app.popups.last() {
            Some(Popup::Msg(m)) => {
                assert!(m.is_error);
                assert!(m.message.contains(crate::strings::MSG.cleanup_hint));
            }
            _ => panic!("expected an error popup"),
        }

        // unrelated errors are left alone
        app.popups.clear();
        app.show_error("cannot delete patch: permission denied".into());
        match app.popups.last() {
            Some(Popup::Msg(m)) => {
                assert!(!m.message.contains(crate::strings::MSG.cleanup_hint));
            }
            _ => panic!("expected an error popup"),
        }
    }

    #[test]
    fn refresh_after_op_also_refreshes_log_in_log_tab() {
        let Some(repo) = TestRepo::new() else { return };
        let (mut app, rx) = app_with(&repo);
        app.active_tab = Tab::Log;
        app.refresh_after_op();
        let m1 = recv(&rx);
        let m2 = recv(&rx);
        assert!(matches!(
            m1,
            AsyncSvnNotification::Status(..) | AsyncSvnNotification::Log(..)
        ));
        assert!(matches!(
            m2,
            AsyncSvnNotification::Status(..) | AsyncSvnNotification::Log(..)
        ));
    }

    #[test]
    fn commit_is_blocked_during_switch_and_info_refresh() {
        let Some(repo) = TestRepo::new() else { return };
        let (mut app, _rx) = app_with(&repo);
        app.svn_info = Some(test_info());
        let commit = || ConfirmAction::Commit {
            message: "msg".into(),
            paths: vec!["Cargo.toml".into()],
        };

        // a switch whose post-switch svn info has not arrived yet blocks
        // both the confirmation popup and direct execution
        app.switching_until_info = true;
        app.queue.push(InternalEvent::Confirm(commit()));
        app.handle_queue_events();
        assert!(
            matches!(app.popups.last(), Some(Popup::Msg(m)) if m.message.contains(MSG.commit_busy))
        );
        app.popups.clear();
        app.perform_confirmed(commit());
        assert_eq!(app.pending_mutations, 0);
        app.popups.clear();

        // once the refresh completes the confirmation is allowed again
        app.switching_until_info = false;
        app.queue.push(InternalEvent::Confirm(commit()));
        app.handle_queue_events();
        assert!(matches!(app.popups.last(), Some(Popup::Confirm(_))));
    }

    #[test]
    fn queued_cleanup_does_not_replace_running_commit_for_cancel() {
        let Some(repo) = TestRepo::new() else { return };
        let (mut app, _rx) = app_with(&repo);
        app.begin_mutation("svn commit");
        app.begin_mutation("svn cleanup");
        assert_eq!(app.pending_mutations, 2);
        assert_eq!(
            app.operation.as_ref().map(|(l, _)| l.as_str()),
            Some("svn commit"),
            "queued cleanup must not overwrite the running commit label"
        );
        app.request_cancel_operation();
        let Some(Popup::Msg(m)) = app.popups.last() else {
            panic!("expected non-cancellable message");
        };
        assert!(
            m.message.contains("cannot be cancelled safely"),
            "{}",
            m.message
        );
        assert!(
            !app.popups.iter().any(|p| matches!(p, Popup::Confirm(_))),
            "must not offer to cancel a commit"
        );

        // A stale cancel confirmation naming the queued job's id must not
        // kill the running commit either.
        app.popups.clear();
        app.perform_confirmed(ConfirmAction::CancelOperation(2));
        let Some(Popup::Msg(m)) = app.popups.last() else {
            panic!("expected stale-cancel rejection");
        };
        assert!(m.message.contains("already finished"), "{}", m.message);
        assert_eq!(app.pending_mutations, 2);
    }

    #[test]
    fn cancel_operation_only_for_safe_mutations() {
        let Some(repo) = TestRepo::new() else { return };
        let (mut app, _rx) = app_with(&repo);
        // nothing running
        app.request_cancel_operation();
        assert!(matches!(app.popups.last(), Some(Popup::Msg(_))));
        app.popups.clear();

        // update is cancellable and goes through a confirmation
        app.begin_mutation("svn update");
        app.request_cancel_operation();
        app.handle_queue_events();
        assert!(matches!(
            app.popups.last(),
            Some(Popup::Confirm(p))
                if matches!(p.action, Some(ConfirmAction::CancelOperation(_)))
        ));
        app.popups.clear();

        // commit must not be killed mid-transaction
        app.operation = Some(("svn commit".into(), Instant::now()));
        app.request_cancel_operation();
        assert!(matches!(app.popups.last(), Some(Popup::Msg(_))));
    }

    #[test]
    fn cancelled_operation_error_becomes_an_info_message() {
        let Some(repo) = TestRepo::new() else { return };
        let (mut app, _rx) = app_with(&repo);
        app.show_error("svn update: operation cancelled".into());
        match app.popups.last() {
            Some(Popup::Msg(p)) => assert!(!p.is_error, "cancel is not an error"),
            _ => panic!("expected info popup"),
        }
    }

    #[test]
    fn repo_tab_activates_and_applies_list() {
        let Some(repo) = TestRepo::new() else { return };
        let (mut app, rx) = app_with(&repo);
        app.activate_tab(Tab::Repo);
        app.handle_queue_events();
        assert!(matches!(
            recv(&rx),
            AsyncSvnNotification::RepoList { url, .. } if url == "^/"
        ));
        assert!(app.repo.pending);
        app.handle_async(AsyncSvnNotification::RepoList {
            url: "^/".into(),
            result: Ok(vec![("src".into(), true), ("Cargo.toml".into(), false)]),
        });
        assert!(!app.repo.pending);
        assert_eq!(app.repo.visible().len(), 2);
        assert!(matches!(app.active_tab, Tab::Repo));
    }

    #[test]
    fn info_stores_branch_and_status_bar_shows_it() {
        let Some(repo) = TestRepo::new() else { return };
        let (mut app, _rx) = app_with(&repo);
        app.handle_async(AsyncSvnNotification::Info(Ok(test_info())));
        assert_eq!(app.svn_info.as_ref().unwrap().branch, "trunk");
        let backend = TestBackend::new(120, 40);
        let mut terminal = ratatui::Terminal::new(backend).unwrap();
        terminal.draw(|f| app.draw(f).unwrap()).unwrap();
        let s = terminal
            .backend()
            .buffer()
            .content()
            .iter()
            .map(|c| c.symbol())
            .collect::<String>();
        assert!(s.contains("[trunk]"), "{s}");
    }

    #[test]
    fn repo_info_key_shows_output_popup() {
        let Some(repo) = TestRepo::new() else { return };
        let (mut app, rx) = app_with(&repo);
        // 'i' is a global app-level key
        app.handle_input(&ts_key(KeyCode::Char('i'))).unwrap();
        assert!(app.pending > 0);
        match recv(&rx) {
            AsyncSvnNotification::RepoInfo(Ok(pair)) => {
                let (local, head) = *pair;
                assert!(local.url.contains("file://"), "{local:?}");
                assert!(head.is_some(), "file:// repo answers the HEAD query");
            }
            other => panic!("unexpected: {other:?}"),
        }
        // the composed overview lands in a scrollable output popup
        app.handle_async(AsyncSvnNotification::Status(
            0,
            Ok(vec![entry('M', "a.txt"), entry('?', "b.txt")]),
        ));
        app.status.tree.set_staged(&["a.txt".into()]);
        let mut head = test_info();
        head.revision = 10;
        app.handle_async(AsyncSvnNotification::RepoInfo(Ok(Box::new((
            test_info(),
            Some(head),
        )))));
        let Some(Popup::Output(o)) = app.popups.last() else {
            panic!("expected output popup");
        };
        assert_eq!(o.title, "Repo info");
        let text = o
            .lines
            .iter()
            .map(|l| l.to_string())
            .collect::<Vec<_>>()
            .join("\n");
        assert!(text.contains("URL:           file:///repo/trunk"), "{text}");
        assert!(text.contains("HEAD:          r10"), "{text}");
        assert!(text.contains("7 revisions behind"), "{text}");
        assert!(text.contains("1 modified, 1 unversioned"), "{text}");
        assert!(text.contains("Staged for commit: 1"), "{text}");
        // styling: the behind warning uses the warning colour, counts
        // carry their status semantics (M = warning, ? = warning)
        let theme = Theme::default();
        let behind = o
            .lines
            .iter()
            .find(|l| l.to_string().contains("revisions behind"))
            .unwrap();
        assert_eq!(
            behind.spans.last().unwrap().style.fg,
            theme.status_modified.fg
        );
        let changes = o
            .lines
            .iter()
            .find(|l| l.to_string().contains("modified"))
            .unwrap();
        assert_eq!(
            changes.spans[1].style.fg, theme.status_modified.fg,
            "modified count"
        );
        assert_eq!(
            changes.spans[3].style.fg, theme.status_unversioned.fg,
            "unversioned count"
        );
        // unreachable repo: HEAD marked unknown, no panic
        app.handle_async(AsyncSvnNotification::RepoInfo(Ok(Box::new((
            test_info(),
            None,
        )))));
        let Some(Popup::Output(o2)) = app.popups.last() else {
            panic!("expected output popup");
        };
        let text2 = o2
            .lines
            .iter()
            .map(|l| l.to_string())
            .collect::<Vec<_>>()
            .join("\n");
        assert!(
            text2.contains("unknown (repository unreachable)"),
            "{text2}"
        );
        // error path: plain error message instead
        app.popups.clear();
        app.handle_async(AsyncSvnNotification::RepoInfo(Err("boom".into())));
        let Some(Popup::Msg(m)) = app.popups.last() else {
            panic!("expected error popup");
        };
        assert!(m.is_error);
        assert!(m.message.contains("boom"), "{}", m.message);
    }

    #[test]
    fn commit_confirm_shows_branch_and_file_list() {
        let Some(repo) = TestRepo::new() else { return };
        let (mut app, _rx) = app_with(&repo);
        app.handle_async(AsyncSvnNotification::Info(Ok(test_info())));
        app.handle_async(AsyncSvnNotification::Status(
            0,
            Ok(vec![entry('M', "a.txt"), entry('M', "src/b.rs")]),
        ));
        app.status.set_staged(&["src/b.rs".into()]);
        app.queue
            .push(InternalEvent::Confirm(ConfirmAction::Commit {
                message: "my commit".into(),
                paths: vec![],
            }));
        app.handle_queue_events();
        let Some(Popup::Confirm(p)) = app.popups.last() else {
            panic!("expected confirm popup");
        };
        assert!(p.message.contains("Target branch: trunk"), "{}", p.message);
        assert!(p.message.contains("M src/b.rs"), "{}", p.message);
        // only the staged file is listed
        assert!(!p.message.contains("a.txt"), "{}", p.message);
        assert!(p.message.contains("\"my commit\""), "{}", p.message);
    }

    #[test]
    fn commit_confirm_truncates_long_file_list() {
        let Some(repo) = TestRepo::new() else { return };
        let (mut app, _rx) = app_with(&repo);
        app.handle_async(AsyncSvnNotification::Info(Ok(test_info())));
        let names: Vec<String> = (0..10).map(|i| format!("f{i:02}.txt")).collect();
        app.handle_async(AsyncSvnNotification::Status(
            0,
            Ok(names.iter().map(|n| entry('M', n)).collect()),
        ));
        app.status.set_staged(&names);
        app.queue
            .push(InternalEvent::Confirm(ConfirmAction::Commit {
                message: "many files".into(),
                paths: vec![],
            }));
        app.handle_queue_events();
        let Some(Popup::Confirm(p)) = app.popups.last() else {
            panic!("expected confirm popup");
        };
        // only the first MAX_LISTED (8) files are listed, then a summary
        assert!(p.message.contains("(10 files)"), "{}", p.message);
        assert!(p.message.contains("  M f00.txt"), "{}", p.message);
        assert!(p.message.contains("  M f07.txt"), "{}", p.message);
        assert!(!p.message.contains("f08.txt"), "{}", p.message);
        assert!(p.message.contains("… and 2 more"), "{}", p.message);
    }

    #[test]
    fn patch_confirm_messages_name_the_patch_file() {
        let Some(repo) = TestRepo::new() else { return };
        let (mut app, _rx) = app_with(&repo);
        app.queue
            .push(InternalEvent::Confirm(ConfirmAction::ApplyPatch(
                PathBuf::from("/patches/fix-thing.patch"),
            )));
        app.handle_queue_events();
        let Some(Popup::Confirm(p)) = app.popups.last() else {
            panic!("expected confirm popup");
        };
        assert!(p.message.contains(MSG.apply_patch_confirm), "{}", p.message);
        assert!(p.message.contains("fix-thing.patch"), "{}", p.message);
        app.popups.clear();
        app.queue
            .push(InternalEvent::Confirm(ConfirmAction::DeletePatch(
                PathBuf::from("/patches/fix-thing.patch"),
            )));
        app.handle_queue_events();
        let Some(Popup::Confirm(p)) = app.popups.last() else {
            panic!("expected confirm popup");
        };
        assert!(
            p.message.contains(MSG.delete_patch_confirm),
            "{}",
            p.message
        );
        assert!(p.message.contains("fix-thing.patch"), "{}", p.message);
    }

    #[test]
    fn update_confirm_shows_working_copy_path() {
        let Some(repo) = TestRepo::new() else { return };
        let (mut app, _rx) = app_with(&repo);

        // with svn info loaded: use the Working Copy Root Path
        app.handle_async(AsyncSvnNotification::Info(Ok(test_info())));
        app.queue
            .push(InternalEvent::Confirm(ConfirmAction::Update));
        app.handle_queue_events();
        let Some(Popup::Confirm(p)) = app.popups.last() else {
            panic!("expected confirm popup");
        };
        assert!(
            p.message.contains("Working copy: /home/user/wc"),
            "{}",
            p.message
        );
        app.popups.clear();

        // without svn info: fall back to the startup directory
        let (mut app2, _rx2) = app_with(&repo);
        app2.queue
            .push(InternalEvent::Confirm(ConfirmAction::UpdateToRevision(2)));
        app2.handle_queue_events();
        let Some(Popup::Confirm(p2)) = app2.popups.last() else {
            panic!("expected confirm popup");
        };
        assert!(p2.message.contains("(r2)"), "{}", p2.message);
        assert!(
            p2.message
                .contains(&format!("Working copy: {}", repo.wc.display())),
            "{}",
            p2.message
        );
    }

    #[test]
    fn log_search_popup_flow() {
        let Some(repo) = TestRepo::new() else { return };
        let (mut app, rx) = app_with(&repo);
        app.handle_async(AsyncSvnNotification::Log(
            0,
            Ok(vec![log_entry(3, "third"), log_entry(2, "second")]),
        ));

        // OpenLogSearch opens the popup pre-filled with the current filter
        app.log.set_filter("thi".into());
        app.queue.push(InternalEvent::OpenLogSearch);
        app.handle_queue_events();
        assert!(matches!(app.popups.last(), Some(Popup::LogSearch(_))));

        // typing in the popup live-filters the loaded list
        app.queue
            .push(InternalEvent::LogSearchInput("second".into()));
        app.handle_queue_events();
        assert_eq!(app.log.selection_revision(), Some(2));

        // Enter in the popup → full-history search on a real repo
        app.popups.clear();
        app.queue.push(InternalEvent::SearchLog("second".into()));
        app.handle_queue_events();
        assert!(matches!(
            recv(&rx),
            AsyncSvnNotification::LogSearch { result: Ok(_), .. }
        ));

        // results replace the list; errors open a message popup
        app.handle_async(AsyncSvnNotification::LogSearch {
            pattern: "second".into(),
            result: Ok(vec![log_entry(2, "second")]),
        });
        assert_eq!(app.log.selection_revision(), Some(2));
        app.handle_async(AsyncSvnNotification::LogSearch {
            pattern: "second".into(),
            result: Err("boom".into()),
        });
        assert!(matches!(app.popups.last(), Some(Popup::Msg(_))));
    }

    #[test]
    fn status_filter_popup_flow() {
        let Some(repo) = TestRepo::new() else { return };
        let (mut app, _rx) = app_with(&repo);
        app.handle_async(AsyncSvnNotification::Status(
            0,
            Ok(vec![entry('M', "alpha.txt"), entry('?', "beta.txt")]),
        ));

        // OpenStatusFilter opens the popup pre-filled with the current filter
        app.status.tree.set_filter("al".into());
        app.queue.push(InternalEvent::OpenStatusFilter);
        app.handle_queue_events();
        assert!(matches!(app.popups.last(), Some(Popup::StatusFilter(_))));

        // typing in the popup live-filters the status tree
        app.queue
            .push(InternalEvent::StatusFilterInput("beta".into()));
        app.handle_queue_events();
        assert_eq!(app.status.tree.filter(), "beta");
        assert_eq!(app.status.tree.visible_len(), 1);
        assert_eq!(
            app.status.tree.selection_path().as_deref(),
            Some("beta.txt")
        );

        // Esc in the status tab with an active filter clears it
        app.popups.clear();
        app.handle_input(&ts_key(KeyCode::Esc)).unwrap();
        assert!(app.status.tree.filter().is_empty());
        assert_eq!(app.status.tree.visible_len(), 2);
    }

    #[test]
    fn log_load_more_flow() {
        let Some(repo) = TestRepo::new() else { return };
        let (mut app, rx) = app_with(&repo);
        // pretend the list ends at r2 so older pages exist
        app.handle_async(AsyncSvnNotification::Log(
            0,
            Ok(vec![log_entry(3, "third"), log_entry(2, "second")]),
        ));

        app.queue.push(InternalEvent::LogLoadMore);
        app.handle_queue_events();
        assert!(matches!(
            recv(&rx),
            AsyncSvnNotification::LogAppend { result: Ok(_), .. }
        ));

        // error path (the tail is still r2, so the result is current):
        // popup + the component can retry
        app.handle_async(AsyncSvnNotification::LogAppend {
            before_rev: 2,
            result: Err("boom".into()),
        });
        assert!(matches!(app.popups.last(), Some(Popup::Msg(_))));
        app.popups.clear();

        app.handle_async(AsyncSvnNotification::LogAppend {
            before_rev: 2,
            result: Ok(vec![log_entry(1, "first")]),
        });
        assert_eq!(app.log.entries.len(), 3);

        // oldest is r1 now: the event is a no-op (no svn call)
        app.queue.push(InternalEvent::LogLoadMore);
        app.handle_queue_events();
        assert!(rx.recv_timeout(Duration::from_millis(200)).is_err());
    }

    #[test]
    fn my_commits_toggle_prefetch_reveal_and_stale_results() {
        let Some(repo) = TestRepo::new() else { return };
        let (mut app, rx) = app_with(&repo);
        app.active_tab = Tab::Log;
        app.me = Some("alice".into());

        // Load a normal log first so we also have a pre-mine request id.
        app.queue.push(InternalEvent::Update(NeedsUpdate::LOG));
        app.handle_queue_events();
        let plain = recv(&rx);
        let AsyncSvnNotification::Log(plain_id, _) = plain else {
            panic!("expected plain log request");
        };
        app.handle_async(plain);

        // `m` enters the filtered view and issues a latest-200 scan.
        app.queue.push(InternalEvent::ToggleMyCommits);
        app.handle_queue_events();
        let AsyncSvnNotification::LogMine { id, .. } = recv(&rx) else {
            panic!("expected my-commits scan");
        };
        assert_eq!(app.log.my_author(), Some("alice"));
        assert!(app.log.pending);

        // A plain log issued before `m` finishing late must not overwrite it.
        app.handle_async(AsyncSvnNotification::Log(
            plain_id,
            Ok(vec![log_entry(99, "stale")]),
        ));
        assert_eq!(app.log.my_author(), Some("alice"));
        assert!(app.log.entries.is_empty());

        // A mismatched mine request id is stale too.
        app.handle_async(AsyncSvnNotification::LogMine {
            id: id + 100,
            result: Ok(LogPage {
                entries: vec![log_entry(1, "stale")],
                next_before: None,
            }),
        });
        assert!(app.log.entries.is_empty());

        // Initial page: 30 own commits from the latest 200 scan. Older
        // history exists, so App immediately starts a background prefetch.
        let initial: Vec<LogEntry> = (31..=60)
            .rev()
            .map(|r| log_entry_by(r, &format!("mine {r}"), "alice"))
            .collect();
        app.handle_async(AsyncSvnNotification::LogMine {
            id,
            result: Ok(LogPage {
                entries: initial,
                next_before: Some(31),
            }),
        });
        assert_eq!(app.log.entries.len(), 30);
        assert!(!app.log.pending);
        // A stale normal pagination page whose before_rev happens to equal
        // the filtered tail must not be appended into the mine view.
        app.handle_async(AsyncSvnNotification::LogAppend {
            before_rev: 31,
            result: Ok(vec![log_entry(30, "not mine")]),
        });
        assert_eq!(app.log.entries.len(), 30);
        let AsyncSvnNotification::LogMineAppend {
            id: prefetch_id, ..
        } = recv(&rx)
        else {
            panic!("expected background my-commits prefetch");
        };

        // Prefetched batch is buffered, not shown before the bottom.
        let older: Vec<LogEntry> = (11..=30)
            .rev()
            .map(|r| log_entry_by(r, &format!("mine {r}"), "alice"))
            .collect();
        app.handle_async(AsyncSvnNotification::LogMineAppend {
            id: prefetch_id,
            result: Ok(LogPage {
                entries: older,
                next_before: Some(11),
            }),
        });
        assert_eq!(app.log.entries.len(), 30);

        // Moving to the bottom reveals those 20 and starts the next prefetch.
        app.handle_input(&ts_key(KeyCode::End)).unwrap();
        app.handle_queue_events();
        assert_eq!(app.log.entries.len(), 50);
        let AsyncSvnNotification::LogMineAppend { id: next_id, .. } = recv(&rx) else {
            panic!("expected next background prefetch");
        };

        // Toggling `m` off returns to the normal log; the in-flight prefetch
        // becomes stale and must not mutate the list.
        app.handle_input(&ts_key(KeyCode::Char('m'))).unwrap();
        app.handle_queue_events();
        let AsyncSvnNotification::Log(plain_id2, _) = recv(&rx) else {
            panic!("expected plain log reload");
        };
        assert_eq!(app.log.my_author(), None);
        app.handle_async(AsyncSvnNotification::LogMineAppend {
            id: next_id,
            result: Ok(LogPage {
                entries: vec![log_entry(1, "stale")],
                next_before: None,
            }),
        });
        assert_eq!(app.log.entries.len(), 50);
        app.handle_async(AsyncSvnNotification::Log(
            plain_id2,
            Ok(vec![log_entry(70, "normal")]),
        ));
        assert_eq!(app.log.entries.len(), 1);
        assert_eq!(app.log.selection_revision(), Some(70));
    }

    #[test]
    fn my_commits_unknown_author_and_errors() {
        let Some(repo) = TestRepo::new() else { return };
        let (mut app, rx) = app_with(&repo);
        app.active_tab = Tab::Log;

        // No author known: no svn request, just an explanatory popup.
        app.queue.push(InternalEvent::ToggleMyCommits);
        app.handle_queue_events();
        let Some(Popup::Msg(m)) = app.popups.last() else {
            panic!("expected unknown-author popup");
        };
        assert!(m.message.contains(MSG.unknown_author), "{}", m.message);
        assert!(rx.recv_timeout(Duration::from_millis(100)).is_err());
        assert_eq!(app.log.my_author(), None);

        app.me = Some("alice".into());
        app.popups.clear();
        app.queue.push(InternalEvent::ToggleMyCommits);
        app.handle_queue_events();
        let AsyncSvnNotification::LogMine { id, .. } = recv(&rx) else {
            panic!("expected my-commits scan");
        };
        // Initial failure leaves the tab out of Loading and shows the error.
        app.handle_async(AsyncSvnNotification::LogMine {
            id,
            result: Err("boom".into()),
        });
        assert!(matches!(app.popups.last(), Some(Popup::Msg(_))));
        assert!(!app.log.pending);
        app.popups.clear();

        // Retry via F5 (still in mine mode) and answer with one commit plus
        // more history -> auto prefetch starts.
        app.queue.push(InternalEvent::Update(NeedsUpdate::LOG));
        app.handle_queue_events();
        let AsyncSvnNotification::LogMine { id, .. } = recv(&rx) else {
            panic!("expected mine scan retry");
        };
        app.handle_async(AsyncSvnNotification::LogMine {
            id,
            result: Ok(LogPage {
                entries: vec![log_entry_by(5, "mine", "alice")],
                next_before: Some(5),
            }),
        });
        let AsyncSvnNotification::LogMineAppend { id: prefetch1, .. } = recv(&rx) else {
            panic!("expected prefetch");
        };

        // Ordinary prefetch failure shows an error and allows a retry when
        // the user next reaches the bottom.
        app.handle_async(AsyncSvnNotification::LogMineAppend {
            id: prefetch1,
            result: Err("boom".into()),
        });
        assert!(matches!(app.popups.last(), Some(Popup::Msg(_))));
        app.popups.clear();
        app.handle_input(&ts_key(KeyCode::End)).unwrap();
        app.handle_queue_events();
        let AsyncSvnNotification::LogMineAppend { id: prefetch2, .. } = recv(&rx) else {
            panic!("expected prefetch retry");
        };
        // E195012 is the normal end of path history: no error popup.
        app.handle_async(AsyncSvnNotification::LogMineAppend {
            id: prefetch2,
            result: Err("svn: E195012: path history starts here".into()),
        });
        assert!(app.popups.is_empty());
        app.handle_input(&ts_key(KeyCode::End)).unwrap();
        app.handle_queue_events();
        assert!(rx.recv_timeout(Duration::from_millis(100)).is_err());
    }

    #[test]
    fn out_of_order_log_results_are_dropped() {
        let Some(repo) = TestRepo::new() else { return };
        let (mut app, rx) = app_with(&repo);
        app.handle_async(AsyncSvnNotification::Log(
            0,
            Ok(vec![log_entry(3, "third"), log_entry(2, "second")]),
        ));

        // a search starts (full history, usually slower than the paged
        // log); while it is in flight the tail is still r2
        app.queue.push(InternalEvent::SearchLog("fix".into()));
        app.handle_queue_events();
        assert!(matches!(recv(&rx), AsyncSvnNotification::LogSearch { .. }));
        // the stale pagination page arrives after the search started and
        // must be dropped, not appended into the search results
        app.handle_async(AsyncSvnNotification::LogAppend {
            before_rev: 2,
            result: Ok(vec![log_entry(1, "first")]),
        });
        assert_eq!(app.log.entries.len(), 2, "stale append must be dropped");
        // a stale append error is dropped silently too (no error popup)
        app.handle_async(AsyncSvnNotification::LogAppend {
            before_rev: 2,
            result: Err("boom".into()),
        });
        assert!(app.popups.is_empty());

        // a newer search replaces the first one; the old result is stale
        app.queue.push(InternalEvent::SearchLog("other".into()));
        app.handle_queue_events();
        let _ = recv(&rx);
        app.handle_async(AsyncSvnNotification::LogSearch {
            pattern: "fix".into(),
            result: Ok(vec![log_entry(9, "stale")]),
        });
        assert_eq!(app.log.entries.len(), 2, "superseded search dropped");
        // the current search applies
        app.handle_async(AsyncSvnNotification::LogSearch {
            pattern: "other".into(),
            result: Ok(vec![log_entry(2, "second")]),
        });
        assert_eq!(app.log.entries.len(), 1);

        // Esc/refresh cleared the search: a late search result must not
        // overwrite the fresh list
        app.log.clear_search();
        // A fresh plain-log request has an id allocated after the search;
        // id 0 would be a pre-search request and is deliberately dropped.
        app.handle_async(AsyncSvnNotification::Log(
            999,
            Ok(vec![log_entry(5, "five")]),
        ));
        app.handle_async(AsyncSvnNotification::LogSearch {
            pattern: "other".into(),
            result: Ok(vec![log_entry(9, "stale")]),
        });
        assert_eq!(app.log.entries[0].revision, 5);
        // stale search error: no popup, search state untouched
        app.handle_async(AsyncSvnNotification::LogSearch {
            pattern: "other".into(),
            result: Err("boom".into()),
        });
        assert!(app.popups.is_empty());

        // a current append error (tail r5 matches) still shows the error
        app.handle_async(AsyncSvnNotification::LogAppend {
            before_rev: 5,
            result: Err("boom".into()),
        });
        assert!(matches!(app.popups.last(), Some(Popup::Msg(_))));
    }

    #[test]
    fn typing_in_search_popup_clears_server_search() {
        let Some(repo) = TestRepo::new() else { return };
        let (mut app, rx) = app_with(&repo);
        app.handle_async(AsyncSvnNotification::Log(
            0,
            Ok(vec![log_entry(3, "third"), log_entry(2, "second")]),
        ));
        // run a full-history search and apply its results
        app.queue.push(InternalEvent::SearchLog("second".into()));
        app.handle_queue_events();
        let _ = recv(&rx);
        app.handle_async(AsyncSvnNotification::LogSearch {
            pattern: "second".into(),
            result: Ok(vec![log_entry(2, "second")]),
        });
        assert!(app.log.search_pattern().is_some());
        // typing in the popup switches back to live filtering, otherwise
        // the input would be dead (visible_indices ignores the filter
        // while search results are shown)
        app.queue.push(InternalEvent::LogSearchInput("thi".into()));
        app.handle_queue_events();
        assert!(app.log.search_pattern().is_none());
        assert_eq!(app.log.filter(), "thi");
    }

    #[test]
    fn range_diff_flow() {
        let Some(repo) = TestRepo::new() else { return };
        let (mut app, rx) = app_with(&repo);
        app.queue
            .push(InternalEvent::RequestRangeDiff(vec![3, 1, 2]));
        app.handle_queue_events();
        assert!(matches!(
            recv(&rx),
            AsyncSvnNotification::RangeDiff { from: 1, to: 3, .. }
        ));
        app.handle_async(AsyncSvnNotification::RangeDiff {
            from: 1,
            to: 3,
            req: Some(1),
            result: diff_ok("Index: a\n===\n@@ -1 +1 @@\n-a\n+b\n"),
        });
        assert!(matches!(app.popups.last(), Some(Popup::Diff(_))));
        // error path clears the pending request
        app.queue.push(InternalEvent::RequestRangeDiff(vec![1, 2]));
        app.handle_queue_events();
        let _ = recv(&rx);
        app.handle_async(AsyncSvnNotification::RangeDiff {
            from: 1,
            to: 2,
            req: Some(2),
            result: Err("boom".into()),
        });
        assert!(app.pending_fullscreen.is_none());
    }

    #[test]
    fn fullscreen_diff_result_requires_matching_token() {
        let Some(repo) = TestRepo::new() else { return };
        let (mut app, rx) = app_with(&repo);
        app.queue.push(InternalEvent::RequestRevisionDiff(3, None));
        app.handle_queue_events();
        assert!(matches!(
            recv(&rx),
            AsyncSvnNotification::RevisionDiff {
                revision: 3,
                req: Some(1),
                ..
            }
        ));
        // a second fullscreen request while one is in flight is ignored:
        // no new svn call, the pending slot is untouched
        app.queue.push(InternalEvent::RequestRevisionDiff(3, None));
        app.handle_queue_events();
        assert!(rx.recv_timeout(Duration::from_millis(200)).is_err());
        assert!(matches!(app.pending_fullscreen, Some((1, _))));
        // a token-less status-pane preview never opens a popup either
        app.handle_async(AsyncSvnNotification::Diff {
            path: "a.txt".into(),
            req: None,
            result: diff_ok("Index: a.txt\n===\n@@ -1 +1 @@\n-a\n+b\n"),
        });
        assert!(!matches!(app.popups.last(), Some(Popup::Diff(_))));
        assert!(app.pending_fullscreen.is_some());
        // a result with a foreign token is dropped
        app.handle_async(AsyncSvnNotification::RevisionDiff {
            revision: 3,
            req: Some(99),
            result: diff_ok("Index: x\n===\n@@ -1 +1 @@\n-a\n+b\n"),
        });
        assert!(!matches!(app.popups.last(), Some(Popup::Diff(_))));
        assert!(app.pending_fullscreen.is_some());
        // the current token opens the popup and clears the pending request
        app.handle_async(AsyncSvnNotification::RevisionDiff {
            revision: 3,
            req: Some(1),
            result: diff_ok("Index: x\n===\n@@ -1 +1 @@\n-a\n+b\n"),
        });
        assert!(matches!(app.popups.last(), Some(Popup::Diff(_))));
        assert!(app.pending_fullscreen.is_none());
        // with the slot free again, a new request goes through
        app.popups.clear();
        app.queue.push(InternalEvent::RequestRevisionDiff(3, None));
        app.handle_queue_events();
        assert!(matches!(
            recv(&rx),
            AsyncSvnNotification::RevisionDiff {
                revision: 3,
                req: Some(2),
                ..
            }
        ));
    }

    #[test]
    fn file_history_flow() {
        let Some(repo) = TestRepo::new() else { return };
        let (mut app, rx) = app_with(&repo);
        app.handle_async(AsyncSvnNotification::Status(
            0,
            Ok(vec![entry('M', "main.rs")]),
        ));
        assert!(matches!(recv(&rx), AsyncSvnNotification::Diff { .. }));
        // request history of the selected file
        app.queue.push(InternalEvent::RequestFileHistory);
        app.handle_queue_events();
        assert!(matches!(app.popups.last(), Some(Popup::FileLog(_))));
        assert!(matches!(recv(&rx), AsyncSvnNotification::FileLog { .. }));
        app.handle_async(AsyncSvnNotification::FileLog {
            path: "main.rs".into(),
            result: Ok(vec![log_entry(3, "three")]),
        });
        let loaded = app
            .popups
            .iter()
            .any(|p| matches!(p, Popup::FileLog(fl) if !fl.pending && fl.entries.len() == 1));
        assert!(loaded);
        // error path: popup leaves Loading state, error is shown
        app.handle_async(AsyncSvnNotification::FileLog {
            path: "main.rs".into(),
            result: Err("boom".into()),
        });
        assert!(app.popups.iter().any(|p| matches!(p, Popup::Msg(_))));

        // unversioned file → error message, no popup
        app.popups.clear();
        app.handle_async(AsyncSvnNotification::Status(
            0,
            Ok(vec![entry('?', "new.txt")]),
        ));
        assert!(matches!(recv(&rx), AsyncSvnNotification::Diff { .. }));
        app.queue.push(InternalEvent::RequestFileHistory);
        app.handle_queue_events();
        assert!(matches!(app.popups.last(), Some(Popup::Msg(_))));
        assert!(!app.popups.iter().any(|p| matches!(p, Popup::FileLog(_))));
    }

    #[test]
    fn file_history_paging() {
        let Some(repo) = TestRepo::new() else { return };
        let (mut app, rx) = app_with(&repo);
        app.push_popup(Popup::file_log(&app.ctx.clone(), "main.rs"));
        // first page: 50 revisions, oldest is r11
        let page: Vec<_> = (11..=60u64).rev().map(|r| log_entry(r, "m")).collect();
        app.handle_async(AsyncSvnNotification::FileLog {
            path: "main.rs".into(),
            result: Ok(page),
        });
        // the popup asks for the next page from its oldest revision
        app.queue.push(InternalEvent::FileLogLoadMore {
            path: "main.rs".into(),
            before_rev: 11,
            stop_on_copy: false,
        });
        app.handle_queue_events();
        assert!(matches!(
            recv(&rx),
            AsyncSvnNotification::FileLogAppend {
                path,
                before_rev: 11,
                ..
            } if path == "main.rs"
        ));
        // a stale page (the list moved on) is dropped, not appended
        app.handle_async(AsyncSvnNotification::FileLogAppend {
            path: "main.rs".into(),
            before_rev: 99,
            result: Ok(vec![log_entry(1, "stale")]),
        });
        let len = app
            .popups
            .iter()
            .find_map(|p| match p {
                Popup::FileLog(fl) => Some(fl.entries.len()),
                _ => None,
            })
            .unwrap();
        assert_eq!(len, 50);
        // the matching page appends
        app.handle_async(AsyncSvnNotification::FileLogAppend {
            path: "main.rs".into(),
            before_rev: 11,
            result: Ok(vec![log_entry(10, "ten")]),
        });
        let fl = app
            .popups
            .iter()
            .find_map(|p| match p {
                Popup::FileLog(fl) => Some(fl),
                _ => None,
            })
            .unwrap();
        assert_eq!(fl.entries.len(), 51);
        assert_eq!(fl.oldest_revision(), Some(10));
        // the start of the history (E195012) is not an error: the popup
        // keeps its list and stops paging
        app.handle_async(AsyncSvnNotification::FileLogAppend {
            path: "main.rs".into(),
            before_rev: 10,
            result: Err("svn: E195012: Unable to find repository location".into()),
        });
        assert!(
            app.popups.iter().all(|p| !matches!(p, Popup::Msg(_))),
            "E195012 must not pop an error"
        );
        let len = app
            .popups
            .iter()
            .find_map(|p| match p {
                Popup::FileLog(fl) => Some(fl.entries.len()),
                _ => None,
            })
            .unwrap();
        assert_eq!(len, 51, "the list must survive the end of history");
        // an older page for a popup that is gone is dropped silently
        app.popups.clear();
        app.handle_async(AsyncSvnNotification::FileLogAppend {
            path: "main.rs".into(),
            before_rev: 10,
            result: Ok(vec![log_entry(9, "nine")]),
        });
        assert!(app.popups.is_empty());
        // a real error is reported
        app.push_popup(Popup::file_log(&app.ctx.clone(), "main.rs"));
        app.handle_async(AsyncSvnNotification::FileLog {
            path: "main.rs".into(),
            result: Ok(vec![log_entry(10, "ten")]),
        });
        app.handle_async(AsyncSvnNotification::FileLogAppend {
            path: "main.rs".into(),
            before_rev: 10,
            result: Err("svn: boom".into()),
        });
        assert!(
            app.popups.iter().any(|p| matches!(p, Popup::Msg(_))),
            "a failed older page must be reported"
        );
    }

    #[test]
    fn file_finder_flow() {
        let Some(repo) = TestRepo::new() else { return };
        let (mut app, rx) = app_with(&repo);
        app.queue.push(InternalEvent::OpenFileFinder);
        app.handle_queue_events();
        assert!(matches!(app.popups.last(), Some(Popup::FileFinder(_))));
        assert!(matches!(recv(&rx), AsyncSvnNotification::ListFiles(_)));
        app.handle_async(AsyncSvnNotification::ListFiles(Ok(vec![
            "src/main.rs".into(),
        ])));
        let loaded = app
            .popups
            .iter()
            .any(|p| matches!(p, Popup::FileFinder(ff) if !ff.pending && ff.files.len() == 1));
        assert!(loaded);
        // Enter on the single file: finder closes, file history opens
        app.handle_input(&ts_key(KeyCode::Enter)).unwrap();
        assert!(matches!(app.popups.last(), Some(Popup::FileLog(_))));
        assert!(matches!(recv(&rx), AsyncSvnNotification::FileLog { .. }));
        // error path: finder leaves Loading state
        app.queue.push(InternalEvent::OpenFileFinder);
        app.handle_queue_events();
        let _ = recv(&rx);
        app.handle_async(AsyncSvnNotification::ListFiles(Err("boom".into())));
        let unpend = app
            .popups
            .iter()
            .any(|p| matches!(p, Popup::FileFinder(ff) if !ff.pending));
        assert!(unpend);
    }

    #[test]
    fn ctrl_p_opens_file_finder() {
        let Some(repo) = TestRepo::new() else { return };
        let (mut app, _rx) = app_with(&repo);
        let ctrl_p = crossterm::event::Event::Key(crossterm::event::KeyEvent::new(
            KeyCode::Char('p'),
            crossterm::event::KeyModifiers::CONTROL,
        ));
        app.handle_input(&ctrl_p).unwrap();
        // Ctrl+p pushes OpenFileFinder onto the queue; the main loop drains
        // it right after handle_input
        app.handle_queue_events();
        assert!(matches!(app.popups.last(), Some(Popup::FileFinder(_))));
    }

    #[test]
    fn whole_file_view_opens_reloads_and_reports_errors() {
        let Some(repo) = TestRepo::new() else { return };
        let (mut app, rx) = app_with(&repo);
        test_support::write_file(&repo.wc.join("Cargo.toml"), "version = 9\n");

        let overlay = crate::svn::models::FileOverlay {
            added: std::iter::once(1).collect(),
            removed: std::iter::once((1, vec![(1u64, "version = 1".to_string())])).collect(),
        };
        app.queue.push(InternalEvent::RequestFileContent {
            path: "Cargo.toml".into(),
            revision: None,
            overlay: overlay.clone(),
            anchor: None,
        });
        app.handle_queue_events();
        // the request really ran against svn (working-copy read)
        match recv(&rx) {
            AsyncSvnNotification::FileContent {
                path,
                revision,
                result,
            } => {
                assert_eq!(path, "Cargo.toml");
                assert_eq!(revision, None);
                assert_eq!(result.unwrap().parsed.lines[0].content, "version = 9");
            }
            other => panic!("unexpected: {other:?}"),
        }

        // a second press while one is in flight is dropped
        let pending = app.pending;
        app.queue.push(InternalEvent::RequestFileContent {
            path: "Cargo.toml".into(),
            revision: None,
            overlay: crate::svn::models::FileOverlay::default(),
            anchor: None,
        });
        app.handle_queue_events();
        assert_eq!(app.pending, pending, "duplicate request must be dropped");

        // the delivered file becomes a diff popup titled with its version
        app.handle_async(AsyncSvnNotification::FileContent {
            path: "Cargo.toml".into(),
            revision: None,
            result: Ok(PreparedDiff {
                parsed: crate::svn::parser::parse_file_content("version = 9\n"),
                empty_reason: None,
            }),
        });
        match app.popups.last() {
            Some(Popup::Diff(d)) => {
                assert_eq!(d.view.title, "Cargo.toml (working copy)");
                // full-context diff: the removed line is inserted in red
                // above the added (green) file line
                assert_eq!(d.view.parsed.lines.len(), 2);
                assert_eq!(
                    d.view.parsed.lines[0].kind,
                    crate::svn::models::DiffLineKind::Removed
                );
                assert_eq!(
                    d.view.parsed.lines[1].kind,
                    crate::svn::models::DiffLineKind::Added
                );
                assert_eq!(
                    d.source,
                    Some(DiffSource::Blob {
                        path: "Cargo.toml".into(),
                        revision: None,
                        overlay
                    })
                );
            }
            _ => panic!("expected a diff popup with the file"),
        }

        // F5 on that view re-reads the file instead of stacking a popup
        app.queue.push(InternalEvent::RefreshDiff);
        app.handle_queue_events();
        assert!(matches!(
            recv(&rx),
            AsyncSvnNotification::FileContent { revision: None, .. }
        ));
        app.handle_async(AsyncSvnNotification::FileContent {
            path: "Cargo.toml".into(),
            revision: None,
            result: Ok(PreparedDiff {
                parsed: crate::svn::parser::parse_file_content("version = 9\n"),
                empty_reason: None,
            }),
        });
        assert_eq!(app.popups.len(), 1, "reload replaces, never stacks");

        // failures surface as an error popup
        app.popups.clear();
        app.handle_async(AsyncSvnNotification::FileContent {
            path: "x".into(),
            revision: Some(3),
            result: Err("x: binary file — not displayed".into()),
        });
        assert!(matches!(app.popups.last(), Some(Popup::Msg(m)) if m.is_error));
    }

    #[test]
    fn whole_file_view_opens_where_the_diff_was_read() {
        let Some(repo) = TestRepo::new() else { return };
        let (mut app, _rx) = app_with(&repo);
        // `f` on a diff scrolled to its line for file line 3: the view
        // must open there, not jump to the top
        app.queue.push(InternalEvent::RequestFileContent {
            path: "Cargo.toml".into(),
            revision: None,
            overlay: crate::svn::models::FileOverlay::default(),
            anchor: Some(3),
        });
        app.handle_queue_events();
        app.handle_async(AsyncSvnNotification::FileContent {
            path: "Cargo.toml".into(),
            revision: None,
            result: Ok(PreparedDiff {
                parsed: crate::svn::parser::parse_file_content("a\nb\nc\nd\n"),
                empty_reason: None,
            }),
        });
        match app.popups.last() {
            Some(Popup::Diff(d)) => {
                assert_eq!(d.view.tv.scroll.get(), 2, "file line 3 is row 2");
            }
            _ => panic!("expected a diff popup with the file"),
        }

        // an anchor without a matching line falls back to the top
        app.queue.push(InternalEvent::RequestFileContent {
            path: "Cargo.toml".into(),
            revision: None,
            overlay: crate::svn::models::FileOverlay::default(),
            anchor: Some(99),
        });
        app.handle_queue_events();
        app.popups.clear();
        app.handle_async(AsyncSvnNotification::FileContent {
            path: "Cargo.toml".into(),
            revision: None,
            result: Ok(PreparedDiff {
                parsed: crate::svn::parser::parse_file_content("a\nb\nc\nd\n"),
                empty_reason: None,
            }),
        });
        match app.popups.last() {
            Some(Popup::Diff(d)) => {
                assert_eq!(d.view.tv.scroll.get(), 0, "no match: stay at the top");
            }
            _ => panic!("expected a diff popup with the file"),
        }
    }

    #[test]
    fn cleanup_key_is_global() {
        let Some(repo) = TestRepo::new() else { return };
        let (mut app, _rx) = app_with(&repo);
        // available from every tab, not just the status view: a lock left
        // by an interrupted operation surfaces wherever the failing
        // command was issued
        for tab in [Tab::Status, Tab::Log, Tab::Patches] {
            app.active_tab = tab;
            app.popups.clear();
            app.handle_input(&ts_key(KeyCode::Char('C'))).unwrap();
            app.handle_queue_events();
            assert!(
                matches!(app.popups.last(), Some(Popup::Confirm(_))),
                "cleanup confirmation on {tab:?}"
            );
        }
        // ...but the ignore editor is a text input: 'C' types there
        app.active_tab = Tab::Ignore;
        app.popups.clear();
        app.handle_input(&ts_key(KeyCode::Char('C'))).unwrap();
        app.handle_queue_events();
        assert!(app.popups.is_empty());
    }

    #[test]
    fn log_load_stocks_commit_history_picker() {
        let Some(repo) = TestRepo::new() else { return };
        let (mut app, _rx) = app_with(&repo);
        app.handle_async(AsyncSvnNotification::Log(
            0,
            Ok(vec![log_entry(3, "third"), log_entry(2, "second")]),
        ));
        // focus the commit input and press Tab → the picker opens
        app.queue.push(InternalEvent::OpenCommit);
        app.handle_queue_events();
        app.handle_input(&ts_key(KeyCode::Tab)).unwrap();
        let backend = TestBackend::new(120, 40);
        let mut terminal = ratatui::Terminal::new(backend).unwrap();
        terminal.draw(|f| app.draw(f).unwrap()).unwrap();
        let s = terminal
            .backend()
            .buffer()
            .content()
            .iter()
            .map(|c| c.symbol())
            .collect::<String>();
        assert!(s.contains("Recent commit messages"), "{s}");
        assert!(s.contains("third"), "{s}");
        assert!(s.contains("second"), "{s}");
    }

    fn patch_test_dir(tag: &str) -> PathBuf {
        let dir =
            std::env::temp_dir().join(format!("svnui-app-patches-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        dir
    }

    #[test]
    fn patch_save_apply_delete_flow() {
        let Some(repo) = TestRepo::new() else { return };
        let (mut app, rx) = app_with(&repo);
        let dir = patch_test_dir("flow");
        app.patches.set_dir(dir.clone());

        // modify a file and press P (app-level key, status tab active)
        test_support::write_file(&repo.wc.join("Cargo.toml"), "version = 42\n");
        app.handle_input(&ts_key(KeyCode::Char('P'))).unwrap();
        let diff = match recv(&rx) {
            AsyncSvnNotification::CreatePatch(Ok(d)) => d,
            other => panic!("unexpected: {other:?}"),
        };
        assert!(String::from_utf8_lossy(&diff).contains("Index: Cargo.toml"));
        app.handle_async(AsyncSvnNotification::CreatePatch(Ok(diff)));

        // one timestamped patch file with the diff; the info popup names it
        let files: Vec<_> = std::fs::read_dir(&dir).unwrap().flatten().collect();
        assert_eq!(files.len(), 1);
        let name = files[0].file_name().to_string_lossy().into_owned();
        assert!(name.starts_with("patch-"), "{name}");
        assert!(name.ends_with(".patch"), "{name}");
        let saved = std::fs::read_to_string(files[0].path()).unwrap();
        assert!(saved.contains("+version = 42"), "{saved}");
        let Some(Popup::Msg(m)) = app.popups.last() else {
            panic!("expected info popup");
        };
        assert!(m.message.contains(&name), "{}", m.message);
        assert!(!m.is_error);
        app.popups.clear();

        // saving is a snapshot: the working copy is NOT reverted
        assert_eq!(
            std::fs::read_to_string(repo.wc.join("Cargo.toml")).unwrap(),
            "version = 42\n"
        );

        // revert the change, then apply the patch through the confirm flow
        repo.svn(&["revert", "-R", "Cargo.toml"]);
        assert_eq!(
            std::fs::read_to_string(repo.wc.join("Cargo.toml")).unwrap(),
            "version = 1\n"
        );
        app.handle_input(&ts_key(KeyCode::Char('3'))).unwrap();
        assert_eq!(app.active_tab, Tab::Patches);
        assert_eq!(app.patches.entries.len(), 1);
        app.handle_input(&ts_key(KeyCode::Char('a'))).unwrap();
        app.handle_queue_events();
        let Some(Popup::Confirm(p)) = app.popups.last() else {
            panic!("expected confirm popup");
        };
        assert!(p.message.contains(&name), "{}", p.message);
        app.handle_input(&ts_key(KeyCode::Char('y'))).unwrap();
        match recv(&rx) {
            AsyncSvnNotification::ApplyPatch(Ok(out)) => {
                assert!(out.contains("Cargo.toml"), "{out}");
                app.handle_async(AsyncSvnNotification::ApplyPatch(Ok(out)));
            }
            other => panic!("unexpected: {other:?}"),
        }
        assert_eq!(
            std::fs::read_to_string(repo.wc.join("Cargo.toml")).unwrap(),
            "version = 42\n"
        );
        // success shows the svn output and refreshes the status
        assert!(matches!(app.popups.last(), Some(Popup::Output(_))));
        assert!(matches!(recv(&rx), AsyncSvnNotification::Status(..)));
        app.popups.clear();

        // delete the patch, again behind confirmation
        app.handle_input(&ts_key(KeyCode::Char('d'))).unwrap();
        app.handle_queue_events();
        assert!(matches!(app.popups.last(), Some(Popup::Confirm(_))));
        app.handle_input(&ts_key(KeyCode::Char('y'))).unwrap();
        assert!(!files[0].path().exists());
        assert!(app.patches.entries.is_empty());
        let Some(Popup::Msg(m)) = app.popups.last() else {
            panic!("expected info popup");
        };
        assert!(m.message.contains(&name), "{}", m.message);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn save_patch_with_clean_wc_writes_nothing() {
        let Some(repo) = TestRepo::new() else { return };
        let (mut app, rx) = app_with(&repo);
        let dir = patch_test_dir("clean");
        app.patches.set_dir(dir.clone());

        app.handle_input(&ts_key(KeyCode::Char('P'))).unwrap();
        let diff = match recv(&rx) {
            AsyncSvnNotification::CreatePatch(Ok(d)) => d,
            other => panic!("unexpected: {other:?}"),
        };
        assert!(diff.iter().all(u8::is_ascii_whitespace), "{diff:?}");
        app.handle_async(AsyncSvnNotification::CreatePatch(Ok(diff)));
        // info popup, and no patch file (the dir is not even created)
        let Some(Popup::Msg(m)) = app.popups.last() else {
            panic!("expected info popup");
        };
        assert!(m.message.contains("nothing to save"), "{}", m.message);
        assert!(!m.is_error);
        assert!(!dir.exists());

        // error path: a failed `svn diff` shows an error popup
        app.handle_async(AsyncSvnNotification::CreatePatch(Err("boom".into())));
        let Some(Popup::Msg(m)) = app.popups.last() else {
            panic!("expected error popup");
        };
        assert!(m.is_error);

        // a failed `svn patch` shows an error and still refreshes status
        app.handle_async(AsyncSvnNotification::ApplyPatch(Err("boom".into())));
        let Some(Popup::Msg(m)) = app.popups.last() else {
            panic!("expected error popup");
        };
        assert!(m.is_error);
        assert!(matches!(recv(&rx), AsyncSvnNotification::Status(..)));
    }

    #[test]
    fn preview_patch_opens_diff_popup() {
        let Some(repo) = TestRepo::new() else { return };
        let (mut app, _rx) = app_with(&repo);
        let dir = patch_test_dir("preview");
        std::fs::create_dir_all(&dir).unwrap();
        let patch_path = dir.join("a.patch");
        std::fs::write(
            &patch_path,
            "Index: Cargo.toml\n===\n@@ -1 +1 @@\n-version = 1\n+version = 2\n",
        )
        .unwrap();
        app.patches.set_dir(dir.clone());

        app.handle_input(&ts_key(KeyCode::Char('3'))).unwrap();
        // Enter previews; the file name is the fixed header
        app.handle_input(&ts_key(KeyCode::Enter)).unwrap();
        app.handle_queue_events();
        let Some(Popup::Diff(d)) = app.popups.last() else {
            panic!("expected diff popup");
        };
        assert!(d.view.header()[0].contains("a.patch"));

        let backend = TestBackend::new(120, 40);
        let mut terminal = ratatui::Terminal::new(backend).unwrap();
        terminal.draw(|f| app.draw(f).unwrap()).unwrap();
        let s: String = terminal
            .backend()
            .buffer()
            .content()
            .iter()
            .map(|c| c.symbol())
            .collect();
        assert!(s.contains("Patch: a.patch"), "{s}");
        assert!(s.contains("version = 2"), "{s}");

        // 'p' previews too
        app.popups.clear();
        app.handle_input(&ts_key(KeyCode::Char('p'))).unwrap();
        app.handle_queue_events();
        assert!(matches!(app.popups.last(), Some(Popup::Diff(_))));

        // error path: the file vanished between listing and preview
        app.popups.clear();
        std::fs::remove_file(&patch_path).unwrap();
        app.queue.push(InternalEvent::PreviewPatch(patch_path));
        app.handle_queue_events();
        let Some(Popup::Msg(m)) = app.popups.last() else {
            panic!("expected error popup");
        };
        assert!(m.is_error);
        // the stale entry is dropped from the list
        assert!(app.patches.entries.is_empty());

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn preview_patch_rejects_huge_files() {
        let Some(repo) = TestRepo::new() else { return };
        let (mut app, _rx) = app_with(&repo);
        let dir = patch_test_dir("huge");
        std::fs::create_dir_all(&dir).unwrap();
        let patch_path = dir.join("big.patch");
        std::fs::write(
            &patch_path,
            vec![b'x'; MAX_PATCH_PREVIEW_BYTES as usize + 1],
        )
        .unwrap();

        app.queue.push(InternalEvent::PreviewPatch(patch_path));
        app.handle_queue_events();
        let Some(Popup::Msg(m)) = app.popups.last() else {
            panic!("expected error popup");
        };
        assert!(m.is_error);
        assert!(m.message.contains("too large to preview"), "{}", m.message);
        assert!(m.message.contains("big.patch"), "{}", m.message);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn patches_tab_switching_and_status_bar() {
        let Some(repo) = TestRepo::new() else { return };
        let (mut app, _rx) = app_with(&repo);
        // never touch the real per-user patch dir in tests
        let dir = patch_test_dir("tabs");
        std::fs::create_dir_all(&dir).unwrap();
        app.patches.set_dir(dir.clone());

        // '2' is queued by the tree; Tab toggles the log pane focus
        // (list ↔ details), it never switches tabs (that's 1/2/3)
        app.handle_input(&ts_key(KeyCode::Char('2'))).unwrap();
        app.handle_queue_events();
        assert_eq!(app.active_tab, Tab::Log);
        app.handle_input(&ts_key(KeyCode::Tab)).unwrap();
        assert_eq!(app.active_tab, Tab::Log);
        assert_eq!(app.log.focus, crate::components::log::LogPane::Detail);
        app.handle_input(&ts_key(KeyCode::Tab)).unwrap();
        assert_eq!(app.log.focus, crate::components::log::LogPane::List);
        // Shift+Tab toggles back too; in the patches tab Tab is a no-op
        let backtab = crossterm::event::Event::Key(crossterm::event::KeyEvent::new(
            KeyCode::BackTab,
            crossterm::event::KeyModifiers::SHIFT,
        ));
        app.handle_input(&backtab).unwrap();
        assert_eq!(app.log.focus, crate::components::log::LogPane::Detail);
        app.handle_input(&ts_key(KeyCode::Char('3'))).unwrap();
        assert_eq!(app.active_tab, Tab::Patches);
        app.handle_input(&ts_key(KeyCode::Tab)).unwrap();
        assert_eq!(app.active_tab, Tab::Patches);

        // the patches tab draws (empty state) and the status bar lists it
        app.handle_input(&ts_key(KeyCode::Char('3'))).unwrap();
        let render = |app: &mut App| {
            let backend = TestBackend::new(160, 40);
            let mut terminal = ratatui::Terminal::new(backend).unwrap();
            terminal.draw(|f| app.draw(f).unwrap()).unwrap();
            terminal
                .backend()
                .buffer()
                .content()
                .iter()
                .map(|c| c.symbol())
                .collect::<String>()
        };
        let s = render(&mut app);
        assert!(s.contains("No patches yet"), "{s}");
        assert!(s.contains("[1]status [2]log [3]patches"), "{s}");

        // the status bar advertises per-tab keys: patch actions only on the
        // patches tab, status-tab actions (commit/update) stay off it
        assert!(s.contains("a apply"), "{s}");
        assert!(s.contains("d delete"), "{s}");
        assert!(!s.contains("c commit"), "{s}");
        assert!(!s.contains("u update"), "{s}");

        app.handle_input(&ts_key(KeyCode::Char('2'))).unwrap();
        app.handle_queue_events();
        let s = render(&mut app);
        assert!(s.contains("v info"), "{s}");
        assert!(s.contains("o update-to"), "{s}");
        assert!(!s.contains("c commit"), "{s}");
        assert!(!s.contains("a apply"), "{s}");

        app.handle_input(&ts_key(KeyCode::Char('1'))).unwrap();
        app.handle_queue_events();
        let s = render(&mut app);
        assert!(s.contains("c commit"), "{s}");
        assert!(s.contains("u update"), "{s}");
        assert!(s.contains("P patch"), "{s}");
        assert!(!s.contains("v info"), "{s}");
        assert!(!s.contains("a apply"), "{s}");

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn commit_with_staged_added_directory_commits_its_children() {
        let Some(repo) = TestRepo::new() else { return };
        let (mut app, rx) = app_with(&repo);
        // schedule a new directory with a file inside
        test_support::write_file(&repo.wc.join("newdir/file.txt"), "hi\n");
        repo.svn(&["add", "newdir"]);
        let dir_entry = StatusEntry {
            status: 'A',
            props_status: ' ',
            tree_conflict: ' ',
            path: "newdir".into(),
            is_dir: true,
            ..Default::default()
        };
        let file_entry = StatusEntry {
            status: 'A',
            props_status: ' ',
            tree_conflict: ' ',
            path: "newdir/file.txt".into(),
            is_dir: false,
            ..Default::default()
        };
        app.handle_async(AsyncSvnNotification::Status(
            0,
            Ok(vec![dir_entry, file_entry]),
        ));
        app.status.set_staged(&["newdir".into()]);
        app.perform_confirmed(ConfirmAction::Commit {
            message: "add dir".into(),
            paths: vec![],
        });
        match recv(&rx) {
            AsyncSvnNotification::Commit(Ok(_)) => {}
            other => panic!("unexpected: {other:?}"),
        }
        // a staged *added* directory commits its added descendants too:
        // with --depth empty alone the directory would be committed empty
        // and the child stranded in the working copy
        let out = repo.svn(&["status"]);
        assert!(out.trim().is_empty(), "{out}");
    }

    /// Regression test for svn E200009: a staged file inside a newly added
    /// directory failed to commit because the directory itself was not a
    /// commit target ("not part of the commit, yet its child ... is").
    #[test]
    fn commit_file_inside_added_directory_includes_the_directory() {
        let Some(repo) = TestRepo::new() else { return };
        let (mut app, rx) = app_with(&repo);
        test_support::write_file(&repo.wc.join("newdir/sub/file.txt"), "hi\n");
        repo.svn(&["add", "newdir"]);
        // staging happens file-by-file (e.g. "stage all" skips dirs), so
        // the commit set holds the file only
        let entries = vec![
            StatusEntry {
                status: 'A',
                props_status: ' ',
                tree_conflict: ' ',
                path: "newdir".into(),
                is_dir: true,
                ..Default::default()
            },
            StatusEntry {
                status: 'A',
                props_status: ' ',
                tree_conflict: ' ',
                path: "newdir/sub".into(),
                is_dir: true,
                ..Default::default()
            },
            StatusEntry {
                status: 'A',
                props_status: ' ',
                tree_conflict: ' ',
                path: "newdir/sub/file.txt".into(),
                is_dir: false,
                ..Default::default()
            },
        ];
        app.handle_async(AsyncSvnNotification::Status(0, Ok(entries)));
        app.status.set_staged(&["newdir/sub/file.txt".into()]);
        app.perform_confirmed(ConfirmAction::Commit {
            message: "add nested file".into(),
            paths: vec![],
        });
        match recv(&rx) {
            AsyncSvnNotification::Commit(Ok(_)) => {}
            other => panic!("unexpected: {other:?}"),
        }
        // the added ancestors were committed along, nothing is left behind
        let out = repo.svn(&["status"]);
        assert!(out.trim().is_empty(), "{out}");
    }

    /// A `.svnignore` at the working-copy root filters status entries out
    /// of the tree, and the tree title advertises the filter so users do
    /// not mistake the hidden entries for a bug.
    #[test]
    fn svnignore_filters_status_and_shows_hint() {
        let Some(repo) = TestRepo::new() else { return };
        let (mut app, _rx) = app_with(&repo);
        test_support::write_file(&repo.wc.join(".svnignore"), "*.log\nbuild/\n");
        app.handle_async(AsyncSvnNotification::Status(
            0,
            Ok(vec![
                entry('M', "Cargo.toml"),
                entry('?', "error.log"),
                entry('?', "build/output.bin"),
            ]),
        ));
        assert_eq!(app.status.tree.visible_len(), 1);
        assert_eq!(
            app.status.tree.selection_path().as_deref(),
            Some("Cargo.toml")
        );
        let t = test_support::render(80, 10, |f| {
            app.status.tree.draw(f, Rect::new(0, 0, 80, 10)).unwrap();
        });
        let s = test_support::dump(&t);
        assert!(s.contains("2 hidden by .svnignore"), "{s}");
        // deleting the file disables the filter on the next refresh
        std::fs::remove_file(repo.wc.join(".svnignore")).unwrap();
        app.handle_async(AsyncSvnNotification::Status(
            1,
            Ok(vec![entry('?', "error.log")]),
        ));
        assert_eq!(app.status.tree.visible_len(), 1);
        let t = test_support::render(80, 10, |f| {
            app.status.tree.draw(f, Rect::new(0, 0, 80, 10)).unwrap();
        });
        assert!(!test_support::dump(&t).contains(".svnignore"));
    }

    #[test]
    fn out_of_order_status_results_are_dropped() {
        let Some(repo) = TestRepo::new() else { return };
        let (mut app, rx) = app_with(&repo);
        // the newer snapshot arrives first; a path is staged from it
        app.handle_async(AsyncSvnNotification::Status(
            5,
            Ok(vec![entry('M', "a.txt")]),
        ));
        let _ = recv(&rx); // preview diff request for a.txt
        app.status.set_staged(&["a.txt".into()]);
        // an older snapshot completes late: fully dropped — the tree is
        // not overwritten and the staged path is not pruned
        app.handle_async(AsyncSvnNotification::Status(4, Ok(vec![])));
        assert_eq!(app.status.tree.staged_count(), 1);
        assert_eq!(app.status.tree.selection_path().as_deref(), Some("a.txt"));
        // an older error is dropped silently too (no error popup)
        app.handle_async(AsyncSvnNotification::Status(4, Err("boom".into())));
        assert!(app.popups.is_empty());
        // an even newer snapshot still applies
        app.handle_async(AsyncSvnNotification::Status(
            6,
            Ok(vec![entry('M', "b.txt")]),
        ));
        assert_eq!(app.status.tree.selection_path().as_deref(), Some("b.txt"));
        let _ = recv(&rx);
    }

    #[test]
    fn out_of_order_log_results_do_not_clobber_search() {
        let Some(repo) = TestRepo::new() else { return };
        let (mut app, rx) = app_with(&repo);
        app.handle_async(AsyncSvnNotification::Log(
            5,
            Ok(vec![log_entry(3, "third"), log_entry(2, "second")]),
        ));
        // a full-history search is showing its results
        app.queue.push(InternalEvent::SearchLog("fix".into()));
        app.handle_queue_events();
        let _ = recv(&rx);
        app.handle_async(AsyncSvnNotification::LogSearch {
            pattern: "fix".into(),
            result: Ok(vec![log_entry(9, "fix something")]),
        });
        assert_eq!(app.log.entries.len(), 1);
        // an older plain-log result completes late: dropped, the search
        // results and the search mode survive
        app.handle_async(AsyncSvnNotification::Log(
            4,
            Ok(vec![log_entry(3, "third"), log_entry(2, "second")]),
        ));
        assert_eq!(app.log.entries.len(), 1);
        assert_eq!(app.log.search_pattern(), Some("fix"));
        // a newer plain log still applies (and clears the search)
        app.handle_async(AsyncSvnNotification::Log(
            6,
            Ok(vec![log_entry(7, "seven")]),
        ));
        assert_eq!(app.log.entries[0].revision, 7);
        assert!(app.log.search_pattern().is_none());
    }

    #[test]
    fn plain_log_issued_before_search_does_not_clear_it() {
        let Some(repo) = TestRepo::new() else { return };
        let (mut app, rx) = app_with(&repo);
        // Consume id 0 with a read request, so the full-history search gets
        // id 1. A plain log result carrying id 0 was issued *before* the
        // search and must not clear its state when it finishes late.
        app.svn.status();
        app.queue.push(InternalEvent::SearchLog("fix".into()));
        app.handle_queue_events();
        assert_eq!(app.log.search_pattern(), Some("fix"));
        app.handle_async(AsyncSvnNotification::Log(
            0,
            Ok(vec![log_entry(3, "third")]),
        ));
        assert_eq!(
            app.log.search_pattern(),
            Some("fix"),
            "a pre-search plain log must not clear the active search"
        );
        app.handle_async(AsyncSvnNotification::LogSearch {
            pattern: "fix".into(),
            result: Ok(vec![log_entry(9, "fix something")]),
        });
        assert_eq!(app.log.entries.len(), 1);
        assert_eq!(app.log.entries[0].revision, 9);
        // Drain the two real worker notifications (status + search) so the
        // temporary repo is not dropped while they are still running.
        let _ = rx.recv_timeout(Duration::from_secs(15));
        let _ = rx.recv_timeout(Duration::from_secs(15));
    }

    #[test]
    fn failed_diff_preview_unsticks_panel_but_does_not_auto_retry() {
        let Some(repo) = TestRepo::new() else { return };
        let (mut app, rx) = app_with(&repo);
        app.handle_async(AsyncSvnNotification::Status(
            0,
            Ok(vec![entry('M', "a.txt"), entry('M', "b.txt")]),
        ));
        // selecting the first file issued a preview diff; the panel is Loading
        assert!(matches!(recv(&rx), AsyncSvnNotification::Diff { .. }));
        assert!(app.status.diff.pending);
        assert_eq!(app.status.last_diff_requested.as_deref(), Some("a.txt"));
        // the preview fails: the panel leaves Loading and the error is
        // shown, but the dedup key stays armed — otherwise the event loop
        // would re-issue the same failing request on the very next event
        // (endless svn spawns + one error popup per round-trip)
        app.handle_async(AsyncSvnNotification::Diff {
            path: "a.txt".into(),
            req: None,
            result: Err("boom".into()),
        });
        assert!(!app.status.diff.pending);
        assert!(app.status.diff.empty_reason.is_some());
        assert_eq!(app.status.last_diff_requested.as_deref(), Some("a.txt"));
        assert!(matches!(app.popups.last(), Some(Popup::Msg(_))));
        // identical repeated failures do not stack another popup
        app.handle_async(AsyncSvnNotification::Diff {
            path: "a.txt".into(),
            req: None,
            result: Err("boom".into()),
        });
        assert_eq!(app.popups.len(), 1);
        // no auto-retry while the selection is unchanged
        assert!(app.status.maybe_request_diff().is_none());
        app.popups.clear();
        // selection-driven retry stays bounded: moving to another file
        // issues a fresh request, and revisiting the failed file re-
        // requests it (the dedup key compares against the previous one)
        app.status.tree.event(&ts_key(KeyCode::Char('j'))).unwrap();
        assert_eq!(app.status.maybe_request_diff().as_deref(), Some("b.txt"));
        // b's result completes the single in-flight slot before moving back
        app.handle_async(AsyncSvnNotification::Diff {
            path: "b.txt".into(),
            req: None,
            result: diff_ok("Index: b.txt\n@@ -1 +1 @@\n-a\n+b\n"),
        });
        app.status.tree.event(&ts_key(KeyCode::Char('k'))).unwrap();
        assert_eq!(app.status.maybe_request_diff().as_deref(), Some("a.txt"));
    }

    #[test]
    fn draw_with_degenerate_terminal_size_does_not_panic() {
        // repo-less: this must run even where svn is unavailable
        let (tx, _rx) = unbounded();
        let queue = Queue::new();
        let ctx = Context {
            queue: queue.clone(),
            theme: Theme::default(),
        };
        let cwd = std::env::temp_dir();
        let svn = crate::svn::Svn::new(cwd.clone(), tx);
        let mut app = App::new(cwd, svn, ctx);
        // collapsed panes / resize races can hand the app a 0-row or
        // 0-col terminal; the 0-row case must not index the empty ratatui
        // buffer (Buffer::index_of panics unconditionally)
        test_support::render(0, 30, |f| app.draw(f).unwrap());
        test_support::render(80, 0, |f| app.draw(f).unwrap());
    }

    #[test]
    fn failed_status_unsticks_the_tree() {
        let Some(repo) = TestRepo::new() else { return };
        let (mut app, _rx) = app_with(&repo);
        assert!(app.status.tree.pending);
        app.handle_async(AsyncSvnNotification::Status(0, Err("boom".into())));
        assert!(!app.status.tree.pending);
        assert!(matches!(app.popups.last(), Some(Popup::Msg(_))));
    }

    #[test]
    fn failed_log_unsticks_the_log_tab() {
        let Some(repo) = TestRepo::new() else { return };
        let (mut app, _rx) = app_with(&repo);
        assert!(app.log.pending);
        app.handle_async(AsyncSvnNotification::Log(0, Err("boom".into())));
        // without fail_load the log tab would render "Loading…" forever
        assert!(!app.log.pending);
        assert!(matches!(app.popups.last(), Some(Popup::Msg(_))));
    }

    #[test]
    fn stale_log_append_still_releases_pagination() {
        let Some(repo) = TestRepo::new() else { return };
        let (mut app, rx) = app_with(&repo);
        app.handle_async(AsyncSvnNotification::Log(
            0,
            Ok(vec![log_entry(3, "third"), log_entry(2, "second")]),
        ));
        // scrolling to the bottom starts a load-more request
        app.log.event(&ts_key(KeyCode::End)).unwrap();
        app.handle_queue_events();
        assert!(matches!(recv(&rx), AsyncSvnNotification::LogAppend { .. }));
        // a search starts before the page arrives; the stale page is
        // dropped but must still release the pagination guard
        app.log.set_search_active("fix".into());
        app.handle_async(AsyncSvnNotification::LogAppend {
            before_rev: 2,
            result: Ok(vec![log_entry(1, "first")]),
        });
        assert_eq!(app.log.entries.len(), 2, "stale append dropped");
        // after the search is cleared, pagination works again
        app.log.clear_search();
        app.log.event(&ts_key(KeyCode::End)).unwrap();
        app.handle_queue_events();
        assert!(
            matches!(recv(&rx), AsyncSvnNotification::LogAppend { .. }),
            "pagination must not stay wedged"
        );
    }

    #[test]
    fn e195012_marks_history_exhausted_without_error_popup() {
        let Some(repo) = TestRepo::new() else { return };
        let (mut app, rx) = app_with(&repo);
        app.handle_async(AsyncSvnNotification::Log(
            0,
            Ok(vec![log_entry(3, "third"), log_entry(2, "second")]),
        ));
        app.log.event(&ts_key(KeyCode::End)).unwrap();
        app.handle_queue_events();
        assert!(matches!(recv(&rx), AsyncSvnNotification::LogAppend { .. }));
        // the path's history starts at r2: the normal end of pagination,
        // not an error to show
        app.handle_async(AsyncSvnNotification::LogAppend {
            before_rev: 2,
            result: Err(
                "svn: E195012: Unable to find repository location for '2' in revision 0".into(),
            ),
        });
        assert!(app.popups.is_empty(), "E195012 must not pop an error");
        // scrolling to the bottom issues no further requests
        app.log.event(&ts_key(KeyCode::End)).unwrap();
        app.handle_queue_events();
        assert!(rx.recv_timeout(Duration::from_millis(200)).is_err());
        // a full reload re-arms pagination
        app.handle_async(AsyncSvnNotification::Log(
            1,
            Ok(vec![log_entry(3, "third"), log_entry(2, "second")]),
        ));
        app.log.event(&ts_key(KeyCode::End)).unwrap();
        app.handle_queue_events();
        assert!(matches!(recv(&rx), AsyncSvnNotification::LogAppend { .. }));
    }

    #[test]
    fn failed_remove_unstages_the_failed_paths() {
        let Some(repo) = TestRepo::new() else { return };
        let (mut app, rx) = app_with(&repo);
        app.status.set_staged(&["ghost.txt".into()]);
        app.queue
            .push(InternalEvent::RemoveFiles(vec!["ghost.txt".into()]));
        app.handle_queue_events();
        // the real svn rm fails (the path is not under version control)
        assert!(matches!(recv(&rx), AsyncSvnNotification::Remove(Err(_))));
        app.handle_async(AsyncSvnNotification::Remove(Err("svn: E200005".into())));
        // the failed paths are rolled out of the commit set
        assert_eq!(app.status.tree.staged_count(), 0);
        assert!(matches!(app.popups.last(), Some(Popup::Msg(_))));
    }

    /// A versioned file deleted from disk (status `!`) can be staged:
    /// staging schedules the deletion via `svn rm`, so the commit records
    /// it instead of silently skipping the missing path.
    #[test]
    fn commit_with_staged_missing_file_deletes_it() {
        let Some(repo) = TestRepo::new() else { return };
        let (mut app, rx) = app_with(&repo);
        std::fs::remove_file(repo.wc.join("Cargo.toml")).unwrap();
        let missing = StatusEntry {
            status: '!',
            props_status: ' ',
            tree_conflict: ' ',
            path: "Cargo.toml".into(),
            is_dir: false,
            ..Default::default()
        };
        app.handle_async(AsyncSvnNotification::Status(0, Ok(vec![missing])));
        app.status.set_staged(&["Cargo.toml".into()]);
        app.queue
            .push(InternalEvent::RemoveFiles(vec!["Cargo.toml".into()]));
        app.handle_queue_events();
        // the status update also triggered a diff preview for the selected
        // file (read-only worker): skip notifications until the remove
        loop {
            match recv(&rx) {
                AsyncSvnNotification::Remove(Ok(_)) => break,
                AsyncSvnNotification::Diff { .. } => continue,
                other => panic!("unexpected: {other:?}"),
            }
        }
        app.perform_confirmed(ConfirmAction::Commit {
            message: "delete Cargo.toml".into(),
            paths: vec![],
        });
        loop {
            match recv(&rx) {
                AsyncSvnNotification::Commit(Ok(_)) => break,
                AsyncSvnNotification::Diff { .. } => continue,
                other => panic!("unexpected: {other:?}"),
            }
        }
        let out = repo.svn(&["status"]);
        assert!(out.trim().is_empty(), "{out}");
        // the deletion reached the repository
        let ls = repo.svn(&["list", "-R", ".@HEAD"]);
        assert!(!ls.contains("Cargo.toml"), "{ls}");
    }

    /// A missing directory tree commits its deletion when the directory
    /// itself is a commit target (`--depth empty` still carries the
    /// scheduled child deletions along with the directory's own).
    #[test]
    fn commit_with_staged_missing_dir_deletes_the_tree() {
        let Some(repo) = TestRepo::new() else { return };
        let (mut app, rx) = app_with(&repo);
        std::fs::remove_dir_all(repo.wc.join("docs")).unwrap();
        app.handle_async(AsyncSvnNotification::Status(
            0,
            Ok(vec![
                StatusEntry {
                    status: '!',
                    props_status: ' ',
                    tree_conflict: ' ',
                    path: "docs".into(),
                    is_dir: true,
                    ..Default::default()
                },
                StatusEntry {
                    status: '!',
                    props_status: ' ',
                    tree_conflict: ' ',
                    path: "docs/readme.md".into(),
                    is_dir: false,
                    ..Default::default()
                },
            ]),
        ));
        app.status
            .set_staged(&["docs".into(), "docs/readme.md".into()]);
        app.queue.push(InternalEvent::RemoveFiles(vec![
            "docs".into(),
            "docs/readme.md".into(),
        ]));
        app.handle_queue_events();
        assert!(matches!(recv(&rx), AsyncSvnNotification::Remove(Ok(_))));
        app.perform_confirmed(ConfirmAction::Commit {
            message: "delete docs".into(),
            paths: vec![],
        });
        match recv(&rx) {
            AsyncSvnNotification::Commit(Ok(_)) => {}
            other => panic!("unexpected: {other:?}"),
        }
        let out = repo.svn(&["status"]);
        assert!(out.trim().is_empty(), "{out}");
        let ls = repo.svn(&["list", "-R", ".@HEAD"]);
        assert!(!ls.contains("docs"), "{ls}");
    }

    #[test]
    fn failed_add_unstages_the_failed_paths() {
        let Some(repo) = TestRepo::new() else { return };
        let (mut app, rx) = app_with(&repo);
        app.status.set_staged(&["x.txt".into(), "y.txt".into()]);
        app.queue.push(InternalEvent::AddFiles(vec![
            "x.txt".into(),
            "y.txt".into(),
        ]));
        app.handle_queue_events();
        // the real svn add fails (the files do not exist)
        assert!(matches!(recv(&rx), AsyncSvnNotification::Add(Err(_))));
        app.handle_async(AsyncSvnNotification::Add(Err("svn: E155010".into())));
        // the failed paths are rolled out of the commit set
        assert_eq!(app.status.tree.staged_count(), 0);
        assert!(matches!(app.popups.last(), Some(Popup::Msg(_))));
    }

    /// The commit set can hold a new dir and its expanded children; svn
    /// rejects that as one add batch, so the app sends only the dir (the
    /// full list stays in `pending_adds` for the failure rollback).
    #[test]
    fn add_files_sends_collapsed_targets_to_svn() {
        let Some(repo) = TestRepo::new() else { return };
        let (mut app, rx) = app_with(&repo);
        test_support::write_file(&repo.wc.join("newdir/a.txt"), "a\n");
        app.handle_async(AsyncSvnNotification::Status(
            0,
            Ok(vec![StatusEntry {
                status: '?',
                props_status: ' ',
                tree_conflict: ' ',
                path: "newdir".into(),
                is_dir: true,
                ..Default::default()
            }]),
        ));
        app.status
            .set_staged(&["newdir".into(), "newdir/a.txt".into()]);
        app.queue.push(InternalEvent::AddFiles(vec![
            "newdir".into(),
            "newdir/a.txt".into(),
        ]));
        app.handle_queue_events();
        match recv(&rx) {
            AsyncSvnNotification::Add(Ok(paths)) => assert_eq!(paths, vec!["newdir"]),
            other => panic!("unexpected: {other:?}"),
        }
        let status = repo.svn(&["status"]);
        assert!(
            status
                .lines()
                .any(|l| l.starts_with('A') && l.trim_end().ends_with("newdir")),
            "{status}"
        );
        assert!(
            status
                .lines()
                .any(|l| l.starts_with('A') && l.trim_end().ends_with("newdir/a.txt")),
            "{status}"
        );
    }

    /// Reverting a scheduled add is an un-add, not a discard: the
    /// confirmation must say so instead of warning that modifications are
    /// lost (which hides the only way to undo a mistaken `svn add`).
    #[test]
    fn revert_confirm_undo_add_wording() {
        let Some(repo) = TestRepo::new() else { return };
        let (mut app, _rx) = app_with(&repo);
        app.handle_async(AsyncSvnNotification::Status(
            0,
            Ok(vec![entry('A', "new.txt"), entry('M', "m.txt")]),
        ));
        app.queue
            .push(InternalEvent::Confirm(ConfirmAction::Revert(vec![
                "new.txt".into(),
            ])));
        app.handle_queue_events();
        let Some(Popup::Confirm(p)) = app.popups.last() else {
            panic!("expected confirm popup");
        };
        assert!(p.message.contains("Undo add?"), "{}", p.message);
        assert!(p.message.contains("A new.txt"), "{}", p.message);
        // mixed A/M targets keep the generic revert warning
        app.popups.clear();
        app.queue
            .push(InternalEvent::Confirm(ConfirmAction::Revert(vec![
                "new.txt".into(),
                "m.txt".into(),
            ])));
        app.handle_queue_events();
        let Some(Popup::Confirm(p2)) = app.popups.last() else {
            panic!("expected confirm popup");
        };
        assert!(p2.message.contains(MSG.revert_confirm), "{}", p2.message);
        assert!(!p2.message.contains("Undo add?"), "{}", p2.message);
    }

    #[test]
    fn revert_confirm_truncates_long_path_list() {
        let Some(repo) = TestRepo::new() else { return };
        let (mut app, _rx) = app_with(&repo);
        let paths: Vec<String> = (0..10).map(|i| format!("dir/f{i:02}.txt")).collect();
        app.queue
            .push(InternalEvent::Confirm(ConfirmAction::Revert(paths)));
        app.handle_queue_events();
        let Some(Popup::Confirm(p)) = app.popups.last() else {
            panic!("expected confirm popup");
        };
        assert!(p.message.contains("dir/f00.txt"), "{}", p.message);
        assert!(p.message.contains("dir/f07.txt"), "{}", p.message);
        assert!(!p.message.contains("dir/f08.txt"), "{}", p.message);
        assert!(p.message.contains("… and 2 more"), "{}", p.message);
        // a short list is shown in full, one file per line like the commit
        // confirmation (not joined into a single line)
        app.popups.clear();
        app.queue
            .push(InternalEvent::Confirm(ConfirmAction::Revert(vec![
                "a.txt".into(),
                "b.txt".into(),
            ])));
        app.handle_queue_events();
        let Some(Popup::Confirm(p2)) = app.popups.last() else {
            panic!("expected confirm popup");
        };
        let lines: Vec<&str> = p2.message.lines().collect();
        assert!(lines.contains(&"Files:"), "{}", p2.message);
        assert!(lines.contains(&"    a.txt"), "{}", p2.message);
        assert!(lines.contains(&"    b.txt"), "{}", p2.message);
        assert!(!p2.message.contains("more"), "{}", p2.message);
    }

    /// On a short terminal the revert confirmation grows to show every
    /// listed file and the "more" tail, instead of clipping the list.
    #[test]
    fn revert_confirm_fits_short_terminal() {
        let Some(repo) = TestRepo::new() else { return };
        let (mut app, _rx) = app_with(&repo);
        let paths: Vec<String> = (0..8).map(|i| format!("dir/file{i}.txt")).collect();
        app.queue
            .push(InternalEvent::Confirm(ConfirmAction::Revert(paths)));
        app.handle_queue_events();
        let t = test_support::render(80, 24, |f| app.draw(f).unwrap());
        let s = test_support::dump(&t);
        assert!(s.contains("dir/file7.txt"), "{s}");
        assert!(s.contains("[y] yes"), "{s}");
    }

    #[test]
    fn unchanged_search_popup_text_keeps_server_search() {
        let Some(repo) = TestRepo::new() else { return };
        let (mut app, rx) = app_with(&repo);
        app.handle_async(AsyncSvnNotification::Log(
            0,
            Ok(vec![log_entry(3, "third"), log_entry(2, "second")]),
        ));
        // type "second", then Enter: full-history search results shown
        app.queue
            .push(InternalEvent::LogSearchInput("second".into()));
        app.handle_queue_events();
        app.queue.push(InternalEvent::SearchLog("second".into()));
        app.handle_queue_events();
        let _ = recv(&rx);
        app.handle_async(AsyncSvnNotification::LogSearch {
            pattern: "second".into(),
            result: Ok(vec![log_entry(2, "second")]),
        });
        assert_eq!(app.log.search_pattern(), Some("second"));
        assert_eq!(app.log.entries.len(), 1);
        // reopen the popup (pre-filled with the current text) and close
        // it unchanged: Esc re-sends the initial text, which is a no-op —
        // the search mode and its results survive, and no reload is issued
        app.queue.push(InternalEvent::OpenLogSearch);
        app.handle_queue_events();
        app.queue
            .push(InternalEvent::LogSearchInput("second".into()));
        app.handle_queue_events();
        assert_eq!(app.log.search_pattern(), Some("second"));
        assert_eq!(app.log.entries.len(), 1);
        assert!(rx.recv_timeout(Duration::from_millis(200)).is_err());
    }

    #[test]
    fn changed_search_popup_text_reloads_the_plain_log() {
        let Some(repo) = TestRepo::new() else { return };
        let (mut app, rx) = app_with(&repo);
        app.handle_async(AsyncSvnNotification::Log(
            0,
            Ok(vec![log_entry(3, "third"), log_entry(2, "second")]),
        ));
        app.queue
            .push(InternalEvent::LogSearchInput("second".into()));
        app.handle_queue_events();
        app.queue.push(InternalEvent::SearchLog("second".into()));
        app.handle_queue_events();
        let _ = recv(&rx);
        app.handle_async(AsyncSvnNotification::LogSearch {
            pattern: "second".into(),
            result: Ok(vec![log_entry(2, "second")]),
        });
        assert_eq!(app.log.search_pattern(), Some("second"));
        // typing a *different* text drops the search mode AND reloads the
        // plain paged log, so pagination cannot append pages onto the
        // sparse search results
        app.queue.push(InternalEvent::LogSearchInput("thi".into()));
        app.handle_queue_events();
        assert!(app.log.search_pattern().is_none());
        assert_eq!(app.log.filter(), "thi");
        assert!(matches!(recv(&rx), AsyncSvnNotification::Log(..)));
    }

    fn ts_key(code: crossterm::event::KeyCode) -> crossterm::event::Event {
        crossterm::event::Event::Key(crossterm::event::KeyEvent::new(
            code,
            crossterm::event::KeyModifiers::NONE,
        ))
    }

    fn ctrl_key(code: crossterm::event::KeyCode) -> crossterm::event::Event {
        crossterm::event::Event::Key(crossterm::event::KeyEvent::new(
            code,
            crossterm::event::KeyModifiers::CONTROL,
        ))
    }

    /// App without a real SVN working copy (runs even where svn is absent).
    fn repo_less_app() -> App {
        let (tx, _rx) = unbounded();
        let queue = Queue::new();
        let ctx = Context {
            queue: queue.clone(),
            theme: Theme::default(),
        };
        let cwd = std::env::temp_dir();
        let svn = crate::svn::Svn::new(cwd.clone(), tx);
        App::new(cwd, svn, ctx)
    }

    #[test]
    fn which_key_toggles_with_ctrl_h_and_hides_on_next_input() {
        let mut app = repo_less_app();
        assert!(!app.which_key.is_visible());

        app.handle_input(&ctrl_key(KeyCode::Char('h'))).unwrap();
        assert!(app.which_key.is_visible());
        app.handle_input(&ctrl_key(KeyCode::Char('h'))).unwrap();
        assert!(!app.which_key.is_visible());
        app.handle_input(&ctrl_key(KeyCode::Char('h'))).unwrap();
        assert!(app.which_key.is_visible());

        // any other key hides the panel and is still handled normally
        app.handle_input(&ts_key(KeyCode::Char('?'))).unwrap();
        assert!(!app.which_key.is_visible());
        app.handle_queue_events();
        assert!(matches!(app.popups.last(), Some(Popup::Help(_))));
    }

    #[test]
    fn ctrl_h_works_in_text_inputs_and_over_popups() {
        let mut app = repo_less_app();

        // commit input focused: Ctrl+h toggles the panel, plain 'h' edits text
        app.status.set_focus(PaneFocus::Commit);
        app.handle_input(&ctrl_key(KeyCode::Char('h'))).unwrap();
        assert!(app.which_key.is_visible());
        assert_eq!(app.status.commit.text(), "");
        app.handle_input(&ts_key(KeyCode::Char('h'))).unwrap();
        assert!(!app.which_key.is_visible());
        assert_eq!(app.status.commit.text(), "h");

        // .svnignore editor: Ctrl+h is intercepted before the textarea (so
        // it no longer acts as the textarea's delete_char there), typing
        // still works and the next key is passed through normally
        app.status.set_focus(PaneFocus::Tree);
        app.active_tab = Tab::Ignore;
        app.handle_input(&ts_key(KeyCode::Char('a'))).unwrap();
        app.handle_input(&ts_key(KeyCode::Char('b'))).unwrap();
        assert_eq!(app.ignore.content(), "ab");
        app.handle_input(&ctrl_key(KeyCode::Char('h'))).unwrap();
        assert!(app.which_key.is_visible());
        assert_eq!(app.ignore.content(), "ab");
        app.handle_input(&ts_key(KeyCode::Char('h'))).unwrap();
        assert!(!app.which_key.is_visible());
        assert_eq!(app.ignore.content(), "abh");

        // popup open: Ctrl+h toggles the panel, the next key still reaches
        // the popup
        app.active_tab = Tab::Status;
        let ctx = app.ctx.clone();
        app.push_popup(Popup::msg(&ctx, "hello".into(), false));
        app.handle_input(&ctrl_key(KeyCode::Char('h'))).unwrap();
        assert!(app.which_key.is_visible());
        assert_eq!(app.popups.len(), 1);
        app.handle_input(&ts_key(KeyCode::Char('x'))).unwrap();
        assert!(!app.which_key.is_visible());
        app.handle_queue_events();
        assert!(app.popups.is_empty());
    }

    #[test]
    fn which_key_state_tracks_selection_log_patches_commit_and_cancel() {
        let mut app = repo_less_app();
        let st = app.which_key_state();
        assert!(!st.has_items);
        assert!(!st.has_selection);
        assert!(st.ignore_clean);
        assert!(!st.has_commit_history);
        assert!(!st.cancellable_operation);
        assert!(!st.has_diff);

        app.handle_async(AsyncSvnNotification::Status(
            0,
            Ok(vec![entry('M', "a.txt"), entry('?', "new.txt")]),
        ));
        let st = app.which_key_state();
        assert!(st.has_items);
        assert!(st.has_selection);
        assert!(st.selection_is_file);
        assert!(st.selection_versioned);
        assert!(st.has_stageable);
        assert!(st.has_revert_target);
        assert!(!st.selection_addable);

        // move to the unversioned file: addable, no longer revertable
        app.status.tree.event(&ts_key(KeyCode::Char('j'))).unwrap();
        assert_eq!(
            app.status.tree.selection_entry().map(|e| e.path.as_str()),
            Some("new.txt")
        );
        let st = app.which_key_state();
        assert!(st.selection_addable);
        assert!(!st.selection_versioned);
        assert!(!st.has_revert_target);

        // staging a modified file enables UnstageAll and keeps revert target
        app.status.tree.set_staged(&["a.txt".to_string()]);
        let st = app.which_key_state();
        assert!(st.has_staged);
        assert!(st.has_revert_target);

        // diff content feeds the StatusDiff context; loading hides it again
        // even though the old parsed rows are still cached
        let parsed = parse_diff_content("Index: a\n===\n@@ -1 +1 @@\n-a\n+b\n");
        app.status.diff.set_prepared("a.txt".to_string(), parsed);
        assert!(app.which_key_state().has_diff);
        app.status.diff.set_loading("a.txt".to_string());
        assert!(!app.which_key_state().has_diff);

        // log tab state comes from log entries / selection
        app.handle_async(AsyncSvnNotification::Log(
            0,
            Ok(vec![log_entry(3, "three")]),
        ));
        app.active_tab = Tab::Log;
        let st = app.which_key_state();
        assert!(st.has_items);
        assert!(st.has_selection);
        app.log.entries.clear();
        let st = app.which_key_state();
        assert!(!st.has_items);
        assert!(!st.has_selection);

        // patches tab: only entries matter
        app.active_tab = Tab::Patches;
        app.patches.entries.clear();
        let st = app.which_key_state();
        assert!(!st.has_items);
        assert!(!st.has_selection);
        app.patches
            .entries
            .push(crate::components::patches::PatchFile {
                name: "p.patch".into(),
                path: "/tmp/p.patch".into(),
                size: 1,
                modified: None,
            });
        let st = app.which_key_state();
        assert!(st.has_items);
        assert!(st.has_selection);
        app.patches.entries.clear();

        // commit history availability (the log feed above stocked it)
        app.active_tab = Tab::Status;
        assert!(app.which_key_state().has_commit_history);
        app.status.commit.set_history(vec![HistoryEntry {
            message: "m".into(),
            author: "a".into(),
        }]);
        assert!(app.which_key_state().has_commit_history);

        // .svnignore editor dirty state flips ignore_clean
        app.active_tab = Tab::Ignore;
        assert!(app.which_key_state().ignore_clean);
        app.handle_input(&ts_key(KeyCode::Char('a'))).unwrap();
        assert!(!app.which_key_state().ignore_clean);
        app.active_tab = Tab::Status;

        // cancellable operation mirrors request_cancel_operation's rule
        app.pending_mutations = 1;
        for label in [
            "svn update file",
            "svn update -r 5 a.txt",
            "svn switch ^/branches/x",
            "svn cleanup",
        ] {
            app.operation = Some((label.into(), Instant::now()));
            assert!(
                app.which_key_state().cancellable_operation,
                "{label} should be cancellable"
            );
        }
        app.operation = Some(("svn commit".into(), Instant::now()));
        assert!(!app.which_key_state().cancellable_operation);
        app.pending_mutations = 0;
        assert!(!app.which_key_state().cancellable_operation);
    }

    #[test]
    fn which_key_hides_on_paste_resize_and_fatal_errors() {
        let mut app = repo_less_app();
        app.status.set_focus(PaneFocus::Commit);

        // resize hides the panel without being consumed
        app.handle_input(&ctrl_key(KeyCode::Char('h'))).unwrap();
        assert!(app.which_key.is_visible());
        app.handle_input(&Event::Resize(80, 24)).unwrap();
        assert!(!app.which_key.is_visible());

        // paste hides the panel and still reaches the commit textarea
        app.handle_input(&ctrl_key(KeyCode::Char('h'))).unwrap();
        app.handle_input(&Event::Paste("hi".into())).unwrap();
        assert!(!app.which_key.is_visible());
        assert_eq!(app.status.commit.text(), "hi");

        // fatal_error + empty popup stack quits on input; Ctrl+h still
        // toggles the panel once instead of quitting immediately
        let mut app = repo_less_app();
        app.fatal_error = Some("boom".into());
        app.handle_input(&ctrl_key(KeyCode::Char('h'))).unwrap();
        assert!(app.which_key.is_visible());
        assert!(!app.quitting);
        app.handle_input(&ts_key(KeyCode::Char('x'))).unwrap();
        assert!(!app.which_key.is_visible());
        assert!(app.quitting);
    }

    #[test]
    fn which_key_context_follows_tab_focus_and_popup() {
        let mut app = repo_less_app();
        assert_eq!(app.which_key_context(), HintContext::StatusTree);
        app.status.set_focus(PaneFocus::Diff);
        assert_eq!(app.which_key_context(), HintContext::StatusDiff);
        app.status.set_focus(PaneFocus::Commit);
        assert_eq!(app.which_key_context(), HintContext::StatusCommit);

        // the commit input's modal recent-message picker is its own context
        app.status.commit.set_history(vec![HistoryEntry {
            message: "fix: thing".into(),
            author: "alice".into(),
        }]);
        app.handle_input(&ts_key(KeyCode::Tab)).unwrap();
        assert!(app.status.commit.history_picker_open());
        assert_eq!(app.which_key_context(), HintContext::CommitHistory);
        app.handle_input(&ts_key(KeyCode::Esc)).unwrap();
        assert!(!app.status.commit.history_picker_open());
        assert_eq!(app.which_key_context(), HintContext::StatusCommit);

        app.active_tab = Tab::Log;
        app.log.focus = crate::components::log::LogPane::List;
        assert_eq!(app.which_key_context(), HintContext::LogList);
        app.log.focus = crate::components::log::LogPane::Detail;
        assert_eq!(app.which_key_context(), HintContext::LogDetail);

        app.active_tab = Tab::Patches;
        assert_eq!(app.which_key_context(), HintContext::Patches);
        app.active_tab = Tab::Ignore;
        assert_eq!(app.which_key_context(), HintContext::IgnoreEditor);
        app.active_tab = Tab::Repo;
        app.repo.focus = crate::components::repo::RepoPane::Tree;
        assert_eq!(app.which_key_context(), HintContext::RepoTree);
        app.repo.focus = crate::components::repo::RepoPane::Preview;
        assert_eq!(app.which_key_context(), HintContext::RepoPreview);

        // every popup variant maps to its own context; the topmost wins
        let ctx = app.ctx.clone();
        let cases = vec![
            (
                Popup::confirm(&ctx, "m".into(), ConfirmAction::Update),
                HintContext::PopupConfirm,
            ),
            (
                Popup::msg(&ctx, "m".into(), false),
                HintContext::PopupMessage,
            ),
            (Popup::help(&ctx), HintContext::PopupHelp),
            (
                Popup::output(&ctx, "t".into(), "c"),
                HintContext::PopupOutput,
            ),
            (
                Popup::Diff(DiffPopup::new(&ctx, "t".into(), "c")),
                HintContext::PopupDiff,
            ),
            (Popup::blame(&ctx, "f"), HintContext::PopupBlame),
            (Popup::file_log(&ctx, "f"), HintContext::PopupFileLog),
            (Popup::file_finder(&ctx), HintContext::PopupFileFinder),
            (Popup::log_search(&ctx, ""), HintContext::PopupLogSearch),
            (
                Popup::status_filter(&ctx, ""),
                HintContext::PopupStatusFilter,
            ),
            (Popup::switch(&ctx, "trunk"), HintContext::PopupSwitch),
            (
                Popup::changed_paths(&ctx, 1, vec![]),
                HintContext::PopupChangedPaths,
            ),
        ];
        for (popup, expected) in cases {
            app.popups.clear();
            app.push_popup(popup);
            assert_eq!(app.which_key_context(), expected);
            // and a second popup on top takes precedence
            app.push_popup(Popup::msg(&ctx, "top".into(), false));
            assert_eq!(app.which_key_context(), HintContext::PopupMessage);
        }
    }

    #[test]
    fn which_key_draws_bottom_aligned_above_status_bar() {
        let mut app = repo_less_app();
        // Seed a modified file so the dynamic state includes selection-based
        // hints (stage/diff/blame/...).
        app.handle_async(AsyncSvnNotification::Status(
            0,
            Ok(vec![entry('M', "a.txt")]),
        ));
        let t = test_support::render(100, 30, |f| app.draw(f).unwrap());
        assert!(!test_support::dump(&t).contains("Which-key"));

        app.handle_input(&ctrl_key(KeyCode::Char('h'))).unwrap();
        let t = test_support::render(100, 30, |f| app.draw(f).unwrap());
        let s = test_support::dump(&t);
        assert!(s.contains("Which-key · Status · Files"), "{s}");
        assert!(s.contains("Stage / unstage"), "{s}");
        assert!(s.contains("Quit"), "{s}");
        let lines: Vec<&str> = s.lines().collect();
        // row 29 is the status bar; the panel's bottom border sits at row 28
        assert!(lines[29].contains("spc stage"), "{:?}", lines[29]);
        assert!(lines[28].contains('└'), "{:?}", lines[28]);

        // the next key hides the panel and still reaches the status tree
        app.handle_input(&ts_key(KeyCode::Char('j'))).unwrap();
        assert!(!app.which_key.is_visible());
        let t2 = test_support::render(100, 30, |f| app.draw(f).unwrap());
        assert!(!test_support::dump(&t2).contains("Which-key"));
    }

    #[test]
    fn which_key_draws_in_popup_context_and_survives_degenerate_terminal() {
        let mut app = repo_less_app();
        let ctx = app.ctx.clone();
        app.push_popup(Popup::confirm(&ctx, "sure?".into(), ConfirmAction::Update));
        app.handle_input(&ctrl_key(KeyCode::Char('h'))).unwrap();
        let t = test_support::render(100, 30, |f| app.draw(f).unwrap());
        let s = test_support::dump(&t);
        assert!(s.contains("Which-key · Confirm"), "{s}");
        assert!(s.contains("Deny"), "{s}");
        assert!(!s.contains("Switch tab"), "{s}");

        // degenerate / tiny terminals never panic even with the panel shown
        test_support::render(0, 30, |f| app.draw(f).unwrap());
        test_support::render(80, 0, |f| app.draw(f).unwrap());
        test_support::render(20, 5, |f| app.draw(f).unwrap());
    }
}
