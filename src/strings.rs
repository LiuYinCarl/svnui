//! User-facing strings, centralized like gitui's `strings` module.

pub struct Title {
    pub status: &'static str,
    pub log: &'static str,
    pub log_detail: &'static str,
    pub patches: &'static str,
    pub help: &'static str,
    pub blame: &'static str,
    pub confirm: &'static str,
    pub message: &'static str,
    pub file_history: &'static str,
    pub file_finder: &'static str,
    pub log_search: &'static str,
    pub status_filter: &'static str,
    pub switch: &'static str,
    pub which_key: &'static str,
}

pub const TITLE: Title = Title {
    status: "Files (svn status)",
    log: "Log (svn log)",
    log_detail: "Revision details",
    patches: "Patches",
    help: "Help",
    blame: "Blame",
    confirm: "Confirm",
    message: "Message",
    file_history: "File history",
    file_finder: "Find file",
    log_search: "Search commits",
    status_filter: "Filter status files",
    switch: "Switch working copy",
    which_key: "Which-key",
};

pub struct Msg {
    pub loading: &'static str,
    pub loading_suffix: &'static str,
    pub no_working_copy: &'static str,
    pub empty_log: &'static str,
    pub empty_log_filtered: &'static str,
    pub empty_status: &'static str,
    /// Status pane empty message while the flat view is active (no M/A/D)
    pub empty_flat: &'static str,
    pub commit_staged: &'static str,
    pub commit_nothing_staged: &'static str,
    pub revert_confirm: &'static str,
    /// Revert confirmation when every target is a scheduled add ('A'):
    /// `svn revert` only un-schedules those, nothing is restored/lost.
    pub undo_add_confirm: &'static str,
    pub update_confirm: &'static str,
    pub cleanup_confirm: &'static str,
    /// Appended to svn errors that ask for a cleanup (E155004/E155037)
    pub cleanup_hint: &'static str,
    pub switch_confirm: &'static str,
    pub update_to_rev_confirm: &'static str,
    pub add_done: &'static str,
    pub remove_done: &'static str,
    pub revert_done: &'static str,
    pub cleanup_done: &'static str,
    pub switch_done: &'static str,
    pub empty_patches: &'static str,
    pub patch_saved: &'static str,
    pub patch_nothing_to_save: &'static str,
    pub patch_deleted: &'static str,
    pub apply_patch_confirm: &'static str,
    pub delete_patch_confirm: &'static str,
    /// Status-tree title suffix while a `.svnignore` filter is active
    pub svnignore_hidden: &'static str,
    /// Diff view: the whitespace-only filter matched nothing
    pub no_ws_changes: &'static str,
    /// Which-key panel footer: close the panel
    pub which_key_close: &'static str,
    /// Which-key panel footer: open the full help (only where `?` works)
    pub which_key_help: &'static str,
    /// Which-key panel footer prefix when some hints did not fit
    pub which_key_more: &'static str,
    /// Log tab: current SVN author could not be determined (`m` shortcut)
    pub unknown_author: &'static str,
    /// Log tab: my-commits title suffix while older batches prefetch
    pub loading_older: &'static str,
    /// Commit refused while a working-copy mutation / switch refresh runs
    pub commit_busy: &'static str,
}

/// Title suffix for the log tab's "my commits" view.
pub fn my_log_title(author: &str, recent: usize) -> String {
    format!("my commits: {author} (latest {recent})")
}

/// Empty-list message for the "my commits" view.
pub fn empty_my_log(recent: usize) -> String {
    format!("No own commits in the latest {recent}")
}

pub const MSG: Msg = Msg {
    loading: "Loading...",
    loading_suffix: "(loading…)",
    no_working_copy: "Error: not an SVN working copy (svn info failed)",
    empty_log: "No revisions found",
    empty_log_filtered: "No match in loaded commits — press / then Enter to search all history",
    empty_status: "Working copy is clean",
    empty_flat: "No M/A/D files in flat view — f toggles the tree",
    commit_staged: "Commit staged changes?",
    commit_nothing_staged: "Nothing staged — stage files with space, or stage all with A",
    revert_confirm: "Revert local changes? (discards modifications)",
    undo_add_confirm: "Undo add? (svn revert un-schedules it; a plain new file stays on disk)",
    update_confirm: "Run svn update?",
    cleanup_confirm: "Run svn cleanup? It removes write locks left by an interrupted operation; make sure no other SVN client is using this working copy.",
    cleanup_hint: "Hint: press C to run svn cleanup",
    switch_confirm: "Switch the working copy? Local changes are kept; conflicts are postponed.",
    update_to_rev_confirm: "Update working copy to selected revision?",
    add_done: "Added to version control",
    remove_done: "Scheduled for deletion",
    revert_done: "Reverted",
    cleanup_done: "Working copy cleaned",
    switch_done: "Working copy switched",
    empty_patches: "No patches yet — press P to save the working-copy changes as a patch file",
    patch_saved: "Saved patch",
    patch_nothing_to_save: "No local changes — nothing to save as a patch",
    patch_deleted: "Deleted patch",
    apply_patch_confirm: "Apply this patch to the working copy? (svn patch)",
    delete_patch_confirm: "Delete this patch file?",
    svnignore_hidden: "hidden by .svnignore",
    no_ws_changes: "No whitespace-only changes in this diff",
    which_key_close: "Ctrl+h close",
    which_key_help: "? help",
    which_key_more: "… more",
    unknown_author: "Cannot determine the current SVN user yet — commit once or configure cached credentials",
    loading_older: "loading older…",
    commit_busy: "A branch switch or its info refresh is still running — wait before committing",
};
