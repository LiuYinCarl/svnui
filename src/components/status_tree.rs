//! Status file tree: shows `svn status` entries grouped by directory,
//! supports staging (commit set), filtering, selection-driven diff, and
//! on-demand expansion of unversioned dirs (svn never lists their children).

use super::status_flat;
use super::{Context, DrawableComponent, EventState};
use crate::ignore_filter::IgnoreFilter;
use crate::keys::{HintState, KeyAction, key_match};
use crate::queue::{ConfirmAction, InternalEvent};
use crate::strings::{self, TITLE};
use crate::svn::models::{StatusEntry, TreeItem, TreeItemKind};
use crate::ui;
use crate::ui::style::Theme;
use crossterm::event::Event;
use ratatui::Frame;
use ratatui::layout::Rect;
use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, Borders};
use std::collections::{HashMap, HashSet};
use std::path::PathBuf;

/// Internal tree node while building.
#[derive(Clone, Debug)]
struct Node {
    name: String,
    path: String,
    is_dir: bool,
    /// Index into `entries` if this path has its own status entry
    entry: Option<usize>,
    children: Vec<Node>,
}

/// Cached per-directory rendering info: staged/total counts covering the
/// directory's own status entry plus descendant files, and the directory's
/// own status entry (for showing its status char on the dir line).
#[derive(Clone, Copy, Default)]
struct DirCounts {
    staged: usize,
    total: usize,
    /// The dir's own status entry (for its status char and flags).
    own_status: Option<OwnStatus>,
}

/// Status badges for a directory's own entry.
#[derive(Clone, Copy, Default)]
struct OwnStatus {
    code: char,
    tree_conflict: bool,
    switched: bool,
    locked: char,
    lock: char,
    copied: char,
}

pub struct StatusTreeComponent {
    ctx: Context,
    entries: Vec<StatusEntry>,
    visible: Vec<TreeItem>,
    expanded: HashSet<String>,
    selection: usize,
    scroll: std::cell::Cell<usize>,
    /// Paths included in the commit set (staged)
    pub staged: HashSet<String>,
    /// Paths explicitly removed from the commit set. Used so expanding a
    /// staged added directory does not pull an unstaged child back in.
    unstaged: HashSet<String>,
    /// `Some(n)` while a `.svnignore` filter is active and hid `n` status
    /// entries (shown in the title so the filter is not mistaken for a
    /// bug); `None` when no `.svnignore` is in effect
    svnignore_hidden: Option<usize>,
    filter: String,
    /// Flat view (`f`): M/A/D files only, path-sorted with compact names,
    /// instead of the directory tree
    flat: bool,
    pub pending: bool,
    pub focused: bool,
    /// Cache of per-directory counts, recomputed only when the staged set
    /// or the status entries change (not per draw).
    counts_cache: std::cell::RefCell<std::collections::HashMap<String, DirCounts>>,
    counts_dirty: std::cell::Cell<bool>,
    /// Working-copy root the status paths are relative to (set by the
    /// app). Empty disables reading unversioned directories from disk.
    root: PathBuf,
    /// `.svnignore` rules the status entries were filtered with: reused
    /// when an unversioned directory is expanded from disk, so hidden
    /// children stay hidden.
    ignore: Option<IgnoreFilter>,
}

impl StatusTreeComponent {
    pub fn new(ctx: &Context) -> Self {
        Self {
            ctx: ctx.clone(),
            entries: Vec::new(),
            visible: Vec::new(),
            expanded: HashSet::new(),
            selection: 0,
            scroll: std::cell::Cell::new(0),
            staged: HashSet::new(),
            unstaged: HashSet::new(),
            svnignore_hidden: None,
            filter: String::new(),
            flat: false,
            pending: true,
            focused: true,
            counts_cache: std::cell::RefCell::new(std::collections::HashMap::new()),
            counts_dirty: std::cell::Cell::new(true),
            root: PathBuf::new(),
            ignore: None,
        }
    }

    // ----- public API used by the app -----

    pub fn update(&mut self, entries: Vec<StatusEntry>) {
        self.update_with_filter(entries, None);
    }

    /// [`Self::update`] plus the `.svnignore` rules the entries were
    /// filtered with: kept so expanded unversioned directories can be
    /// re-read from disk after a refresh without re-exposing hidden files.
    pub fn update_with_filter(&mut self, entries: Vec<StatusEntry>, ignore: Option<IgnoreFilter>) {
        self.pending = false;
        self.ignore = ignore;
        self.entries = entries;
        // Materialize the children of expanded unversioned dirs *before*
        // pruning the staged set (see `prune_staged`).
        self.synthesize_expanded();
        self.prune_staged();
        self.counts_dirty.set(true);
        self.rebuild_visible();
    }

    /// Drop staged paths that no longer have a status entry (committed or
    /// reverted elsewhere) so they cannot poison the next commit.
    ///
    /// Children of unversioned dirs are an exception: `svn status` never
    /// lists them, so a staged child is absent from the snapshot while its
    /// add is still in flight (and after the dir was collapsed). Keep it
    /// while the file exists on disk — a deleted one is pruned as usual.
    fn prune_staged(&mut self) {
        if self.staged.is_empty() && self.unstaged.is_empty() {
            return;
        }
        let present: HashSet<&str> = self.entries.iter().map(|e| e.path.as_str()).collect();
        let unversioned_dirs: HashSet<&str> = self
            .entries
            .iter()
            .filter(|e| e.is_dir && e.status == '?')
            .map(|e| e.path.as_str())
            .collect();
        let root = &self.root;
        let valid = |p: &String| {
            present.contains(p.as_str())
                || (!root.as_os_str().is_empty()
                    && under_unversioned_dir(p, &unversioned_dirs)
                    && std::fs::symlink_metadata(root.join(p)).is_ok())
        };
        self.staged.retain(&valid);
        self.unstaged.retain(&valid);
    }

    /// Set the working-copy root that status paths are relative to. The
    /// app re-points this after `svn info` re-roots a subdirectory launch
    /// and passes the launch directory when no info is available yet.
    pub fn set_root(&mut self, root: PathBuf) {
        if self.root != root {
            // expanded paths are relative to the previous base
            self.expanded.clear();
        }
        self.root = root;
    }

    pub fn is_empty(&self) -> bool {
        self.visible.is_empty()
    }

    /// Number of currently visible tree items (files + dirs).
    pub fn visible_len(&self) -> usize {
        self.visible.len()
    }

    /// The active path-substring filter (empty = no filtering).
    pub fn filter(&self) -> &str {
        &self.filter
    }

    /// Whether the flat view is active.
    pub fn is_flat(&self) -> bool {
        self.flat
    }

    /// Set the path-substring filter and rebuild the visible list. Called
    /// live while typing in the filter popup, and with an empty string to
    /// clear the filter.
    pub fn set_filter(&mut self, filter: String) {
        self.filter = filter;
        self.rebuild_visible();
    }

    pub fn selection_path(&self) -> Option<String> {
        self.visible.get(self.selection).map(|t| t.path.clone())
    }

    pub fn selection_entry(&self) -> Option<&StatusEntry> {
        let item = self.visible.get(self.selection)?;
        match &item.kind {
            TreeItemKind::File { entry } => self.entries.get(*entry),
            TreeItemKind::Dir { .. } => None,
        }
    }

    /// Paths affected by staging the item under the cursor. For a directory
    /// this includes the directory's own status entry (if any — e.g. an
    /// unversioned or property-changed dir) plus all descendant files; svn
    /// accepts directories as add/commit/revert targets. An unversioned
    /// dir is the exception: `svn add` already recurses, so only the dir
    /// itself is returned (see `files_under`).
    pub fn paths_at_selection(&self) -> Vec<String> {
        let Some(item) = self.visible.get(self.selection) else {
            return Vec::new();
        };
        match &item.kind {
            TreeItemKind::File { .. } => vec![item.path.clone()],
            TreeItemKind::Dir { .. } => self.files_under(&item.path),
        }
    }

    /// Toggle staging for the item under the cursor. Returns the paths that
    /// were newly staged (so the app can run `svn add` for unversioned ones)
    /// and the paths that were unstaged.
    ///
    /// Dir-toggle semantics: if anything stageable under the selection is
    /// unstaged, stage it all (complete, don't invert); only when everything
    /// is staged does the toggle unstage. Obstructed ('~') and conflicted
    /// entries cannot be committed and are never staged. Missing ('!')
    /// entries are staged too — staging them queues an `svn rm` so the
    /// deletion is scheduled and can be committed (see the ToggleStage
    /// handler).
    pub fn toggle_stage_at_selection(&mut self) -> (Vec<String>, Vec<String>) {
        let paths = self.paths_at_selection();
        if paths.is_empty() {
            return (Vec::new(), Vec::new());
        }
        let by_path = self.entries_by_path();
        let stageable_paths: Vec<&String> = paths
            .iter()
            .filter(|p| by_path.get(p.as_str()).is_none_or(|e| stageable(e)))
            .collect();
        if stageable_paths.iter().all(|p| self.staged.contains(*p)) {
            // Everything stageable is already staged → unstage everything
            // under the selection. This also clears staged paths that have
            // since turned unstageable (e.g. the file went missing).
            let removed: Vec<String> = paths
                .iter()
                .filter(|p| self.staged.contains(*p))
                .cloned()
                .collect();
            if !removed.is_empty() {
                self.unset_staged(&paths);
                return (Vec::new(), removed);
            }
        }
        if stageable_paths.is_empty() {
            self.ctx.queue.push(InternalEvent::ShowInfoMsg(
                "Nothing stageable here (obstructed/conflicted files must be fixed first)"
                    .to_string(),
            ));
            return (Vec::new(), Vec::new());
        }
        let added: Vec<String> = stageable_paths
            .iter()
            .filter(|p| !self.staged.contains(**p))
            .map(|p| (*p).clone())
            .collect();
        self.set_staged(&added);
        (added, Vec::new())
    }

    pub fn set_staged(&mut self, paths: &[String]) {
        for p in paths {
            self.staged.insert(p.clone());
            self.unstaged.remove(p);
        }
        if !paths.is_empty() {
            self.counts_dirty.set(true);
        }
    }

    pub fn unset_staged(&mut self, paths: &[String]) {
        for p in paths {
            // Only an actual removal from the commit set counts as an
            // explicit exclusion; reverting an unstaged path must not make
            // a future added-directory expansion skip it.
            if self.staged.remove(p) {
                self.unstaged.insert(p.clone());
            }
        }
        if !paths.is_empty() {
            self.counts_dirty.set(true);
        }
    }

    pub fn clear_staged(&mut self) {
        if !self.staged.is_empty() {
            self.counts_dirty.set(true);
        }
        self.staged.clear();
        self.unstaged.clear();
    }

    /// Record how many status entries a `.svnignore` filter hid (`None` =
    /// no filter in effect). Shown in the title so users do not mistake
    /// the missing entries for a bug.
    pub fn set_svnignore_hidden(&mut self, hidden: Option<usize>) {
        self.svnignore_hidden = hidden;
    }

    /// Whether the staged set contains any directory path. Staged paths
    /// without a current status entry count as non-directories.
    pub fn staged_contains_dir(&self) -> bool {
        let by_path = self.entries_by_path();
        self.staged
            .iter()
            .any(|p| by_path.get(p.as_str()).is_some_and(|e| e.is_dir))
    }

    /// Paths that must be reverted recursively because SVN rejects an
    /// `--depth empty` revert on them (or would leave their children
    /// scheduled/missing): scheduled add/delete/replace and missing dirs.
    /// Normal directories with property edits stay non-recursive so child
    /// modifications not selected for revert are preserved.
    pub fn revert_recursive_paths(&self, paths: &[String]) -> Vec<String> {
        let by_path = self.entries_by_path();
        paths
            .iter()
            .filter(|p| {
                by_path
                    .get(p.as_str())
                    .is_some_and(|e| e.is_dir && matches!(e.status, 'A' | 'D' | '!' | 'R'))
            })
            .cloned()
            .collect()
    }

    /// Whether any of the given paths is a directory with a status entry.
    pub fn any_dir(&self, paths: &[String]) -> bool {
        let by_path = self.entries_by_path();
        paths
            .iter()
            .any(|p| by_path.get(p.as_str()).is_some_and(|e| e.is_dir))
    }

    /// Expand commit target paths so svn accepts and completes the commit:
    ///
    /// - every scheduled-add ('A') ancestor directory of a target becomes a
    ///   target itself — svn refuses the commit otherwise (E200009: the
    ///   parent "is not part of the commit, yet its child ... is");
    /// - a target that is itself a scheduled-add directory is expanded to
    ///   its scheduled-add descendants: directory targets are committed
    ///   with `--depth empty` (which keeps unstaged descendants of
    ///   *versioned* dirs out), and that would strand a new directory's
    ///   children in the working copy as an empty-dir commit.
    ///
    /// The result is deduplicated and sorted (parents sort before their
    /// children).
    pub fn expand_commit_paths(&self, paths: &[String]) -> Vec<String> {
        let by_path = self.entries_by_path();
        self.expand_commit_paths_with(paths, &by_path)
    }

    /// Body of [`StatusTreeComponent::expand_commit_paths`] against a
    /// prebuilt path→entry map, so a caller touching many paths (commit
    /// confirmation) builds the map once instead of one linear scan per
    /// path (O(staged × entries) froze commit on 100k-entry working copies).
    fn expand_commit_paths_with(
        &self,
        paths: &[String],
        by_path: &HashMap<&str, &StatusEntry>,
    ) -> Vec<String> {
        let is_added_dir = |e: &StatusEntry| e.is_dir && e.status == 'A';
        let mut out: Vec<String> = paths.to_vec();
        let mut seen: HashSet<String> = paths.iter().cloned().collect();
        for p in paths {
            let mut ancestor = p.as_str();
            while let Some((parent, _)) = ancestor.rsplit_once('/') {
                if by_path.get(parent).copied().is_some_and(is_added_dir)
                    && seen.insert(parent.to_string())
                {
                    out.push(parent.to_string());
                }
                ancestor = parent;
            }
        }
        // Expand scheduled-add descendants only for scheduled-add dirs that
        // were actually in the staged set (not for ancestors pulled in
        // above). A single pass over entries keeps this linear:
        let dir_targets: HashSet<&str> = paths
            .iter()
            .map(String::as_str)
            .filter(|p| by_path.get(*p).copied().is_some_and(is_added_dir))
            .collect();
        if !dir_targets.is_empty() {
            for e in &self.entries {
                if e.status != 'A' {
                    continue;
                }
                let mut ancestor = e.path.as_str();
                let under_target = loop {
                    let Some((parent, _)) = ancestor.rsplit_once('/') else {
                        break false;
                    };
                    if dir_targets.contains(parent) {
                        break true;
                    }
                    ancestor = parent;
                };
                if under_target && !self.unstaged.contains(&e.path) && seen.insert(e.path.clone()) {
                    out.push(e.path.clone());
                }
            }
        }
        out.sort();
        out
    }

    /// Commit targets (scheduled-add ancestors/descendants expanded) plus
    /// their status chars, built from a single path→entry map. The commit
    /// confirmation message uses this instead of per-target linear scans.
    pub fn expanded_commit_targets(&self, paths: &[String]) -> Vec<(char, String)> {
        let by_path = self.entries_by_path();
        self.expand_commit_paths_with(paths, &by_path)
            .iter()
            .map(|p| {
                let status = by_path.get(p.as_str()).map(|e| e.status).unwrap_or(' ');
                (status, p.clone())
            })
            .collect()
    }

    /// Remove paths from the staged set; paths that are not staged are
    /// silently skipped. The staged-counts cache is invalidated only when
    /// something was actually removed.
    pub fn unstage_paths(&mut self, paths: &[String]) {
        let mut removed = false;
        for p in paths {
            removed |= self.staged.remove(p);
        }
        if removed {
            self.counts_dirty.set(true);
        }
    }

    pub fn staged_count(&self) -> usize {
        self.staged.len()
    }

    /// Read-only availability snapshot for which-key hint filtering.
    ///
    /// Predicates are conservative: they only report an action unavailable
    /// when it would clearly do nothing for the current selection/set.
    pub fn hint_state(&self) -> HintState {
        let mut state = HintState {
            has_items: !self.visible.is_empty(),
            has_staged: !self.staged.is_empty(),
            has_filter: !self.filter.is_empty(),
            has_stageable: self.entries.iter().any(stageable),
            ..HintState::default()
        };
        let Some(item) = self.visible.get(self.selection) else {
            return state;
        };
        state.has_selection = true;
        let mut revertable = false;
        match &item.kind {
            TreeItemKind::File { entry } => {
                state.selection_is_file = true;
                if let Some(e) = self.entries.get(*entry) {
                    state.selection_conflicted = e.is_conflicted();
                    state.selection_addable = matches!(e.status, '?' | 'A');
                    state.selection_versioned = e.status != '?';
                    revertable = e.status != '?';
                }
            }
            TreeItemKind::Dir { .. } => {
                state.selection_is_dir = true;
                let own = self.entry_for_path(&item.path);
                state.selection_conflicted = own.is_some_and(|e| e.is_conflicted());
                state.selection_versioned = !own.is_some_and(|e| e.status == '?');
                let prefix = format!("{}/", item.path);
                state.selection_addable = own.is_some_and(|e| matches!(e.status, '?' | 'A'))
                    || self.entries.iter().any(|e| {
                        !e.is_dir && e.path.starts_with(&prefix) && matches!(e.status, '?' | 'A')
                    });
                revertable = own.is_some_and(|e| e.status != '?')
                    || self
                        .entries
                        .iter()
                        .any(|e| !e.is_dir && e.path.starts_with(&prefix) && e.status != '?');
            }
        }
        state.has_revert_target = if self.staged.is_empty() {
            revertable
        } else {
            self.entries
                .iter()
                .any(|e| self.staged.contains(&e.path) && e.status != '?')
        };
        state
    }

    /// All changed files as (status char, path), sorted by path.
    pub fn changed_files(&self) -> Vec<(char, String)> {
        let mut v: Vec<(char, String)> = self
            .entries
            .iter()
            .filter(|e| !e.is_dir)
            .map(|e| (e.status, e.path.clone()))
            .collect();
        v.sort_by(|a, b| a.1.cmp(&b.1));
        v
    }

    /// Status char of a path, ' ' when the path has no status entry.
    pub fn status_char(&self, path: &str) -> char {
        self.entry_for_path(path).map(|e| e.status).unwrap_or(' ')
    }

    /// Staged files as (status char, path), sorted by path.
    pub fn staged_files(&self) -> Vec<(char, String)> {
        let mut v: Vec<(char, String)> = self
            .staged
            .iter()
            .map(|p| {
                let s = self.entry_for_path(p).map(|e| e.status).unwrap_or('?');
                (s, p.clone())
            })
            .collect();
        v.sort_by(|a, b| a.1.cmp(&b.1));
        v
    }

    pub fn set_focused(&mut self, focused: bool) {
        self.focused = focused;
    }

    // ----- internals -----

    /// Paths affected by acting on a directory: the directory's own status
    /// entry (if any) plus all descendant file entries. The dir's own entry
    /// matters for unversioned dirs (`? newdir` has no children in
    /// `svn status` output) and dirs with property-only changes.
    fn files_under(&self, dir_path: &str) -> Vec<String> {
        // `svn add <unversioned dir>` is already recursive; passing the
        // children listed in the expanded tree as well would make the same
        // command add the dir and then reject the now-versioned children
        // (E200009 "already under version control"). Selecting a child
        // explicitly still adds just that file: `svn add --parents`
        // schedules the missing ancestors.
        if self.is_unversioned_dir(dir_path) {
            return vec![dir_path.to_string()];
        }
        let prefix = format!("{dir_path}/");
        self.entries
            .iter()
            .filter(|e| e.path == dir_path || (!e.is_dir && e.path.starts_with(&prefix)))
            .map(|e| e.path.clone())
            .collect()
    }

    fn rebuild_visible(&mut self) {
        let prev = self.selection_path();
        let visible = if self.flat {
            self.flat_items()
        } else if self.filter.is_empty() {
            let nodes = build_tree(&self.entries);
            let mut visible = Vec::new();
            flatten(&nodes, &self.expanded, 0, &mut visible);
            visible
        } else {
            let f = self.filter.to_lowercase();
            self.entries
                .iter()
                .enumerate()
                .filter(|(_, e)| !e.is_dir && e.path.to_lowercase().contains(&f))
                .map(|(i, e)| TreeItem {
                    depth: 0,
                    path: e.path.clone(),
                    name: e.path.clone(),
                    kind: TreeItemKind::File { entry: i },
                })
                .collect()
        };
        self.visible = visible;
        self.selection = self
            .visible
            .iter()
            .position(|t| Some(t.path.as_str()) == prev.as_deref())
            .unwrap_or(0);
        if self.selection >= self.visible.len() && !self.visible.is_empty() {
            self.selection = self.visible.len() - 1;
        }
    }

    /// Flat view rows: M/A/D files only, sorted by path (a directory-major
    /// order), with compact display names (see `status_flat`). An active
    /// filter narrows the list like it does in the tree. Directory entries
    /// are excluded even when `is_dir` is false (`svn rm dir` leaves the
    /// dir entry without an on-disk dir); they stay visible through their
    /// children.
    fn flat_items(&self) -> Vec<TreeItem> {
        let filter = self.filter.to_lowercase();
        let dirs = self.dir_prefixes();
        let mut rows: Vec<(usize, &str)> = self
            .entries
            .iter()
            .enumerate()
            .filter(|(_, e)| {
                status_flat::is_flat_candidate(
                    display_status(e),
                    e.is_dir || dirs.contains(e.path.as_str()),
                )
            })
            .filter(|(_, e)| filter.is_empty() || e.path.to_lowercase().contains(&filter))
            .map(|(i, e)| (i, e.path.as_str()))
            .collect();
        rows.sort_by(|a, b| a.1.cmp(b.1));
        status_flat::display_names(rows.iter().map(|(_, p)| *p))
            .into_iter()
            .zip(rows)
            .map(|(name, (entry, path))| TreeItem {
                depth: 0,
                path: path.to_string(),
                name,
                kind: TreeItemKind::File { entry },
            })
            .collect()
    }

    /// Paths that are ancestors of other entries, i.e. directories that
    /// exist in the status list even when `is_dir` is false (a deleted dir
    /// is gone from disk but still owns its deleted children).
    fn dir_prefixes(&self) -> HashSet<&str> {
        let mut dirs: HashSet<&str> = HashSet::new();
        for e in &self.entries {
            let mut path = e.path.as_str();
            while let Some((parent, _)) = path.rsplit_once('/') {
                dirs.insert(parent);
                path = parent;
            }
        }
        dirs
    }

    fn move_selection(&mut self, delta: isize) {
        let len = self.visible.len();
        if len == 0 {
            return;
        }
        self.selection = ui::clamp_index((self.selection as isize + delta).max(0) as usize, len);
    }

    fn collapse_or_expand(&mut self, expand: bool) {
        let Some(item) = self.visible.get(self.selection) else {
            return;
        };
        if !matches!(item.kind, TreeItemKind::Dir { .. }) {
            return;
        }
        let path = item.path.clone();
        if expand {
            self.expanded.insert(path.clone());
            // `svn status` reports an unversioned dir as a single line and
            // never lists its children: read them from disk so a single
            // file inside can be selected and staged on its own.
            self.synthesize_dir(&path);
        } else {
            self.expanded.remove(&path);
        }
        self.rebuild_visible();
    }

    /// Materialize the direct children of an expanded unversioned dir.
    /// No-op for versioned dirs (their children come from `svn status`).
    fn synthesize_dir(&mut self, dir_path: &str) {
        if self.root.as_os_str().is_empty() || !self.is_unversioned_dir(dir_path) {
            return;
        }
        let seen: HashSet<String> = self.entries.iter().map(|e| e.path.clone()).collect();
        let before = self.entries.len();
        self.entries.extend(
            self.read_dir_entries(dir_path)
                .into_iter()
                .filter(|c| !seen.contains(&c.path)),
        );
        if self.entries.len() != before {
            self.counts_dirty.set(true);
        }
    }

    /// Re-materialize every expanded unversioned dir (nested ones too)
    /// after a status refresh replaced `entries`.
    fn synthesize_expanded(&mut self) {
        if self.root.as_os_str().is_empty() || self.expanded.is_empty() {
            return;
        }
        let mut unversioned_dirs: HashSet<String> = self
            .entries
            .iter()
            .filter(|e| e.is_dir && e.status == '?')
            .map(|e| e.path.clone())
            .collect();
        if unversioned_dirs.is_empty() {
            return;
        }
        let mut seen: HashSet<String> = self.entries.iter().map(|e| e.path.clone()).collect();
        let mut todo: Vec<String> = unversioned_dirs
            .intersection(&self.expanded)
            .cloned()
            .collect();
        while let Some(dir) = todo.pop() {
            for child in self.read_dir_entries(&dir) {
                if !seen.insert(child.path.clone()) {
                    continue;
                }
                if child.is_dir {
                    unversioned_dirs.insert(child.path.clone());
                    if self.expanded.contains(&child.path) {
                        todo.push(child.path.clone());
                    }
                }
                self.entries.push(child);
            }
        }
    }

    fn is_unversioned_dir(&self, path: &str) -> bool {
        self.entries
            .iter()
            .any(|e| e.path == path && e.is_dir && e.status == '?')
    }

    /// `svn add <dir>` recurses, so a batch that also names the dir's
    /// children is rejected wholesale (E200009 "already under version
    /// control"). Drop the children covered by an unversioned dir target
    /// in the same batch; they are added along with the dir anyway. Called
    /// by the app when it turns a staged batch into `svn add` targets, so
    /// the commit-set rollback still sees the full path list.
    ///
    /// O(paths × depth): StageAll on 100k files must not turn into an
    /// entry scan per path.
    pub fn collapse_add_targets(&self, paths: &[String]) -> Vec<String> {
        if paths.len() < 2 {
            return paths.to_vec();
        }
        let unversioned_dirs: HashSet<&str> = self
            .entries
            .iter()
            .filter(|e| e.is_dir && e.status == '?')
            .map(|e| e.path.as_str())
            .collect();
        if unversioned_dirs.is_empty() {
            return paths.to_vec();
        }
        // only ancestors that are themselves targets cover a path: svn
        // recurses into the dirs it was given, not into arbitrary parents
        let batch: HashSet<&str> = paths.iter().map(String::as_str).collect();
        paths
            .iter()
            .filter(|p| {
                let mut cur = p.as_str();
                while let Some((parent, _)) = cur.rsplit_once('/') {
                    if unversioned_dirs.contains(parent) && batch.contains(parent) {
                        return false;
                    }
                    cur = parent;
                }
                true
            })
            .cloned()
            .collect()
    }

    /// Direct children of `dir_path` on disk, as unversioned entries.
    ///
    /// `.svn` metadata dirs are skipped (they are never part of the
    /// versioned tree), symlinks are treated as files like svn does,
    /// non-UTF-8 names are skipped (all paths here are UTF-8), and the
    /// active `.svnignore` rules still hide matching children.
    fn read_dir_entries(&self, dir_path: &str) -> Vec<StatusEntry> {
        let Ok(children) = std::fs::read_dir(self.root.join(dir_path)) else {
            return Vec::new();
        };
        let mut out = Vec::new();
        for child in children.flatten() {
            let Some(name) = child.file_name().to_str().map(str::to_string) else {
                continue;
            };
            if name == ".svn" {
                continue;
            }
            let is_dir = child.file_type().map(|t| t.is_dir()).unwrap_or(false);
            let path = format!("{dir_path}/{name}");
            if self
                .ignore
                .as_ref()
                .is_some_and(|f| f.is_ignored(&path, is_dir))
            {
                continue;
            }
            out.push(StatusEntry {
                status: '?',
                props_status: ' ',
                tree_conflict: ' ',
                path,
                is_dir,
                ..Default::default()
            });
        }
        out
    }

    // ----- event handling -----

    fn event(&mut self, ev: &Event) -> Result<EventState, String> {
        let Event::Key(k) = ev else {
            return Ok(EventState::not_consumed());
        };

        if key_match(k, KeyAction::MoveUp) {
            self.move_selection(-1);
        } else if key_match(k, KeyAction::MoveDown) {
            self.move_selection(1);
        } else if key_match(k, KeyAction::PageUp) {
            self.move_selection(-20);
        } else if key_match(k, KeyAction::PageDown) {
            self.move_selection(20);
        } else if key_match(k, KeyAction::Home) {
            self.selection = 0;
        } else if key_match(k, KeyAction::End) {
            self.selection = self.visible.len().saturating_sub(1);
        } else if key_match(k, KeyAction::MoveLeft) {
            self.collapse_or_expand(false);
        } else if key_match(k, KeyAction::MoveRight) {
            self.collapse_or_expand(true);
        } else if key_match(k, KeyAction::Enter) {
            if let Some(item) = self.visible.get(self.selection) {
                match item.kind {
                    TreeItemKind::Dir { .. } => {
                        self.collapse_or_expand(true);
                    }
                    TreeItemKind::File { .. } => {
                        self.ctx.queue.push(InternalEvent::RequestFileDiff);
                    }
                }
            }
        } else if key_match(k, KeyAction::ToggleStage) {
            let (added, _) = self.toggle_stage_at_selection();
            if !added.is_empty() {
                let by_path = self.entries_by_path();
                let needs_add: Vec<String> = added
                    .iter()
                    .filter(|p| by_path.get(p.as_str()).is_some_and(|e| e.status == '?'))
                    .cloned()
                    .collect();
                if !needs_add.is_empty() {
                    self.ctx.queue.push(InternalEvent::AddFiles(needs_add));
                }
                // Missing paths must be scheduled for deletion before they
                // can be committed: `svn commit` silently skips a missing
                // target, so without `svn rm` the deletion would never be
                // recorded. A failed remove rolls the paths back out of
                // the commit set (same contract as AddFiles).
                let needs_remove: Vec<String> = added
                    .iter()
                    .filter(|p| by_path.get(p.as_str()).is_some_and(|e| e.status == '!'))
                    .cloned()
                    .collect();
                if !needs_remove.is_empty() {
                    self.ctx
                        .queue
                        .push(InternalEvent::RemoveFiles(needs_remove));
                }
            }
        } else if key_match(k, KeyAction::StageAll) {
            // One pass over the entries: no per-path lookups, and files svn
            // cannot commit (obstructed/conflicted) are skipped so the
            // next commit does not fail wholesale. Missing entries are
            // staged and scheduled for deletion (dirs too — without the
            // dir target its deletion would stay uncommittable, and `svn
            // rm` on a missing dir schedules its whole subtree anyway).
            let mut all = Vec::new();
            let mut needs_add = Vec::new();
            let mut needs_remove = Vec::new();
            let mut skipped = 0usize;
            for e in &self.entries {
                if !stageable(e) {
                    skipped += 1;
                    continue;
                }
                // Directories have their own status entries too (unversioned
                // new dirs, prop-only changes, scheduled adds/deletes). They
                // must be staged as well: in particular `? newdir` has no
                // child entries yet, so skipping it would silently omit the
                // whole new tree from "stage all".
                if e.status == '?' {
                    needs_add.push(e.path.clone());
                } else if e.status == '!' {
                    needs_remove.push(e.path.clone());
                }
                all.push(e.path.clone());
            }
            self.set_staged(&all);
            if !needs_add.is_empty() {
                self.ctx.queue.push(InternalEvent::AddFiles(needs_add));
            }
            if !needs_remove.is_empty() {
                self.ctx
                    .queue
                    .push(InternalEvent::RemoveFiles(needs_remove));
            }
            if skipped > 0 {
                self.ctx.queue.push(InternalEvent::ShowInfoMsg(format!(
                    "Skipped {skipped} obstructed/conflicted file(s)"
                )));
            }
        } else if key_match(k, KeyAction::UnstageAll) {
            self.clear_staged();
        } else if key_match(k, KeyAction::AddFiles) {
            let paths = self.paths_at_selection();
            if !paths.is_empty() {
                let by_path = self.entries_by_path();
                let unversioned: Vec<String> = paths
                    .iter()
                    .filter(|p| by_path.get(p.as_str()).is_none_or(|e| e.status == '?'))
                    .cloned()
                    .collect();
                if !unversioned.is_empty() {
                    self.ctx.queue.push(InternalEvent::AddFiles(unversioned));
                } else {
                    // `a` is a toggle: with nothing left to add, scheduled
                    // adds ('A') are undone. SVN has no un-add — the only
                    // way is `svn revert`, which just drops the schedule
                    // (a plain new file stays on disk). Confirm it first:
                    // a path added as a copy loses the copy on revert.
                    let added: Vec<String> = paths
                        .iter()
                        .filter(|p| by_path.get(p.as_str()).is_some_and(|e| e.status == 'A'))
                        .cloned()
                        .collect();
                    if !added.is_empty() {
                        self.ctx
                            .queue
                            .push(InternalEvent::Confirm(ConfirmAction::Revert(added)));
                    }
                }
            }
        } else if key_match(k, KeyAction::RevertFiles) {
            let by_path = self.entries_by_path();
            // With a non-empty commit set the revert covers every staged
            // path (the multi-selection); without one it targets only the
            // item under the cursor.
            let candidates = if self.staged.is_empty() {
                self.paths_at_selection()
            } else {
                let mut all: Vec<String> = self.staged.iter().cloned().collect();
                all.sort();
                all
            };
            let paths: Vec<String> = candidates
                .into_iter()
                .filter(|p| by_path.get(p.as_str()).is_some_and(|e| e.status != '?'))
                .collect();
            if !paths.is_empty() {
                self.ctx
                    .queue
                    .push(InternalEvent::Confirm(ConfirmAction::Revert(paths)));
            } else {
                self.ctx.queue.push(InternalEvent::ShowInfoMsg(
                    "No versioned files to revert".to_string(),
                ));
            }
        } else if key_match(k, KeyAction::ShowConflictDetails) {
            // Directories can carry tree conflicts too, but they have no
            // `selection_entry` (only files do). Look the selected path up
            // in the entry list instead.
            let entry = self.selection_path().and_then(|p| self.entry_for_path(&p));
            if let Some(e) = entry
                && e.is_conflicted()
            {
                self.ctx
                    .queue
                    .push(InternalEvent::ShowConflictDetails(e.path.clone()));
            }
        } else if key_match(k, KeyAction::Commit) {
            self.ctx.queue.push(InternalEvent::OpenCommit);
        } else if key_match(k, KeyAction::UpdateWc) {
            self.ctx.queue.push(InternalEvent::RequestUpdatePreview);
        } else if key_match(k, KeyAction::SwitchBranch) {
            self.ctx.queue.push(InternalEvent::OpenSwitch);
        } else if key_match(k, KeyAction::Filter) {
            self.ctx.queue.push(InternalEvent::OpenStatusFilter);
        } else if key_match(k, KeyAction::ToggleFlatView) {
            self.flat = !self.flat;
            self.rebuild_visible();
        } else if key_match(k, KeyAction::Escape) {
            // with an active filter Esc clears it; without one Esc is left
            // unconsumed for the caller (e.g. commit pane focus return)
            if self.filter.is_empty() {
                return Ok(EventState::not_consumed());
            }
            self.set_filter(String::new());
        } else if key_match(k, KeyAction::DiffFull) {
            if self.selection_entry().is_some() {
                self.ctx.queue.push(InternalEvent::RequestFileDiff);
            }
        } else if key_match(k, KeyAction::Blame) {
            if let Some(e) = self.selection_entry()
                && !e.is_dir
            {
                self.ctx
                    .queue
                    .push(InternalEvent::RequestBlame(e.path.clone()));
            }
        } else if key_match(k, KeyAction::FileHistory) {
            // Files and directories both have history (`svn log -- path`).
            if self.selection_path().is_some() {
                self.ctx.queue.push(InternalEvent::RequestFileHistory);
            }
        } else if key_match(k, KeyAction::Refresh) {
            self.ctx.queue.push(InternalEvent::RefreshStatus);
        } else if key_match(k, KeyAction::Help) {
            self.ctx.queue.push(InternalEvent::OpenHelp);
        } else if key_match(k, KeyAction::SwitchTabLog) {
            self.ctx
                .queue
                .push(InternalEvent::SwitchTab(crate::queue::Tab::Log));
        } else if key_match(k, KeyAction::SwitchTabStatus) {
            self.ctx
                .queue
                .push(InternalEvent::SwitchTab(crate::queue::Tab::Status));
        } else {
            return Ok(EventState::not_consumed());
        }
        Ok(EventState::consumed())
    }

    fn entry_for_path(&self, path: &str) -> Option<&StatusEntry> {
        self.entries.iter().find(|e| e.path == path)
    }

    /// Path → entry index map, built once per event so handlers that touch
    /// many paths stay O(n) instead of doing a linear scan per path.
    fn entries_by_path(&self) -> HashMap<&str, &StatusEntry> {
        self.entries.iter().map(|e| (e.path.as_str(), e)).collect()
    }
}

/// Whether `path` sits below one of `dirs` (both use status paths).
fn under_unversioned_dir(path: &str, dirs: &HashSet<&str>) -> bool {
    let mut current = path;
    while let Some((parent, _)) = current.rsplit_once('/') {
        if dirs.contains(parent) {
            return true;
        }
        current = parent;
    }
    false
}

/// Whether an entry can be committed. Obstructed ('~') files make
/// `svn commit` fail wholesale and conflicted files must be resolved
/// first. Missing ('!') entries are committable once `svn rm` has
/// scheduled their deletion, which staging arranges (see ToggleStage).
fn stageable(e: &StatusEntry) -> bool {
    // switched-only / locked-only entries have no content or property
    // change; staging them would put a no-op path into the commit set.
    let has_change = e.status != ' ' || e.props_status != ' ' || e.tree_conflict == 'C';
    has_change && !matches!(e.status, '~') && !e.is_conflicted()
}

/// Status char shown for an entry: a tree conflict dominates, then the
/// text status, falling back to the props status so property-only changes
/// (and property conflicts) stay visible instead of rendering blank.
fn display_status(e: &StatusEntry) -> char {
    if e.tree_conflict == 'C' {
        'C'
    } else if e.status != ' ' {
        e.status
    } else if e.props_status != ' ' {
        e.props_status
    } else if e.switched != ' ' {
        // switched-only entries have no text/props status; they must still
        // be visible in the tree (a switched subtree otherwise disappears)
        e.switched
    } else if e.lock != ' ' {
        e.lock
    } else if e.locked != ' ' {
        e.locked
    } else if e.copied == '+' {
        '+'
    } else {
        ' '
    }
}

/// Extra markers for state that is not already the primary status char.
fn push_state_flags(
    spans: &mut Vec<Span<'static>>,
    code: char,
    switched: bool,
    locked: char,
    lock: char,
    copied: char,
    theme: &Theme,
) {
    if switched && code != 'S' {
        spans.push(Span::styled("S ", theme.dim));
    }
    if locked != ' ' && code != locked {
        spans.push(Span::styled(format!("{locked} "), theme.status_modified));
    }
    if lock != ' ' && code != lock {
        spans.push(Span::styled(format!("{lock} "), theme.status_modified));
    }
    if copied == '+' && code != '+' {
        spans.push(Span::styled("+ ", theme.dim));
    }
}

/// The commit-set marker rendered in front of a staged file/directory name.
///
/// Green is the palette's "safe" colour (added / success / commit set), so
/// the marker reads as "this will be committed" even without the row
/// background (which the selected row never shows).
fn staged_marker(theme: &Theme) -> Span<'static> {
    Span::styled("*", theme.status_added)
}

impl DrawableComponent for StatusTreeComponent {
    fn draw(&self, f: &mut Frame, area: Rect) -> Result<(), String> {
        let theme = &self.ctx.theme;
        let border = if self.focused {
            theme.border_focused
        } else {
            theme.border_unfocused
        };
        let mut title = TITLE.status.to_string();
        if self.flat {
            title.push_str("  [flat]");
        }
        if self.pending {
            title.push_str(&format!("  {}", strings::MSG.loading_suffix));
        } else if !self.filter.is_empty() {
            title.push_str(&format!("  filter: \"{}\"", self.filter));
        }
        if let Some(hidden) = self.svnignore_hidden {
            title.push_str(&format!("  [{hidden} {}]", strings::MSG.svnignore_hidden));
        }
        let block = Block::default()
            .borders(Borders::ALL)
            .border_style(Style::default().fg(border))
            .title(title);
        let inner = block.inner(area);
        f.render_widget(block, area);

        let view_height = inner.height as usize;

        // Precompute staged counts per directory (cached: only recomputed
        // when the staged set or the status entries change).
        let dir_counts = self.dir_staged_counts();

        let total = self.visible.len();
        // keep selection visible with minimal scrolling
        let scroll = ui::scroll_follow(self.selection, self.scroll.get(), total, view_height);
        self.scroll.set(scroll);

        if total > 0 {
            // Virtualized rendering: only build the visible window of lines,
            // so drawing a 100k-entry tree costs O(screen height), not O(n).
            let end = (scroll + view_height).min(total);
            let mut lines: Vec<Line> = Vec::with_capacity(end - scroll);
            let mut highlights: Vec<(usize, Style)> = Vec::new();
            // flat rows carry no indentation: the status char + space take
            // two columns, the rest is available to the compact path
            let name_budget = self.flat.then(|| inner.width.saturating_sub(2) as usize);
            for i in scroll..end {
                let item = &self.visible[i];
                let (line, staged_all) = self.item_line(item, &dir_counts, name_budget);
                if staged_all && i != self.selection {
                    highlights.push((i - scroll, Style::default().bg(theme.staged_bg)));
                }
                lines.push(line);
            }
            if self.selection >= scroll && self.selection < end {
                highlights.push((
                    self.selection - scroll,
                    Style::default()
                        .bg(theme.selection_bg)
                        .add_modifier(Modifier::BOLD),
                ));
            }
            ui::render_lines(f, inner, &lines, 0, &highlights);
        } else {
            let msg = if self.pending {
                strings::MSG.loading
            } else if self.flat {
                strings::MSG.empty_flat
            } else {
                strings::MSG.empty_status
            };
            f.render_widget(
                ratatui::widgets::Paragraph::new(Line::from(Span::styled(msg, theme.dim))),
                inner,
            );
        }
        Ok(())
    }

    fn event(&mut self, ev: &Event) -> Result<EventState, String> {
        self.event(ev)
    }
}

impl StatusTreeComponent {
    fn item_line(
        &self,
        item: &TreeItem,
        dir_counts: &std::collections::HashMap<String, DirCounts>,
        name_budget: Option<usize>,
    ) -> (Line<'static>, bool) {
        let theme = &self.ctx.theme;
        let mut spans: Vec<Span> = Vec::new();
        let indent = item.depth;
        spans.push(Span::raw("  ".repeat(indent)));

        match &item.kind {
            TreeItemKind::Dir { expanded } => {
                let info = dir_counts.get(&item.path).copied().unwrap_or_default();
                // A dir with its own status entry (unversioned, props-changed
                // or deleted) shows that entry's status char in the same
                // column and colors as file lines; dirs without one keep
                // the bare tree glyph.
                if let Some(st) = info.own_status {
                    spans.push(Span::styled(
                        st.code.to_string(),
                        theme.status_style(st.code),
                    ));
                    spans.push(Span::raw(" "));
                    if st.tree_conflict {
                        spans.push(Span::styled("C ", theme.status_conflicted));
                    }
                    push_state_flags(
                        &mut spans,
                        st.code,
                        st.switched,
                        st.locked,
                        st.lock,
                        st.copied,
                        theme,
                    );
                }
                let sym = if *expanded { "▼ " } else { "▶ " };
                spans.push(Span::styled(sym, theme.text.add_modifier(Modifier::BOLD)));
                let staged_all = info.total > 0 && info.staged == info.total;
                if staged_all {
                    spans.push(staged_marker(theme));
                }
                spans.push(Span::styled(
                    format!("{}/", item.name),
                    theme.text.add_modifier(Modifier::BOLD),
                ));
                (Line::from(spans), staged_all)
            }
            TreeItemKind::File { entry } => {
                let e = self.entries.get(*entry);
                if let Some(e) = e {
                    let code = display_status(e);
                    spans.push(Span::styled(code.to_string(), theme.status_style(code)));
                    spans.push(Span::raw(" "));
                    if e.tree_conflict == 'C' {
                        spans.push(Span::styled("C ", theme.status_conflicted));
                    }
                    push_state_flags(
                        &mut spans,
                        code,
                        e.switched != ' ',
                        e.locked,
                        e.lock,
                        e.copied,
                        theme,
                    );
                } else {
                    spans.push(Span::raw("  "));
                }
                let staged = self.staged.contains(&item.path);
                if staged {
                    spans.push(staged_marker(theme));
                }
                // the marker takes a column of its own: in the flat view
                // the compact path is elided one column earlier so a
                // staged row never overflows the pane
                let name = match name_budget {
                    Some(budget) => status_flat::elide_middle(
                        &item.name,
                        budget.saturating_sub(usize::from(staged)),
                    ),
                    None => item.name.clone(),
                };
                let style = if staged {
                    Style::default().add_modifier(Modifier::BOLD)
                } else {
                    Style::default()
                };
                spans.push(Span::styled(name, style));
                (Line::from(spans), staged)
            }
        }
    }

    fn dir_staged_counts(
        &self,
    ) -> std::cell::Ref<'_, std::collections::HashMap<String, DirCounts>> {
        if self.counts_dirty.replace(false) {
            // Directory paths: every ancestor prefix of an entry path, plus
            // entries svn reports as directories. A deleted dir is gone
            // from disk (is_dir=false) but still owns its deleted children,
            // so the prefix walk is what catches it.
            let mut dir_paths: HashSet<String> = HashSet::new();
            for e in &self.entries {
                if e.is_dir {
                    dir_paths.insert(e.path.clone());
                }
                let mut prefix = String::new();
                for part in e.path.split('/') {
                    if !prefix.is_empty() {
                        prefix.push('/');
                    }
                    prefix.push_str(part);
                    if prefix == e.path {
                        break;
                    }
                    dir_paths.insert(prefix.clone());
                }
            }
            let mut counts: std::collections::HashMap<String, DirCounts> =
                std::collections::HashMap::new();
            for e in &self.entries {
                if dir_paths.contains(e.path.as_str()) {
                    // The dir's own status entry (unversioned dir, props
                    // change, deletion): counts toward the dir itself so
                    // staging e.g. `? newdir` shows the staged marker.
                    let c = counts.entry(e.path.clone()).or_default();
                    c.total += 1;
                    if self.staged.contains(&e.path) {
                        c.staged += 1;
                    }
                    c.own_status = Some(OwnStatus {
                        code: display_status(e),
                        tree_conflict: e.tree_conflict == 'C',
                        switched: e.switched != ' ',
                        locked: e.locked,
                        lock: e.lock,
                        copied: e.copied,
                    });
                }
                if e.is_dir {
                    continue;
                }
                // walk ancestors
                let mut prefix = String::new();
                for part in e.path.split('/') {
                    if !prefix.is_empty() {
                        prefix.push('/');
                    }
                    prefix.push_str(part);
                    if prefix == e.path {
                        break;
                    }
                    let c = counts.entry(prefix.clone()).or_default();
                    c.total += 1;
                    if self.staged.contains(&e.path) {
                        c.staged += 1;
                    }
                }
            }
            *self.counts_cache.borrow_mut() = counts;
        }
        self.counts_cache.borrow()
    }
}

// ----- tree building (module level, testable) -----
//
// `build_tree` must scale to very large working copies (100k+ files). The
// implementation is O(n): nodes are created once in a HashMap keyed by path,
// then assembled into parent/child relationships by index, then sorted.

fn build_tree(entries: &[StatusEntry]) -> Vec<Node> {
    use std::collections::HashMap;

    // 1. create every node exactly once (files and intermediate dirs)
    let mut nodes: HashMap<String, Node> = HashMap::new();
    for (idx, e) in entries.iter().enumerate() {
        let mut cur = String::new();
        // split once per path; re-splitting inside the loop scanned the
        // whole path per component (O(depth^2) per path)
        let parts: Vec<&str> = e.path.split('/').collect();
        for (i, part) in parts.iter().enumerate() {
            if i > 0 {
                cur.push('/');
            }
            cur.push_str(part);
            let is_last = i + 1 == parts.len();
            let entry = if is_last { Some(idx) } else { None };
            let is_dir = !is_last || e.is_dir;
            match nodes.entry(cur.clone()) {
                std::collections::hash_map::Entry::Occupied(mut o) => {
                    if is_last {
                        let n = o.get_mut();
                        n.entry = entry;
                        n.is_dir = is_dir;
                    }
                }
                std::collections::hash_map::Entry::Vacant(v) => {
                    v.insert(Node {
                        name: part.to_string(),
                        path: cur.clone(),
                        is_dir,
                        entry,
                        children: Vec::new(),
                    });
                }
            }
        }
    }

    // 2. assemble children by path index
    let paths: Vec<String> = nodes.keys().cloned().collect();
    let index: HashMap<&str, usize> = paths
        .iter()
        .enumerate()
        .map(|(i, p)| (p.as_str(), i))
        .collect();
    let mut flat: Vec<Option<Node>> = paths.iter().map(|p| nodes.remove(p)).collect();
    let mut children_of: Vec<Vec<usize>> = vec![Vec::new(); flat.len()];
    let mut roots_idx: Vec<usize> = Vec::new();
    for (i, n) in flat.iter().enumerate() {
        let Some(n) = n else { continue };
        match n.path.rfind('/') {
            Some(pos) => match index.get(&n.path[..pos]) {
                Some(&pi) => children_of[pi].push(i),
                None => roots_idx.push(i),
            },
            None => roots_idx.push(i),
        }
    }

    fn collect(i: usize, flat: &mut [Option<Node>], children_of: &[Vec<usize>]) -> Option<Node> {
        // each node is taken exactly once (one parent prefix per path);
        // a repeat visit would mean corrupt assembly — skip the node
        // instead of panicking
        let mut node = flat[i].take()?;
        node.children = children_of[i]
            .iter()
            .filter_map(|&c| collect(c, flat, children_of))
            .collect();
        // A node with children is structurally a directory, even when the
        // disk probe said otherwise — after `svn rm dir` the dir is gone
        // from disk but status still lists it and its deleted children, and
        // only dir nodes are expandable (so their children stay reachable).
        node.is_dir = node.is_dir || !node.children.is_empty();
        Some(node)
    }

    let mut roots: Vec<Node> = roots_idx
        .iter()
        .filter_map(|&i| collect(i, &mut flat, &children_of))
        .collect();

    fn sort_nodes(nodes: &mut [Node]) {
        nodes.sort_by(|a, b| b.is_dir.cmp(&a.is_dir).then_with(|| a.name.cmp(&b.name)));
        for n in nodes.iter_mut() {
            sort_nodes(&mut n.children);
        }
    }
    sort_nodes(&mut roots);
    roots
}

fn flatten(nodes: &[Node], expanded: &HashSet<String>, depth: usize, out: &mut Vec<TreeItem>) {
    for node in nodes {
        let is_expanded = expanded.contains(&node.path);
        out.push(TreeItem {
            depth,
            path: node.path.clone(),
            name: node.name.clone(),
            kind: if node.is_dir {
                TreeItemKind::Dir {
                    expanded: is_expanded,
                }
            } else {
                TreeItemKind::File {
                    entry: node.entry.unwrap_or(0),
                }
            },
        });
        if node.is_dir && is_expanded {
            flatten(&node.children, expanded, depth + 1, out);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::svn::models::StatusEntry;
    use crate::ui::style::Theme;

    fn entry(status: char, path: &str, is_dir: bool) -> StatusEntry {
        StatusEntry {
            status,
            props_status: ' ',
            tree_conflict: ' ',
            path: path.to_string(),
            is_dir,
            ..Default::default()
        }
    }

    #[test]
    fn test_build_tree_and_flatten() {
        let entries = vec![
            entry('M', "Cargo.toml", false),
            entry('?', "newfile.txt", false),
            entry('M', "src/main.rs", false),
            entry('A', "src/lib/foo.rs", false),
        ];
        let nodes = build_tree(&entries);
        assert_eq!(nodes.len(), 3); // src, Cargo.toml, newfile.txt
        let src = nodes.iter().find(|n| n.name == "src").unwrap();
        assert!(src.is_dir);
        let mut expanded = HashSet::new();
        expanded.insert("src".to_string());
        let mut visible = Vec::new();
        flatten(&nodes, &expanded, 0, &mut visible);
        assert_eq!(visible.len(), 5);
        // dirs first
        assert_eq!(visible[0].name, "src");
        assert_eq!(visible[0].depth, 0);
        let main = visible.iter().find(|t| t.path == "src/main.rs").unwrap();
        assert_eq!(main.depth, 1);
        let lib = visible.iter().find(|t| t.path == "src/lib").unwrap();
        assert!(matches!(lib.kind, TreeItemKind::Dir { .. }));
        // collapsed: src children hidden
        let mut visible2 = Vec::new();
        flatten(&nodes, &HashSet::new(), 0, &mut visible2);
        assert_eq!(visible2.len(), 3);
    }

    #[test]
    fn test_stage_toggle() {
        let mut comp = StatusTreeComponent {
            ctx: Context {
                queue: crate::queue::Queue::new(),
                theme: Theme::default(),
            },
            entries: vec![entry('M', "a.txt", false)],
            visible: vec![TreeItem {
                depth: 0,
                path: "a.txt".to_string(),
                name: "a.txt".to_string(),
                kind: TreeItemKind::File { entry: 0 },
            }],
            expanded: HashSet::new(),
            selection: 0,
            scroll: std::cell::Cell::new(0),
            staged: HashSet::new(),
            unstaged: HashSet::new(),
            svnignore_hidden: None,
            filter: String::new(),
            flat: false,
            pending: false,
            focused: true,
            counts_cache: std::cell::RefCell::new(std::collections::HashMap::new()),
            counts_dirty: std::cell::Cell::new(true),
            root: PathBuf::new(),
            ignore: None,
        };
        let (added, removed) = comp.toggle_stage_at_selection();
        assert_eq!(added, vec!["a.txt"]);
        assert!(removed.is_empty());
        let (added, removed) = comp.toggle_stage_at_selection();
        assert!(added.is_empty());
        assert_eq!(removed, vec!["a.txt"]);
    }
}

#[cfg(test)]
mod interaction_tests {
    use super::*;
    use crate::queue::InternalEvent;
    use crate::test_support as ts;
    use crate::ui::style::Theme;
    use crossterm::event::KeyCode;

    fn entry(status: char, path: &str) -> StatusEntry {
        crate::svn::models::StatusEntry {
            status,
            props_status: ' ',
            tree_conflict: ' ',
            path: path.to_string(),
            is_dir: std::path::Path::new(path).is_dir(),
            ..Default::default()
        }
    }

    fn comp_with(entries: Vec<StatusEntry>) -> (StatusTreeComponent, crate::queue::Queue) {
        let q = crate::queue::Queue::new();
        let ctx = crate::components::Context {
            queue: q.clone(),
            theme: Theme::default(),
        };
        let mut c = StatusTreeComponent::new(&ctx);
        c.update(entries);
        (c, q)
    }

    fn key(code: crossterm::event::KeyCode) -> Event {
        Event::Key(crossterm::event::KeyEvent::new(
            code,
            crossterm::event::KeyModifiers::NONE,
        ))
    }

    #[test]
    fn revert_targets_all_staged_files() {
        let (mut c, q) = comp_with(vec![
            entry('M', "a.txt"),
            entry('M', "b.txt"),
            entry('?', "c.txt"),
        ]);
        // nothing staged: only the file under the cursor is reverted
        c.event(&key(KeyCode::Char('r'))).unwrap();
        match q.pop() {
            Some(InternalEvent::Confirm(ConfirmAction::Revert(paths))) => {
                assert_eq!(paths, vec!["a.txt".to_string()]);
            }
            other => panic!("unexpected: {other:?}"),
        }
        // with a commit set the revert covers all staged paths (sorted);
        // unversioned staged paths cannot be reverted and drop out
        c.set_staged(&["b.txt".into(), "a.txt".into(), "c.txt".into()]);
        c.event(&key(KeyCode::Char('r'))).unwrap();
        match q.pop() {
            Some(InternalEvent::Confirm(ConfirmAction::Revert(paths))) => {
                assert_eq!(paths, vec!["a.txt".to_string(), "b.txt".to_string()]);
            }
            other => panic!("unexpected: {other:?}"),
        }
    }

    #[test]
    fn changed_files_sorted_and_dirs_excluded() {
        let (c, _q) = comp_with(vec![
            entry('M', "z.txt"),
            dir_entry('?', "newdir"),
            entry('A', "a.txt"),
        ]);
        let files = c.changed_files();
        assert_eq!(
            files,
            vec![('A', "a.txt".to_string()), ('M', "z.txt".to_string())]
        );
    }

    #[test]
    fn staged_files_sorted_and_unknown_paths_backfilled() {
        let (mut c, _q) = comp_with(vec![entry('M', "b.txt")]);
        // staged paths without a status entry (e.g. staged before the first
        // refresh) fall back to '?'
        c.set_staged(&["b.txt".into(), "a.txt".into(), "gone.txt".into()]);
        let files = c.staged_files();
        assert_eq!(
            files,
            vec![
                ('?', "a.txt".to_string()),
                ('M', "b.txt".to_string()),
                ('?', "gone.txt".to_string()),
            ]
        );
    }

    #[test]
    fn status_char_with_and_without_entry() {
        let (c, _q) = comp_with(vec![entry('M', "m.txt"), entry('?', "u.txt")]);
        assert_eq!(c.status_char("m.txt"), 'M');
        assert_eq!(c.status_char("u.txt"), '?');
        // no entry: a blank, distinct from unversioned '?'
        assert_eq!(c.status_char("absent.txt"), ' ');
    }

    #[test]
    fn navigation_moves_selection() {
        let (mut c, _q) = comp_with(vec![entry('M', "a.txt"), entry('?', "b.txt")]);
        // files sorted: a.txt, b.txt
        assert_eq!(c.selection_path().as_deref(), Some("a.txt"));
        assert!(c.event(&key(KeyCode::Char('j'))).unwrap().consumed);
        assert_eq!(c.selection_path().as_deref(), Some("b.txt"));
        c.event(&key(KeyCode::Char('j'))).unwrap(); // clamp at end
        assert_eq!(c.selection_path().as_deref(), Some("b.txt"));
        c.event(&key(KeyCode::Char('k'))).unwrap();
        assert_eq!(c.selection_path().as_deref(), Some("a.txt"));
        c.event(&key(KeyCode::End)).unwrap();
        assert_eq!(c.selection_path().as_deref(), Some("b.txt"));
        c.event(&key(KeyCode::Home)).unwrap();
        assert_eq!(c.selection_path().as_deref(), Some("a.txt"));
        // arrow keys work too
        c.event(&key(KeyCode::Down)).unwrap();
        assert_eq!(c.selection_path().as_deref(), Some("b.txt"));
        // unknown keys are not consumed
        assert!(!c.event(&key(KeyCode::Char('q'))).unwrap().consumed);
    }

    #[test]
    fn expand_collapse_dir() {
        let (mut c, _q) = comp_with(vec![entry('M', "src/main.rs"), entry('M', "a.txt")]);
        // dirs first: src, then a.txt
        assert_eq!(c.selection_path().as_deref(), Some("src"));
        // expand with l / right arrow
        c.event(&key(KeyCode::Char('l'))).unwrap();
        assert_eq!(c.visible.len(), 3);
        assert!(matches!(
            c.visible[0].kind,
            TreeItemKind::Dir { expanded: true }
        ));
        c.event(&key(KeyCode::Right)).unwrap(); // no-op on expanded
        // collapse with h
        c.event(&key(KeyCode::Char('h'))).unwrap();
        assert_eq!(c.visible.len(), 2);
        assert!(matches!(
            c.visible[0].kind,
            TreeItemKind::Dir { expanded: false }
        ));
        // expand with Enter
        c.event(&key(KeyCode::Enter)).unwrap();
        assert_eq!(c.visible.len(), 3);
        // Enter on a file requests a fullscreen diff
        c.event(&key(KeyCode::Char('j'))).unwrap(); // src/main.rs
        c.event(&key(KeyCode::Char('j'))).unwrap(); // a.txt
        c.event(&key(KeyCode::Enter)).unwrap();
    }

    #[test]
    fn staging_toggles_and_requests_add() {
        let (mut c, q) = comp_with(vec![entry('M', "a.txt"), entry('?', "b.txt")]);
        // stage a.txt (modified): no svn add needed
        c.event(&key(KeyCode::Char(' '))).unwrap();
        assert!(c.staged.contains("a.txt"));
        assert!(q.pop().is_none());
        // stage b.txt (unversioned): pushes AddFiles
        c.event(&key(KeyCode::Char('j'))).unwrap();
        c.event(&key(KeyCode::Char(' '))).unwrap();
        assert!(c.staged.contains("b.txt"));
        match q.pop() {
            Some(InternalEvent::AddFiles(paths)) => assert_eq!(paths, vec!["b.txt"]),
            other => panic!("expected AddFiles, got {other:?}"),
        }
        // unstage
        c.event(&key(KeyCode::Char(' '))).unwrap();
        assert!(!c.staged.contains("b.txt"));
    }

    #[test]
    fn dir_staging_stages_descendants() {
        let (mut c, _q) = comp_with(vec![entry('M', "src/main.rs"), entry('M', "src/lib.rs")]);
        assert_eq!(c.selection_path().as_deref(), Some("src"));
        c.event(&key(KeyCode::Char(' '))).unwrap();
        assert!(c.staged.contains("src/main.rs"));
        assert!(c.staged.contains("src/lib.rs"));
        assert_eq!(c.staged_count(), 2);
        // toggle off removes both
        c.event(&key(KeyCode::Char(' '))).unwrap();
        assert!(c.staged.is_empty());
    }

    #[test]
    fn add_key_undoes_scheduled_add() {
        // `a` on an 'A' path toggles back: SVN has no un-add, so it queues
        // the (confirmed) revert that un-schedules it.
        let (mut c, q) = comp_with(vec![entry('A', "new.txt")]);
        c.event(&key(KeyCode::Char('a'))).unwrap();
        assert!(matches!(
            q.pop(),
            Some(InternalEvent::Confirm(ConfirmAction::Revert(p)))
                if p == vec!["new.txt"]
        ));
        // nothing to add and nothing scheduled: still a no-op
        let (mut c2, q2) = comp_with(vec![entry('M', "m.txt")]);
        c2.event(&key(KeyCode::Char('a'))).unwrap();
        assert!(q2.pop().is_none());
    }

    #[test]
    fn add_key_undoes_a_scheduled_added_dir_with_its_children() {
        let (mut c, q) = comp_with(vec![
            dir_entry('A', "newdir"),
            entry('A', "newdir/a.txt"),
            entry('A', "newdir/sub/b.txt"),
        ]);
        assert_eq!(c.selection_path().as_deref(), Some("newdir"));
        c.event(&key(KeyCode::Char('a'))).unwrap();
        match q.pop() {
            Some(InternalEvent::Confirm(ConfirmAction::Revert(paths))) => {
                assert_eq!(
                    paths,
                    vec![
                        "newdir".to_string(),
                        "newdir/a.txt".to_string(),
                        "newdir/sub/b.txt".to_string()
                    ]
                );
            }
            other => panic!("unexpected: {other:?}"),
        }
    }

    #[test]
    fn add_and_revert_keys() {
        let (mut c, q) = comp_with(vec![entry('?', "b.txt")]);
        // 'a' adds unversioned files
        c.event(&key(KeyCode::Char('a'))).unwrap();
        assert!(matches!(q.pop(), Some(InternalEvent::AddFiles(p)) if p == vec!["b.txt"]));
        // 'r' on unversioned → info message (no revert confirm)
        c.event(&key(KeyCode::Char('r'))).unwrap();
        assert!(matches!(q.pop(), Some(InternalEvent::ShowInfoMsg(_))));
        // 'r' on modified → confirm popup
        let (mut c2, q2) = comp_with(vec![entry('M', "m.txt")]);
        c2.event(&key(KeyCode::Char('r'))).unwrap();
        assert!(matches!(
            q2.pop(),
            Some(InternalEvent::Confirm(crate::queue::ConfirmAction::Revert(p)))
                if p == vec!["m.txt"]
        ));
    }

    #[test]
    fn commit_update_conflict_details_keys() {
        let (mut c, q) = comp_with(vec![entry('C', "c.txt")]);
        c.event(&key(KeyCode::Char('c'))).unwrap();
        assert!(matches!(q.pop(), Some(InternalEvent::OpenCommit)));
        c.event(&key(KeyCode::Char('u'))).unwrap();
        assert!(matches!(q.pop(), Some(InternalEvent::RequestUpdatePreview)));
        c.event(&key(KeyCode::Char('x'))).unwrap();
        assert!(matches!(
            q.pop(),
            Some(InternalEvent::ShowConflictDetails(p)) if p == "c.txt"
        ));
        // 'x' on non-conflicted file is a no-op
        let (mut c2, q2) = comp_with(vec![entry('M', "m.txt")]);
        c2.event(&key(KeyCode::Char('x'))).unwrap();
        assert!(q2.pop().is_none());
        // 's' opens the branch picker (no selection needed)
        c2.event(&key(KeyCode::Char('s'))).unwrap();
        assert!(matches!(q2.pop(), Some(InternalEvent::OpenSwitch)));
        // 'C' is the app-level cleanup key: the tree must leave it alone
        // so `App::handle_input` sees it
        c2.event(&key(KeyCode::Char('C'))).unwrap();
        assert!(q2.pop().is_none(), "cleanup is an app-level key");
        // Ctrl+s is not the switch key
        c2.event(&crossterm::event::Event::Key(
            crossterm::event::KeyEvent::new(
                KeyCode::Char('s'),
                crossterm::event::KeyModifiers::CONTROL,
            ),
        ))
        .unwrap();
        assert!(q2.pop().is_none());
        // Directories can carry tree conflicts too; they have no
        // selection_entry(), but must still show their conflict details.
        let (mut c3, q3) = comp_with(vec![dir_entry('C', "conflict-dir")]);
        c3.event(&key(KeyCode::Char('x'))).unwrap();
        assert!(matches!(
            q3.pop(),
            Some(InternalEvent::ShowConflictDetails(p)) if p == "conflict-dir"
        ));
    }

    #[test]
    fn switched_and_locked_only_entries_are_visible() {
        // A switched dir has no text/props status; it used to be dropped by
        // the parser. It must render with an `S` marker.
        let mut switched = entry(' ', "switched");
        switched.switched = 'S';
        switched.is_dir = true;
        // Neither state is a content change: don't let it enter the commit set.
        assert!(!stageable(&switched));
        let (c, _q) = comp_with(vec![switched]);
        let t = ts::render(60, 8, |f| {
            c.draw(f, Rect::new(0, 0, 60, 8)).unwrap();
        });
        assert!(row_line(&t, 1).starts_with("S "), "{}", row_line(&t, 1));
        assert!(row_line(&t, 1).contains("switched/"), "{}", row_line(&t, 1));

        // A locked-but-unmodified file likewise only has column 6 set.
        let mut locked = entry(' ', "a.txt");
        locked.lock = 'K';
        assert!(!stageable(&locked));
        let (c2, _q2) = comp_with(vec![locked]);
        let t2 = ts::render(60, 8, |f| {
            c2.draw(f, Rect::new(0, 0, 60, 8)).unwrap();
        });
        assert!(row_line(&t2, 1).starts_with("K "), "{}", row_line(&t2, 1));
    }

    #[test]
    fn stage_all_and_unstage_all_keys() {
        let (mut c, q) = comp_with(vec![
            entry('M', "a.txt"),
            entry('?', "new.txt"),
            entry('M', "dir/b.txt"),
            dir_entry('?', "newdir"),
        ]);
        // A stages everything, including unversioned directories
        c.event(&key(KeyCode::Char('A'))).unwrap();
        assert_eq!(c.staged_count(), 4);
        assert!(c.staged.contains("newdir"));
        assert!(matches!(
            q.pop(),
            Some(InternalEvent::AddFiles(paths))
                if paths == vec!["new.txt".to_string(), "newdir".to_string()]
        ));
        // U clears the commit set
        c.event(&key(KeyCode::Char('U'))).unwrap();
        assert_eq!(c.staged_count(), 0);
        assert!(q.pop().is_none());
    }

    #[test]
    fn filter_via_set_filter_and_slash_opens_popup() {
        let (mut c, q) = comp_with(vec![entry('M', "alpha.txt"), entry('?', "beta.txt")]);
        // '/' asks the app to open the filter popup
        c.event(&key(KeyCode::Char('/'))).unwrap();
        assert!(matches!(q.pop(), Some(InternalEvent::OpenStatusFilter)));
        assert!(c.filter().is_empty());
        // set_filter filters by path substring (case-insensitive)
        c.set_filter("AL".to_string());
        assert_eq!(c.visible.len(), 1);
        assert_eq!(c.visible[0].path, "alpha.txt");
        // narrowing further keeps only matches
        c.set_filter("alpha".to_string());
        assert_eq!(c.visible.len(), 1);
        // clearing restores the full list
        c.set_filter(String::new());
        assert_eq!(c.visible.len(), 2);
    }

    #[test]
    fn flat_view_toggle_shows_mad_files_sorted_and_compact() {
        let (mut c, _q) = comp_with(vec![
            entry('?', "untracked.txt"),
            entry('M', "src/app/main.rs"),
            entry('A', "src/lib/new.rs"),
            entry('D', "docs/old.md"),
            entry('D', "gone"),
            entry('D', "gone/leaf.txt"),
            entry('C', "conflict.txt"),
            entry('!', "missing.txt"),
            entry('R', "replaced.txt"),
            dir_entry('?', "newdir"),
        ]);
        // tree mode first: directories are there
        assert!(!c.is_flat());
        assert!(
            c.visible
                .iter()
                .any(|t| matches!(t.kind, TreeItemKind::Dir { .. }))
        );
        // 'f' switches to the flat list and consumes the key
        assert!(c.event(&key(KeyCode::Char('f'))).unwrap().consumed);
        assert!(c.is_flat());
        // only M/A/D files, path-sorted (directory-major), all rows files;
        // the deleted dir `gone` itself is not a row (its D child is)
        let paths: Vec<&str> = c.visible.iter().map(|t| t.path.as_str()).collect();
        assert_eq!(
            paths,
            vec![
                "docs/old.md",
                "gone/leaf.txt",
                "src/app/main.rs",
                "src/lib/new.rs"
            ]
        );
        assert!(
            c.visible
                .iter()
                .all(|t| matches!(t.kind, TreeItemKind::File { .. }))
        );
        // compact names: intermediate dirs abbreviated, file name intact
        let names: Vec<&str> = c.visible.iter().map(|t| t.name.as_str()).collect();
        assert_eq!(
            names,
            vec!["d/old.md", "g/leaf.txt", "s/a/main.rs", "s/l/new.rs"]
        );
        // 'f' again restores the tree, dirs first as before
        c.event(&key(KeyCode::Char('f'))).unwrap();
        assert!(!c.is_flat());
        assert!(
            c.visible
                .iter()
                .any(|t| matches!(t.kind, TreeItemKind::Dir { .. }))
        );
        assert_eq!(c.visible[0].path, "docs");
    }

    #[test]
    fn flat_view_falls_back_to_full_path_on_collision() {
        let (mut c, _q) = comp_with(vec![
            entry('M', "src/app/main.rs"),
            entry('M', "src/api/main.rs"),
        ]);
        c.event(&key(KeyCode::Char('f'))).unwrap();
        // both abbreviate to s/a/main.rs -> full paths keep rows unambiguous
        let names: Vec<&str> = c.visible.iter().map(|t| t.name.as_str()).collect();
        assert_eq!(names, vec!["src/api/main.rs", "src/app/main.rs"]);
    }

    #[test]
    fn flat_view_respects_filter_and_survives_update() {
        let (mut c, _q) = comp_with(vec![
            entry('M', "src/app/main.rs"),
            entry('M', "docs/readme.md"),
            entry('?', "src/scratch.txt"),
        ]);
        c.event(&key(KeyCode::Char('f'))).unwrap();
        assert_eq!(c.visible.len(), 2);
        c.set_filter("docs".to_string());
        assert_eq!(c.visible.len(), 1);
        assert_eq!(c.visible[0].path, "docs/readme.md");
        // a refresh keeps the mode and the filter: nothing matches now
        c.update(vec![
            entry('M', "src/app/main.rs"),
            entry('A', "src/new.rs"),
        ]);
        assert!(c.is_flat());
        assert!(c.visible.is_empty());
        // clearing the filter shows the refreshed flat rows
        c.set_filter(String::new());
        assert_eq!(c.visible.len(), 2);
        assert_eq!(c.visible[0].path, "src/app/main.rs");
    }

    #[test]
    fn flat_view_selection_supports_diff_and_staging() {
        let (mut c, q) = comp_with(vec![entry('M', "z.txt"), entry('A', "a.txt")]);
        c.event(&key(KeyCode::Char('f'))).unwrap();
        // path-sorted: a.txt first
        assert_eq!(c.selection_path().as_deref(), Some("a.txt"));
        // flat rows are file rows: Enter requests a diff
        c.event(&key(KeyCode::Enter)).unwrap();
        assert!(matches!(q.pop(), Some(InternalEvent::RequestFileDiff)));
        // staging works on the flat selection
        c.event(&key(KeyCode::Char(' '))).unwrap();
        assert!(c.staged.contains("a.txt"));
        // the selection survives a refresh
        c.update(vec![entry('M', "z.txt"), entry('A', "a.txt")]);
        assert_eq!(c.selection_path().as_deref(), Some("a.txt"));
    }

    #[test]
    fn flat_toggle_round_trip_keeps_expansion_and_selection() {
        let (mut c, _q) = comp_with(vec![
            entry('M', "src/main.rs"),
            entry('M', "src/lib.rs"),
            entry('?', "scratch.txt"),
        ]);
        // expand src and select a file inside it
        c.event(&key(KeyCode::Char('l'))).unwrap();
        assert!(c.expanded.contains("src"));
        c.event(&key(KeyCode::Char('j'))).unwrap();
        assert_eq!(c.selection_path().as_deref(), Some("src/lib.rs"));
        let tree_len = c.visible.len();
        // flat mode keeps the selected file; the unversioned file drops out
        c.event(&key(KeyCode::Char('f'))).unwrap();
        assert!(c.is_flat());
        assert_eq!(c.selection_path().as_deref(), Some("src/lib.rs"));
        assert_eq!(c.visible.len(), 2);
        // back to the tree: expansion and selection are still intact
        c.event(&key(KeyCode::Char('f'))).unwrap();
        assert!(!c.is_flat());
        assert!(c.expanded.contains("src"));
        assert_eq!(c.visible.len(), tree_len);
        assert_eq!(c.selection_path().as_deref(), Some("src/lib.rs"));
    }

    #[test]
    fn flat_view_without_mad_files_shows_hint() {
        let (mut c, _q) = comp_with(vec![entry('?', "only.txt"), entry('!', "gone.txt")]);
        c.event(&key(KeyCode::Char('f'))).unwrap();
        assert!(c.is_empty());
        let t = ts::render(60, 6, |f| {
            c.draw(f, Rect::new(0, 0, 60, 6)).unwrap();
        });
        let s = ts::dump(&t);
        assert!(s.contains("[flat]"), "{s}");
        assert!(s.contains("No M/A/D files"), "{s}");
    }

    #[test]
    fn flat_view_renders_compact_and_elided_paths() {
        let (mut c, _q) = comp_with(vec![
            entry('M', "include/spdlog/fmt/fmt.h"),
            entry('?', "untracked.txt"),
        ]);
        c.event(&key(KeyCode::Char('f'))).unwrap();
        let t = ts::render(40, 6, |f| {
            c.draw(f, Rect::new(0, 0, 40, 6)).unwrap();
        });
        let row = row_line(&t, 1);
        assert!(row.starts_with("M i/s/f/fmt.h"), "{row}");
        assert!(!ts::dump(&t).contains("untracked.txt"));
        // a path wider than the pane elides its middle segments
        let (mut c2, _q) = comp_with(vec![entry('M', "alpha/beta/gamma/delta/epsilon/file.rs")]);
        c2.event(&key(KeyCode::Char('f'))).unwrap();
        let t2 = ts::render(20, 6, |f| {
            c2.draw(f, Rect::new(0, 0, 20, 6)).unwrap();
        });
        let row2 = row_line(&t2, 1);
        // budget = 20 - 2 borders - 2 status char + space = 16
        assert!(row2.starts_with("M a/b/.../file.rs"), "{row2}");
    }

    #[test]
    fn esc_clears_active_filter() {
        let (mut c, _q) = comp_with(vec![entry('M', "alpha.txt"), entry('?', "beta.txt")]);
        c.set_filter("alpha".to_string());
        assert_eq!(c.visible.len(), 1);
        // Esc with an active filter clears it and is consumed
        assert!(c.event(&key(KeyCode::Esc)).unwrap().consumed);
        assert!(c.filter().is_empty());
        assert_eq!(c.visible.len(), 2);
        // Esc without a filter is not consumed
        assert!(!c.event(&key(KeyCode::Esc)).unwrap().consumed);
    }

    #[test]
    fn title_shows_active_filter() {
        let (mut c, _q) = comp_with(vec![entry('M', "alpha.txt"), entry('?', "beta.txt")]);
        c.set_filter("foo".to_string());
        let t = ts::render(60, 10, |f| {
            c.draw(f, Rect::new(0, 0, 60, 10)).unwrap();
        });
        let s = ts::dump(&t);
        assert!(s.contains("Files (svn status)"), "{s}");
        assert!(s.contains("filter: \"foo\""), "{s}");
        // filter cleared → plain title again
        c.set_filter(String::new());
        let t2 = ts::render(60, 10, |f| {
            c.draw(f, Rect::new(0, 0, 60, 10)).unwrap();
        });
        let s2 = ts::dump(&t2);
        assert!(!s2.contains("filter:"), "{s2}");
    }

    #[test]
    fn draw_with_zero_height_area_does_not_panic() {
        let (mut c, _q) = comp_with(vec![entry('M', "a.txt")]);
        c.set_filter("a".to_string()); // filter shown in the title
        let _t = ts::render(40, 5, |f| {
            c.draw(f, Rect::new(0, 0, 40, 0)).unwrap();
        });
    }

    #[test]
    fn refresh_and_tab_keys() {
        let (mut c, q) = comp_with(vec![entry('M', "a.txt")]);
        c.event(&key(KeyCode::F(5))).unwrap();
        assert!(matches!(q.pop(), Some(InternalEvent::RefreshStatus)));
        c.event(&key(KeyCode::Char('2'))).unwrap();
        assert!(matches!(
            q.pop(),
            Some(InternalEvent::SwitchTab(crate::queue::Tab::Log))
        ));
        c.event(&key(KeyCode::Char('1'))).unwrap();
        assert!(matches!(
            q.pop(),
            Some(InternalEvent::SwitchTab(crate::queue::Tab::Status))
        ));
        c.event(&key(KeyCode::Char('?'))).unwrap();
        assert!(matches!(q.pop(), Some(InternalEvent::OpenHelp)));
    }

    #[test]
    fn draw_renders_entries_and_highlights() {
        let (c, _q) = comp_with(vec![entry('M', "src/main.rs"), entry('?', "b.txt")]);
        let terminal = ts::render(60, 10, |f| {
            c.draw(f, Rect::new(0, 0, 60, 10)).unwrap();
        });
        let s = ts::dump(&terminal);
        assert!(s.contains("src"), "{s}");
        assert!(s.contains("b.txt"), "{s}");
        assert!(s.contains("Files (svn status)"), "{s}");
    }

    #[test]
    fn draw_loading_and_empty() {
        let ctx = crate::components::Context {
            queue: crate::queue::Queue::new(),
            theme: Theme::default(),
        };
        let mut c = StatusTreeComponent::new(&ctx);
        // empty + pending → Loading...
        let t1 = ts::render(40, 6, |f| {
            c.draw(f, Rect::new(0, 0, 40, 6)).unwrap();
        });
        assert!(ts::dump(&t1).contains("Loading"));
        // update with empty entries → working copy is clean
        c.update(vec![]);
        let t2 = ts::render(40, 6, |f| {
            c.draw(f, Rect::new(0, 0, 40, 6)).unwrap();
        });
        assert!(ts::dump(&t2).contains("clean"), "{}", ts::dump(&t2));
    }

    #[test]
    fn selection_survives_update() {
        let (mut c, _q) = comp_with(vec![entry('M', "src/main.rs"), entry('M', "a.txt")]);
        // expand src, then move to src/main.rs
        c.event(&key(KeyCode::Char('l'))).unwrap();
        c.event(&key(KeyCode::Char('j'))).unwrap();
        assert_eq!(c.selection_path().as_deref(), Some("src/main.rs"));
        c.update(vec![
            entry('M', "src/main.rs"),
            entry('M', "a.txt"),
            entry('M', "c.txt"),
        ]);
        assert_eq!(c.selection_path().as_deref(), Some("src/main.rs"));
    }

    #[test]
    fn paths_at_selection_for_file_and_dir() {
        let (mut c, _q) = comp_with(vec![
            entry('M', "src/main.rs"),
            entry('M', "src/lib.rs"),
            entry('M', "top.txt"),
        ]);
        assert_eq!(c.paths_at_selection(), vec!["src/main.rs", "src/lib.rs"]);
        c.event(&key(KeyCode::End)).unwrap();
        assert_eq!(c.paths_at_selection(), vec!["top.txt"]);
    }

    /// A status entry for a directory (is_dir on disk).
    fn dir_entry(status: char, path: &str) -> StatusEntry {
        crate::svn::models::StatusEntry {
            status,
            props_status: ' ',
            tree_conflict: ' ',
            path: path.to_string(),
            is_dir: true,
            ..Default::default()
        }
    }

    #[test]
    fn deleted_dir_with_children_is_expandable() {
        // after `svn rm gone` the dir no longer exists on disk (is_dir=false)
        // but status still lists it and its deleted children; the node must
        // still behave as a directory or the children are unreachable
        let (mut c, _q) = comp_with(vec![
            entry('D', "gone"),
            entry('D', "gone/a.txt"),
            entry('D', "gone/b.txt"),
        ]);
        assert!(matches!(c.visible[0].kind, TreeItemKind::Dir { .. }));
        c.event(&key(KeyCode::Char('l'))).unwrap(); // expand
        assert_eq!(c.visible.len(), 3);
        assert_eq!(c.visible[1].path, "gone/a.txt");
        c.event(&key(KeyCode::Char('h'))).unwrap(); // collapse
        // staging the dir covers the dir itself and all deleted children
        c.event(&key(KeyCode::Char(' '))).unwrap();
        assert!(c.staged.contains("gone"));
        assert!(c.staged.contains("gone/a.txt"));
        assert!(c.staged.contains("gone/b.txt"));
    }

    #[test]
    fn unversioned_dir_can_be_staged() {
        // svn does not recurse into unversioned dirs, so `? newdir` has no
        // children; the dir's own path must be stageable
        let (mut c, q) = comp_with(vec![dir_entry('?', "newdir")]);
        assert_eq!(c.paths_at_selection(), vec!["newdir"]);
        c.event(&key(KeyCode::Char(' '))).unwrap();
        assert!(c.staged.contains("newdir"));
        assert!(matches!(
            q.pop(),
            Some(InternalEvent::AddFiles(p)) if p == vec!["newdir"]
        ));
    }

    /// Unique scratch dir for tests that need real files (no svn repo).
    fn temp_dir(tag: &str) -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!("svnui-tree-{}-{tag}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn expanding_an_unversioned_dir_reads_children_from_disk() {
        let root = temp_dir("expand-unversioned");
        crate::test_support::write_file(&root.join("newdir/a.txt"), "a\n");
        crate::test_support::write_file(&root.join("newdir/sub/b.txt"), "b\n");
        std::fs::create_dir_all(root.join("newdir/empty")).unwrap();
        std::fs::create_dir_all(root.join("newdir/.svn")).unwrap();

        let (mut c, q) = comp_with(vec![dir_entry('?', "newdir")]);
        c.set_root(root.clone());
        assert_eq!(c.visible_len(), 1);
        c.event(&key(KeyCode::Char('l'))).unwrap();
        let paths: Vec<&str> = c.visible.iter().map(|t| t.path.as_str()).collect();
        assert!(paths.contains(&"newdir/a.txt"), "{paths:?}");
        assert!(paths.contains(&"newdir/empty"), "{paths:?}");
        assert!(paths.contains(&"newdir/sub"), "{paths:?}");
        // nested dirs stay collapsed until expanded themselves; svn
        // metadata dirs are never shown
        assert!(!paths.contains(&"newdir/sub/b.txt"), "{paths:?}");
        assert!(!paths.iter().any(|p| p.contains(".svn")), "{paths:?}");

        // staging the dir itself still adds only the dir: `svn add` is
        // recursive, and passing the synthesized children alongside it
        // would be rejected as "already under version control"
        c.event(&key(KeyCode::Home)).unwrap();
        assert_eq!(c.paths_at_selection(), vec!["newdir"]);

        // a single child can be staged on its own
        c.selection = c
            .visible
            .iter()
            .position(|t| t.path == "newdir/a.txt")
            .unwrap();
        c.event(&key(KeyCode::Char(' '))).unwrap();
        assert!(c.staged.contains("newdir/a.txt"));
        assert!(matches!(
            q.pop(),
            Some(InternalEvent::AddFiles(p)) if p == vec!["newdir/a.txt"]
        ));

        // nested dirs are expanded lazily, one level at a time
        c.selection = c
            .visible
            .iter()
            .position(|t| t.path == "newdir/sub")
            .unwrap();
        c.event(&key(KeyCode::Enter)).unwrap();
        assert!(c.visible.iter().any(|t| t.path == "newdir/sub/b.txt"));
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn stage_all_add_targets_collapse_under_a_new_dir() {
        let root = temp_dir("stage-all-collapse");
        crate::test_support::write_file(&root.join("newdir/a.txt"), "a\n");
        crate::test_support::write_file(&root.join("newdir/sub/b.txt"), "b\n");
        let (mut c, q) = comp_with(vec![dir_entry('?', "newdir")]);
        c.set_root(root.clone());
        c.event(&key(KeyCode::Char('l'))).unwrap();
        c.event(&key(KeyCode::Char('A'))).unwrap();
        assert!(c.staged.contains("newdir"));
        assert!(c.staged.contains("newdir/a.txt"));
        let Some(InternalEvent::AddFiles(paths)) = q.pop() else {
            panic!("expected AddFiles");
        };
        // the whole subtree is staged, so a failed add can roll it back ...
        assert!(paths.contains(&"newdir".to_string()));
        assert!(paths.contains(&"newdir/a.txt".to_string()));
        // ... but `svn add` only gets the dir: dir + child targets in one
        // batch is rejected (E200009)
        assert_eq!(c.collapse_add_targets(&paths), vec!["newdir"]);
        // unrelated targets are kept
        assert_eq!(
            c.collapse_add_targets(&["newdir".into(), "other.txt".into()]),
            vec!["newdir", "other.txt"]
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn expanded_unversioned_dir_survives_status_refresh() {
        let root = temp_dir("expand-refresh");
        crate::test_support::write_file(&root.join("newdir/a.txt"), "a\n");
        let (mut c, _q) = comp_with(vec![dir_entry('?', "newdir")]);
        c.set_root(root.clone());
        c.event(&key(KeyCode::Char('l'))).unwrap();
        c.selection = c
            .visible
            .iter()
            .position(|t| t.path == "newdir/a.txt")
            .unwrap();
        c.event(&key(KeyCode::Char(' '))).unwrap();
        assert!(c.staged.contains("newdir/a.txt"));

        // a status snapshot can arrive while `svn add` is still running:
        // svn still reports only `? newdir`, but the staged child and the
        // expanded tree must survive (the prune must not eat it)
        c.update_with_filter(vec![dir_entry('?', "newdir")], None);
        assert!(c.staged.contains("newdir/a.txt"));
        assert!(c.visible.iter().any(|t| t.path == "newdir/a.txt"));
        assert_eq!(c.selection_path().as_deref(), Some("newdir/a.txt"));

        // collapsing the dir does not lose a staged child either: the
        // child is still absent from `svn status`, but its ancestor is a
        // known unversioned dir
        c.event(&key(KeyCode::Home)).unwrap();
        c.event(&key(KeyCode::Char('h'))).unwrap();
        c.update_with_filter(vec![dir_entry('?', "newdir")], None);
        assert!(c.staged.contains("newdir/a.txt"));

        // a staged child that is gone from disk is pruned as usual, so a
        // stale path cannot poison the next commit
        std::fs::remove_file(root.join("newdir/a.txt")).unwrap();
        c.update_with_filter(vec![dir_entry('?', "newdir")], None);
        assert!(!c.staged.contains("newdir/a.txt"));
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn changing_the_root_drops_stale_expansions() {
        // expanded paths are relative to the old status base: after a
        // subdirectory launch is re-rooted by `svn info`, they no longer
        // name the same directories on disk
        let (mut c, _q) = comp_with(vec![entry('M', "src/main.rs")]);
        c.event(&key(KeyCode::Char('l'))).unwrap();
        assert!(c.expanded.contains("src"));
        c.set_root(std::path::PathBuf::from("/tmp/svnui-other-wc"));
        assert!(c.expanded.is_empty());
        // re-expanding under the new root, then setting the same root
        // again (every `svn info` refresh does) keeps the expansion state
        c.event(&key(KeyCode::Char('l'))).unwrap();
        assert!(c.expanded.contains("src"));
        c.set_root(std::path::PathBuf::from("/tmp/svnui-other-wc"));
        assert!(c.expanded.contains("src"));
    }

    #[test]
    fn expanded_unversioned_dir_respects_svnignore() {
        let root = temp_dir("expand-ignore");
        crate::test_support::write_file(&root.join("newdir/keep.txt"), "k\n");
        crate::test_support::write_file(&root.join("newdir/build.log"), "l\n");
        let filter = crate::ignore_filter::IgnoreFilter::from_lines("*.log\n").unwrap();
        let (mut c, _q) = comp_with(vec![dir_entry('?', "newdir")]);
        c.set_root(root.clone());
        c.update_with_filter(vec![dir_entry('?', "newdir")], Some(filter));
        c.event(&key(KeyCode::Char('l'))).unwrap();
        let paths: Vec<&str> = c.visible.iter().map(|t| t.path.as_str()).collect();
        assert!(paths.contains(&"newdir/keep.txt"), "{paths:?}");
        assert!(!paths.contains(&"newdir/build.log"), "{paths:?}");
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn dir_with_own_entry_stages_dir_and_children() {
        let (mut c, _q) = comp_with(vec![dir_entry('M', "dir"), entry('M', "dir/f.txt")]);
        assert_eq!(c.paths_at_selection(), vec!["dir", "dir/f.txt"]);
        c.event(&key(KeyCode::Char(' '))).unwrap();
        assert!(c.staged.contains("dir"));
        assert!(c.staged.contains("dir/f.txt"));
    }

    #[test]
    fn obstructed_conflicted_files_are_not_staged() {
        for status in ['~', 'C'] {
            let (mut c, q) = comp_with(vec![entry(status, "bad.txt")]);
            c.event(&key(KeyCode::Char(' '))).unwrap();
            assert!(c.staged.is_empty(), "status {status} must not stage");
            assert!(matches!(q.pop(), Some(InternalEvent::ShowInfoMsg(_))));
        }
        // a tree-conflict flag also refuses staging
        let mut e = entry('M', "conf.txt");
        e.tree_conflict = 'C';
        let (mut c, q) = comp_with(vec![e]);
        c.event(&key(KeyCode::Char(' '))).unwrap();
        assert!(c.staged.is_empty());
        assert!(matches!(q.pop(), Some(InternalEvent::ShowInfoMsg(_))));
        // unstaging a previously staged bad path still works
        let (mut c, _q) = comp_with(vec![entry('M', "f.txt")]);
        c.event(&key(KeyCode::Char(' '))).unwrap();
        assert!(c.staged.contains("f.txt"));
        c.update(vec![entry('~', "f.txt")]);
        c.event(&key(KeyCode::Char(' '))).unwrap();
        assert!(c.staged.is_empty());
    }

    /// A missing file is staged like any other change; staging queues the
    /// `svn rm` that schedules the deletion so a commit can record it.
    #[test]
    fn missing_file_stages_and_requests_remove() {
        let (mut c, q) = comp_with(vec![entry('!', "gone.txt")]);
        c.event(&key(KeyCode::Char(' '))).unwrap();
        assert!(c.staged.contains("gone.txt"));
        assert!(matches!(
            q.pop(),
            Some(InternalEvent::RemoveFiles(paths)) if paths == vec!["gone.txt".to_string()]
        ));
        // unstaging does not queue another remove
        c.event(&key(KeyCode::Char(' '))).unwrap();
        assert!(c.staged.is_empty());
        assert!(q.pop().is_none());
    }

    /// A missing directory stages its own entry plus the descendant file
    /// entries and queues one `svn rm` batch for all of them.
    #[test]
    fn missing_dir_stages_subtree_and_requests_remove() {
        let (mut c, q) = comp_with(vec![dir_entry('!', "docs"), entry('!', "docs/readme.md")]);
        c.event(&key(KeyCode::Char(' '))).unwrap();
        assert!(c.staged.contains("docs"));
        assert!(c.staged.contains("docs/readme.md"));
        match q.pop() {
            Some(InternalEvent::RemoveFiles(paths)) => {
                assert!(paths.contains(&"docs".to_string()), "{paths:?}");
                assert!(paths.contains(&"docs/readme.md".to_string()), "{paths:?}");
            }
            other => panic!("expected RemoveFiles, got {other:?}"),
        }
    }

    #[test]
    fn stage_all_stages_missing_and_skips_obstructed_conflicted() {
        let (mut c, q) = comp_with(vec![
            entry('M', "ok.txt"),
            entry('!', "missing.txt"),
            entry('~', "obstructed.txt"),
            entry('C', "conflicted.txt"),
        ]);
        c.event(&key(KeyCode::Char('A'))).unwrap();
        assert_eq!(c.staged_count(), 2);
        assert!(c.staged.contains("ok.txt"));
        assert!(c.staged.contains("missing.txt"));
        // the missing path is scheduled for deletion, then the skip note
        assert!(matches!(
            q.pop(),
            Some(InternalEvent::RemoveFiles(paths)) if paths == vec!["missing.txt".to_string()]
        ));
        assert!(matches!(q.pop(), Some(InternalEvent::ShowInfoMsg(_))));
    }

    /// A missing directory is included by stage-all: without the dir
    /// target its deletion could never be committed, and `svn rm` on the
    /// dir schedules the whole subtree anyway.
    #[test]
    fn stage_all_includes_missing_dirs() {
        let (mut c, q) = comp_with(vec![
            dir_entry('!', "docs"),
            entry('!', "docs/readme.md"),
            entry('M', "ok.txt"),
        ]);
        c.event(&key(KeyCode::Char('A'))).unwrap();
        assert_eq!(c.staged_count(), 3);
        assert!(c.staged.contains("docs"));
        match q.pop() {
            Some(InternalEvent::RemoveFiles(paths)) => {
                assert!(paths.contains(&"docs".to_string()), "{paths:?}");
                assert!(paths.contains(&"docs/readme.md".to_string()), "{paths:?}");
            }
            other => panic!("expected RemoveFiles, got {other:?}"),
        }
    }

    #[test]
    fn update_prunes_staged_paths_that_disappeared() {
        let (mut c, _q) = comp_with(vec![entry('M', "a.txt"), entry('M', "b.txt")]);
        c.set_staged(&["a.txt".to_string(), "b.txt".to_string()]);
        // b.txt is no longer changed (committed or reverted elsewhere)
        c.update(vec![entry('M', "a.txt")]);
        assert!(c.staged.contains("a.txt"));
        assert!(!c.staged.contains("b.txt"));
        assert_eq!(c.staged_count(), 1);
    }

    #[test]
    fn partially_staged_dir_toggle_completes_then_unstages() {
        let (mut c, _q) = comp_with(vec![entry('M', "src/main.rs"), entry('M', "src/lib.rs")]);
        // one file already staged: space on the dir completes the set
        // instead of inverting each descendant
        c.set_staged(&["src/main.rs".to_string()]);
        c.event(&key(KeyCode::Char(' '))).unwrap();
        assert!(c.staged.contains("src/main.rs"));
        assert!(c.staged.contains("src/lib.rs"));
        // fully staged: space unstages everything
        c.event(&key(KeyCode::Char(' '))).unwrap();
        assert!(c.staged.is_empty());
    }

    /// Real-svn check for staging a directory together with its children:
    /// svn must accept redundant parent+child targets for add and commit.
    #[test]
    fn svn_accepts_dir_and_child_targets() {
        let Some(repo) = ts::TestRepo::new() else {
            return; // svn unavailable
        };
        // property change on a dir plus an added child, committed with
        // overlapping targets (dir first, then the child)
        ts::write_file(&repo.wc.join("src/new.rs"), "fn new() {}\n");
        repo.svn(&["add", "src/new.rs"]);
        repo.svn(&["propset", "svn:ignore", "*.tmp", "src"]);
        repo.svn(&["commit", "-m", "dir+child", "src", "src/new.rs"]);
        assert!(repo.svn(&["status"]).trim().is_empty());
        // deleted dir plus deleted child as overlapping targets
        repo.svn(&["rm", "docs"]);
        repo.svn(&["commit", "-m", "rm docs", "docs", "docs/readme.md"]);
        assert!(repo.svn(&["status"]).trim().is_empty());
        // an unversioned dir staged alone: `svn add dir` is recursive and
        // committing the dir target sweeps up its children
        ts::write_file(&repo.wc.join("newdir/f.txt"), "x\n");
        repo.svn(&["add", "newdir"]);
        let st = repo.svn(&["status"]);
        assert!(st.lines().any(|l| l.contains("newdir/f.txt")), "{st}");
        repo.svn(&["commit", "-m", "add newdir", "newdir"]);
        assert!(repo.svn(&["status"]).trim().is_empty());
    }

    /// First content column of the tree row at buffer row `y` (x=0 is the
    /// block border).
    fn row_line(t: &ratatui::Terminal<ratatui::backend::TestBackend>, y: u16) -> String {
        let buf = t.backend().buffer();
        let w = buf.area().width;
        (1..w).map(|x| buf[(x, y)].symbol()).collect::<String>()
    }

    #[test]
    fn dir_with_own_entry_shows_status_char() {
        // props-changed dir (` M dir`): the dir line shows its own 'M' in
        // the same column a file line would use
        let (c, _q) = comp_with(vec![dir_entry('M', "dir"), entry('M', "dir/f.txt")]);
        let t = ts::render(40, 8, |f| {
            c.draw(f, Rect::new(0, 0, 40, 8)).unwrap();
        });
        let dir_row = row_line(&t, 1);
        assert!(dir_row.starts_with("M ▶ dir/"), "{dir_row}");
        // a dir without its own status entry keeps the bare tree glyph
        let (c2, _q) = comp_with(vec![entry('M', "src/a.txt")]);
        let t2 = ts::render(40, 8, |f| {
            c2.draw(f, Rect::new(0, 0, 40, 8)).unwrap();
        });
        let src_row = row_line(&t2, 1);
        assert!(src_row.starts_with("▶ src/"), "{src_row}");
    }

    #[test]
    fn deleted_dir_shows_its_own_status_char() {
        // `svn rm gone`: the dir entry is is_dir=false (gone from disk) but
        // the tree node is a dir and must still show its 'D'
        let (c, _q) = comp_with(vec![entry('D', "gone"), entry('D', "gone/a.txt")]);
        let t = ts::render(40, 8, |f| {
            c.draw(f, Rect::new(0, 0, 40, 8)).unwrap();
        });
        let row = row_line(&t, 1);
        assert!(row.starts_with("D ▶ gone/"), "{row}");
    }

    #[test]
    fn staged_files_show_an_asterisk_before_the_name() {
        let (mut c, _q) = comp_with(vec![entry('M', "a.txt"), entry('M', "b.txt")]);
        let t = ts::render(40, 8, |f| {
            c.draw(f, Rect::new(0, 0, 40, 8)).unwrap();
        });
        // nothing staged yet: plain status + name
        assert!(
            row_line(&t, 1).starts_with("M a.txt"),
            "{}",
            row_line(&t, 1)
        );
        assert!(
            row_line(&t, 2).starts_with("M b.txt"),
            "{}",
            row_line(&t, 2)
        );

        // staging adds the marker in front of the name, green (safe state)
        c.set_staged(&["a.txt".to_string()]);
        let t2 = ts::render(40, 8, |f| {
            c.draw(f, Rect::new(0, 0, 40, 8)).unwrap();
        });
        let staged_row = row_line(&t2, 1);
        assert!(staged_row.starts_with("M *a.txt"), "{staged_row}");
        let theme = Theme::default();
        let buf = t2.backend().buffer();
        assert_eq!(buf[(3, 1)].symbol(), "*");
        assert_eq!(Some(buf[(3, 1)].fg), theme.status_added.fg);
        // the unstaged neighbour keeps its name at the old column
        assert!(
            row_line(&t2, 2).starts_with("M b.txt"),
            "{}",
            row_line(&t2, 2)
        );

        // unstaging removes it again
        c.unset_staged(&["a.txt".to_string()]);
        let t3 = ts::render(40, 8, |f| {
            c.draw(f, Rect::new(0, 0, 40, 8)).unwrap();
        });
        assert!(
            row_line(&t3, 1).starts_with("M a.txt"),
            "{}",
            row_line(&t3, 1)
        );
    }

    #[test]
    fn staged_dirs_show_the_marker_only_when_fully_staged() {
        let (mut c, _q) = comp_with(vec![
            dir_entry('M', "dir"),
            entry('M', "dir/a.txt"),
            entry('M', "dir/b.txt"),
        ]);
        c.event(&key(KeyCode::Char('l'))).unwrap(); // expand the selected dir
        // one of two children staged: the dir is only partially in the
        // commit set, so no marker (same rule as the row background)
        c.set_staged(&["dir/a.txt".to_string()]);
        let t = ts::render(40, 8, |f| {
            c.draw(f, Rect::new(0, 0, 40, 8)).unwrap();
        });
        assert!(
            row_line(&t, 1).starts_with("M ▼ dir/"),
            "{}",
            row_line(&t, 1)
        );
        assert!(row_line(&t, 2).contains("*a.txt"), "{}", row_line(&t, 2));
        assert!(!row_line(&t, 3).contains('*'), "{}", row_line(&t, 3));

        // both children staged, but the dir's own (props) change is not:
        // the dir row stays unmarked — its entry would not be committed
        c.set_staged(&["dir/b.txt".to_string()]);
        let t2 = ts::render(40, 8, |f| {
            c.draw(f, Rect::new(0, 0, 40, 8)).unwrap();
        });
        assert!(
            row_line(&t2, 1).starts_with("M ▼ dir/"),
            "{}",
            row_line(&t2, 1)
        );
        // staging the dir itself completes the commit set for that row
        c.set_staged(&["dir".to_string()]);
        let t3 = ts::render(40, 8, |f| {
            c.draw(f, Rect::new(0, 0, 40, 8)).unwrap();
        });
        assert!(
            row_line(&t3, 1).starts_with("M ▼ *dir/"),
            "{}",
            row_line(&t3, 1)
        );

        // a plain directory (no own status entry) is marked as soon as its
        // whole subtree is staged
        let (mut c2, _q2) = comp_with(vec![entry('M', "src/a.txt"), entry('M', "src/b.txt")]);
        c2.set_staged(&["src/a.txt".to_string()]);
        let t4 = ts::render(40, 8, |f| {
            c2.draw(f, Rect::new(0, 0, 40, 8)).unwrap();
        });
        assert!(
            row_line(&t4, 1).starts_with("▶ src/"),
            "{}",
            row_line(&t4, 1)
        );
        c2.set_staged(&["src/b.txt".to_string()]);
        let t5 = ts::render(40, 8, |f| {
            c2.draw(f, Rect::new(0, 0, 40, 8)).unwrap();
        });
        assert!(
            row_line(&t5, 1).starts_with("▶ *src/"),
            "{}",
            row_line(&t5, 1)
        );
    }

    #[test]
    fn flat_view_marks_staged_files_and_keeps_the_row_in_bounds() {
        // long enough to be elided: the marker must not push the compact
        // path past the pane width
        let path = "deeply/nested/directory/structure/with/a/long/file_name.rs";
        let (mut c, _q) = comp_with(vec![entry('M', path)]);
        c.event(&key(KeyCode::Char('f'))).unwrap();
        c.set_staged(&[path.to_string()]);
        let t = ts::render(40, 8, |f| {
            c.draw(f, Rect::new(0, 0, 40, 8)).unwrap();
        });
        let row = row_line(&t, 1);
        assert!(row.starts_with("M *"), "{row}");
        assert!(row.trim_end().chars().count() <= 39, "{row}");
    }

    #[test]
    fn unversioned_dir_shows_status_and_staged_marker() {
        let (mut c, _q) = comp_with(vec![dir_entry('?', "newdir"), entry('M', "a.txt")]);
        let t = ts::render(40, 8, |f| {
            c.draw(f, Rect::new(0, 0, 40, 8)).unwrap();
        });
        let row = row_line(&t, 1);
        assert!(row.starts_with("? ▶ newdir/"), "{row}");
        // staging the dir counts its own entry → staged marker (row bg)
        c.set_staged(&["newdir".to_string()]);
        c.event(&key(KeyCode::Char('j'))).unwrap(); // move selection off the dir row
        assert_eq!(c.selection_path().as_deref(), Some("a.txt"));
        let t2 = ts::render(40, 8, |f| {
            c.draw(f, Rect::new(0, 0, 40, 8)).unwrap();
        });
        let staged_bg = Theme::default().staged_bg;
        let buf = t2.backend().buffer();
        assert_eq!(buf[(1, 1)].bg, staged_bg, "staged dir row must be marked");
        assert_eq!(buf[(10, 1)].bg, staged_bg, "staged dir row must be marked");
    }

    #[test]
    fn props_only_file_shows_props_status_char() {
        // ` MM file`-style entry: text status blank, props modified — the
        // status column must not render blank
        let mut e = entry(' ', "p.txt");
        e.props_status = 'M';
        let (c, _q) = comp_with(vec![e]);
        let t = ts::render(40, 8, |f| {
            c.draw(f, Rect::new(0, 0, 40, 8)).unwrap();
        });
        let row = row_line(&t, 1);
        assert!(row.starts_with("M p.txt"), "{row}");
        // a property conflict shows 'C'
        let mut e2 = entry(' ', "c.txt");
        e2.props_status = 'C';
        let (c2, _q) = comp_with(vec![e2]);
        let t2 = ts::render(40, 8, |f| {
            c2.draw(f, Rect::new(0, 0, 40, 8)).unwrap();
        });
        let row2 = row_line(&t2, 1);
        assert!(row2.starts_with("C c.txt"), "{row2}");
    }

    #[test]
    fn staged_contains_dir_checks_current_entries() {
        let (mut c, _q) = comp_with(vec![dir_entry('?', "newdir"), entry('M', "a.txt")]);
        assert!(!c.staged_contains_dir());
        // staging only a file: no dir in the commit set
        c.set_staged(&["a.txt".to_string()]);
        assert!(!c.staged_contains_dir());
        // staging a path with no status entry counts as a non-directory
        c.set_staged(&["ghost".to_string()]);
        assert!(!c.staged_contains_dir());
        // staging the dir itself is detected
        c.set_staged(&["newdir".to_string()]);
        assert!(c.staged_contains_dir());
    }

    #[test]
    fn expand_commit_paths_pulls_in_added_ancestors() {
        // svn E200009: committing a file whose newly added parent dirs are
        // not commit targets is rejected, so they must be pulled in
        let (c, _q) = comp_with(vec![
            dir_entry('A', "newdir"),
            dir_entry('A', "newdir/sub"),
            entry('A', "newdir/sub/file.txt"),
            entry('M', "versioned/existing.txt"),
        ]);
        let expanded = c.expand_commit_paths(&["newdir/sub/file.txt".to_string()]);
        assert_eq!(
            expanded,
            vec![
                "newdir".to_string(),
                "newdir/sub".to_string(),
                "newdir/sub/file.txt".to_string()
            ]
        );
        // versioned ancestors are not touched
        let expanded = c.expand_commit_paths(&["versioned/existing.txt".to_string()]);
        assert_eq!(expanded, vec!["versioned/existing.txt".to_string()]);
    }

    #[test]
    fn expand_commit_paths_expands_added_dir_targets() {
        // a staged *added* directory commits with --depth empty; without
        // expanding to its added descendants the children would be stranded
        let (c, _q) = comp_with(vec![
            dir_entry('A', "newdir"),
            entry('A', "newdir/a.txt"),
            entry('A', "newdir/b.txt"),
            dir_entry('M', "props"),
        ]);
        let expanded = c.expand_commit_paths(&["newdir".to_string()]);
        assert_eq!(
            expanded,
            vec![
                "newdir".to_string(),
                "newdir/a.txt".to_string(),
                "newdir/b.txt".to_string()
            ]
        );
        // a *versioned* dir target is NOT expanded: --depth empty keeps its
        // unstaged descendants out on purpose
        let expanded = c.expand_commit_paths(&["props".to_string()]);
        assert_eq!(expanded, vec!["props".to_string()]);
        // no duplicates when the file was already a target
        let expanded = c.expand_commit_paths(&["newdir".to_string(), "newdir/a.txt".to_string()]);
        assert_eq!(
            expanded,
            vec![
                "newdir".to_string(),
                "newdir/a.txt".to_string(),
                "newdir/b.txt".to_string()
            ]
        );
    }

    #[test]
    fn revert_recursive_paths_only_for_dirs_that_need_recursion() {
        let (c, _q) = comp_with(vec![
            dir_entry('M', "props"),
            entry('M', "props/a.txt"),
            dir_entry('A', "added"),
            dir_entry('D', "deleted"),
            dir_entry('!', "missing"),
            dir_entry('R', "replaced"),
        ]);
        // plain prop-only dir stays non-recursive so unselected children
        // are not reverted along with it
        assert!(c.revert_recursive_paths(&["props".into()]).is_empty());
        for path in ["added", "deleted", "missing", "replaced"] {
            assert_eq!(
                c.revert_recursive_paths(&[path.into()]),
                vec![path.to_string()]
            );
        }
        assert_eq!(
            c.revert_recursive_paths(&["props".into(), "added".into(), "props/a.txt".into()]),
            vec!["added".to_string()]
        );
    }

    #[test]
    fn expand_commit_paths_skips_explicitly_unstaged_children() {
        let (mut c, _q) = comp_with(vec![
            dir_entry('A', "newdir"),
            entry('A', "newdir/a.txt"),
            entry('A', "newdir/b.txt"),
        ]);
        c.set_staged(&[
            "newdir".to_string(),
            "newdir/a.txt".to_string(),
            "newdir/b.txt".to_string(),
        ]);
        c.unset_staged(&["newdir/a.txt".to_string()]);
        let expanded = c.expand_commit_paths(&["newdir".to_string(), "newdir/b.txt".to_string()]);
        assert_eq!(expanded, vec!["newdir", "newdir/b.txt"]);

        // even with only one child, un-staging it must stick
        let (mut one, _q) = comp_with(vec![
            dir_entry('A', "single"),
            entry('A', "single/only.txt"),
        ]);
        one.set_staged(&["single".to_string(), "single/only.txt".to_string()]);
        one.unset_staged(&["single/only.txt".to_string()]);
        assert_eq!(
            one.expand_commit_paths(&["single".to_string()]),
            vec!["single"]
        );
        // re-staging the child re-includes it
        one.set_staged(&["single/only.txt".to_string()]);
        assert_eq!(
            one.expand_commit_paths(&["single".to_string()]),
            vec!["single", "single/only.txt"]
        );
    }

    #[test]
    fn unstage_paths_removes_and_invalidates_counts() {
        let (mut c, _q) = comp_with(vec![dir_entry('?', "newdir"), entry('M', "a.txt")]);
        c.set_staged(&["newdir".to_string(), "a.txt".to_string()]);
        c.counts_dirty.set(false);
        // unknown paths are silently skipped and do not dirty the cache
        c.unstage_paths(&["ghost".to_string()]);
        assert!(!c.counts_dirty.get());
        assert_eq!(c.staged_count(), 2);
        // removing a staged path invalidates the cache
        c.unstage_paths(&["a.txt".to_string(), "ghost".to_string()]);
        assert!(c.counts_dirty.get());
        assert!(!c.staged.contains("a.txt"));
        assert!(c.staged.contains("newdir"));
        // removing everything leaves an empty set
        c.unstage_paths(&["newdir".to_string()]);
        assert!(c.staged.is_empty());
    }
}

#[cfg(test)]
mod perf_tests {
    use super::*;
    use crate::test_support as ts;
    use crate::ui::style::Theme;
    use std::time::{Duration, Instant};

    fn comp() -> (StatusTreeComponent, crate::queue::Queue) {
        let q = crate::queue::Queue::new();
        let ctx = crate::components::Context {
            queue: q.clone(),
            theme: Theme::default(),
        };
        (StatusTreeComponent::new(&ctx), q)
    }

    fn draw(comp: &StatusTreeComponent) {
        let _ = ts::render(120, 40, |f| {
            comp.draw(f, Rect::new(0, 0, 120, 40)).unwrap();
        });
    }

    /// Regression guard: the old `build_tree` was O(n^2) (linear child scan
    /// per insertion) and took ~9s *released* for 100k files in one
    /// directory. The new implementation is O(n).
    #[test]
    fn perf_update_100k_wide_stays_linear() {
        let (mut c, _q) = comp();
        let entries = ts::gen_status_entries(100_000, true);
        let t = Instant::now();
        c.update(entries);
        let el = t.elapsed();
        assert_eq!(c.visible.len(), 100_000);
        assert!(
            el < Duration::from_secs(10),
            "update(100k flat files) took {el:?}; O(n^2) regression?"
        );
    }

    #[test]
    fn perf_update_100k_deep() {
        let (mut c, _q) = comp();
        let entries = ts::gen_status_entries(100_000, false);
        let t = Instant::now();
        c.update(entries);
        let el = t.elapsed();
        assert!(
            el < Duration::from_secs(10),
            "update(100k nested files) took {el:?}"
        );
    }

    /// Drawing must only touch the visible window: rendering a 50k-entry
    /// tree 10 times must stay fast (virtualized rendering).
    #[test]
    fn perf_draw_large_tree_is_windowed() {
        let (mut c, _q) = comp();
        c.update(ts::gen_status_entries(50_000, true));
        let t = Instant::now();
        for _ in 0..10 {
            draw(&c);
        }
        let el = t.elapsed();
        assert!(
            el < Duration::from_secs(5),
            "10 draws of a 50k-entry tree took {el:?}; not windowed?"
        );
    }

    /// The per-directory staged counts must be cached across draws and only
    /// recomputed when the staged set / entries change.
    #[test]
    fn perf_counts_cache_reused_across_draws() {
        let (mut c, _q) = comp();
        c.update(ts::gen_status_entries(50_000, true));
        assert!(c.counts_dirty.get(), "initial update must mark dirty");
        draw(&c);
        assert!(!c.counts_dirty.get(), "first draw recomputes and clears");
        draw(&c);
        draw(&c);
        assert!(!c.counts_dirty.get(), "subsequent draws must reuse cache");
        // staging invalidates the cache
        c.set_staged(&["file_000000.rs".to_string()]);
        assert!(c.counts_dirty.get());
        draw(&c);
        assert!(!c.counts_dirty.get());
    }

    /// Flatten (building the visible list) must stay linear.
    #[test]
    fn perf_flatten_100k() {
        let (mut c, _q) = comp();
        let entries = ts::gen_status_entries(100_000, true);
        c.update(entries);
        c.expanded.clear();
        let t = Instant::now();
        c.rebuild_visible();
        let el = t.elapsed();
        assert_eq!(c.visible.len(), 100_000);
        assert!(el < Duration::from_secs(5), "rebuild_visible took {el:?}");
    }

    /// Stage-all must not do a linear entry scan per path (the old handler
    /// was O(n^2): one `entry_for_path` lookup per changed file).
    #[test]
    fn perf_stage_all_100k() {
        let (mut c, _q) = comp();
        c.update(ts::gen_status_entries(100_000, true));
        let t = Instant::now();
        c.event(&Event::Key(crossterm::event::KeyEvent::new(
            crossterm::event::KeyCode::Char('A'),
            crossterm::event::KeyModifiers::NONE,
        )))
        .unwrap();
        let el = t.elapsed();
        assert_eq!(c.staged_count(), 100_000);
        assert!(
            el < Duration::from_secs(5),
            "StageAll over 100k files took {el:?}; O(n^2) regression?"
        );
    }

    /// Toggling the flat view rebuilds the visible list (filter + sort +
    /// compact names) and must stay fast on 100k entries.
    #[test]
    fn perf_toggle_flat_100k() {
        let (mut c, _q) = comp();
        c.update(ts::gen_status_entries(100_000, true));
        let toggle = || {
            Event::Key(crossterm::event::KeyEvent::new(
                crossterm::event::KeyCode::Char('f'),
                crossterm::event::KeyModifiers::NONE,
            ))
        };
        let t = Instant::now();
        c.event(&toggle()).unwrap();
        let el = t.elapsed();
        // gen_status_entries makes every third entry 'M'
        assert!(c.is_flat());
        assert_eq!(c.visible_len(), 33_334);
        assert!(el < Duration::from_secs(5), "flat toggle(100k) took {el:?}");
        // toggling back to the tree stays fast too
        let t = Instant::now();
        c.event(&toggle()).unwrap();
        assert!(!c.is_flat());
        assert_eq!(c.visible_len(), 100_000);
        assert!(
            t.elapsed() < Duration::from_secs(5),
            "tree toggle back(100k) took {:?}",
            t.elapsed()
        );
    }

    /// Commit confirmation expands the staged set and looks up every target's
    /// status. Both used to be O(n^2) through `entry_for_path`; on a 100k
    /// working copy that froze the UI for minutes.
    #[test]
    fn perf_commit_expansion_100k() {
        let (mut c, _q) = comp();
        let entries = ts::gen_status_entries(100_000, true);
        let paths: Vec<String> = entries.iter().map(|e| e.path.clone()).collect();
        c.update(entries);
        let t = Instant::now();
        let targets = c.expanded_commit_targets(&paths);
        let el = t.elapsed();
        assert_eq!(targets.len(), 100_000);
        assert!(
            el < Duration::from_secs(5),
            "commit expansion/status lookup over 100k files took {el:?}; O(n^2) regression?"
        );
    }

    #[test]
    fn hint_state_reflects_selection_filter_and_dir_rules() {
        fn local_comp(entries: Vec<StatusEntry>) -> StatusTreeComponent {
            let q = crate::queue::Queue::new();
            let ctx = Context {
                queue: q,
                theme: Theme::default(),
            };
            let mut c = StatusTreeComponent::new(&ctx);
            c.update(entries);
            c
        }
        fn local_entry(status: char, path: &str) -> StatusEntry {
            StatusEntry {
                status,
                props_status: ' ',
                tree_conflict: ' ',
                path: path.into(),
                is_dir: std::path::Path::new(path).is_dir(),
                ..Default::default()
            }
        }
        fn local_dir(status: char, path: &str) -> StatusEntry {
            StatusEntry {
                status,
                props_status: ' ',
                tree_conflict: ' ',
                path: path.into(),
                is_dir: true,
                ..Default::default()
            }
        }
        let mut c = local_comp(vec![
            local_entry('M', "main.rs"),
            local_entry('?', "new.txt"),
            local_entry('C', "conflict.txt"),
        ]);
        c.selection = c
            .visible
            .iter()
            .position(|t| t.path == "main.rs")
            .expect("main.rs visible");
        let st = c.hint_state();
        assert!(st.has_items && st.has_selection && st.selection_is_file);
        assert!(st.selection_versioned);
        assert!(st.has_stageable);
        assert!(st.has_revert_target);
        assert!(!st.selection_conflicted && !st.selection_addable && !st.has_staged);
        assert!(!st.has_filter);

        // active filter
        c.set_filter("main".into());
        assert!(c.hint_state().has_filter);
        c.set_filter(String::new());

        // unversioned file: addable, not versioned
        c.selection = c.visible.iter().position(|t| t.path == "new.txt").unwrap();
        let st = c.hint_state();
        assert!(st.selection_addable);
        assert!(!st.selection_versioned);
        assert!(!st.has_revert_target);

        // conflicted file
        c.selection = c
            .visible
            .iter()
            .position(|t| t.path == "conflict.txt")
            .unwrap();
        assert!(c.hint_state().selection_conflicted);

        // staged set enables Staged and keeps a revert target
        c.set_staged(&["main.rs".to_string()]);
        let st = c.hint_state();
        assert!(st.has_staged);
        assert!(st.has_revert_target);

        // versioned directory without its own entry: revertable via children
        let mut cdir = local_comp(vec![local_entry('M', "src/main.rs")]);
        cdir.selection = cdir.visible.iter().position(|t| t.path == "src").unwrap();
        let st = cdir.hint_state();
        assert!(st.selection_is_dir);
        assert!(st.selection_versioned);
        assert!(!st.selection_addable);
        assert!(st.has_revert_target);

        // directory with an unversioned child is addable
        let mut c2 = local_comp(vec![local_dir(' ', "src"), local_entry('?', "src/new.rs")]);
        c2.selection = c2.visible.iter().position(|t| t.path == "src").unwrap();
        let st = c2.hint_state();
        assert!(st.selection_is_dir);
        assert!(st.selection_addable);
        assert!(st.selection_versioned);

        // unversioned directory: addable, not versioned, nothing to revert
        let mut c3 = local_comp(vec![local_dir('?', "newdir")]);
        c3.selection = c3.visible.iter().position(|t| t.path == "newdir").unwrap();
        let st = c3.hint_state();
        assert!(st.selection_is_dir);
        assert!(st.selection_addable);
        assert!(!st.selection_versioned);
        assert!(!st.has_revert_target);
    }

    /// `hint_state()` derives per-selection flags with linear scans; keep a
    /// 100k-entry working copy inside a generous budget so a future change
    /// cannot turn it into an O(n^2) path on every redraw.
    #[test]
    fn perf_hint_state_100k() {
        let (mut c, _q) = comp();
        c.update(ts::gen_status_entries(100_000, false));
        c.selection = c
            .visible
            .iter()
            .position(|t| t.path == "src")
            .expect("src dir visible");
        let t = Instant::now();
        let st = c.hint_state();
        let el = t.elapsed();
        assert!(st.has_items);
        assert!(st.has_selection);
        assert!(st.selection_is_dir);
        assert!(el < Duration::from_secs(1), "hint_state(100k) took {el:?}");
    }
}
