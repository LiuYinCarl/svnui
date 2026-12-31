//! Key bindings and key matching helpers.
//!
//! Modeled loosely on gitui's `keys` module: a central place that maps
//! crossterm key events to logical actions. Keybindings are hardcoded
//! here (no config file support yet).

use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};

/// A description of a keybinding, used for the help popup and status bar.
#[derive(Clone, Debug)]
pub struct KeyBinding {
    /// Human readable key string, e.g. "j / ↓"
    pub keys: String,
    /// What the key does
    pub description: String,
}

impl KeyBinding {
    pub fn new(keys: &'static str, description: &'static str) -> Self {
        Self {
            keys: keys.to_string(),
            description: description.to_string(),
        }
    }
}

/// Logical actions mapped from keys.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum KeyAction {
    MoveUp,
    MoveDown,
    MoveLeft,
    MoveRight,
    PageUp,
    PageDown,
    Home,
    End,
    Enter,
    Escape,
    Quit,
    ToggleStage,
    StageAll,
    UnstageAll,
    AddFiles,
    RevertFiles,
    ShowConflictDetails,
    /// Cancel the running update/switch/cleanup (`Ctrl+x`)
    CancelOperation,
    Commit,
    UpdateWc,
    /// Run `svn cleanup` — remove write locks left by an interrupted
    /// operation (`C`, app-level: the repair is working-copy-wide)
    CleanupWc,
    DiffFull,
    Blame,
    Filter,
    /// Status tab: toggle the flat view — only M/A/D files, compact paths (`f`)
    ToggleFlatView,
    /// Status tab: open the branch/target picker for `svn switch` (`s`)
    SwitchBranch,
    Refresh,
    SwitchTabStatus,
    SwitchTabLog,
    Help,
    /// Show repository / working-copy info (svn info, global)
    RepoInfo,
    Confirm,
    Deny,
    ClosePopup,
    FocusNext,
    FocusPrev,
    CommitConfirm,
    OpenRevisionDiff,
    UpdateToRevision,
    FileHistory,
    OpenFileFinder,
    ToggleMark,
    ViewCommitInfo,
    /// Log tab: pick one changed path from the selected revision (`p`)
    OpenChangedPaths,
    /// Log tab: toggle the current user's commits (`m`)
    ToggleMyCommits,
    /// File history popup: toggle `--stop-on-copy` (`c`)
    ToggleStopOnCopy,
    BlameFileFinder,
    SwitchTabPatches,
    /// Switch to the `.svnignore` editor tab (`4`)
    SwitchTabIgnore,
    /// Read-only repository browser tab (`5`)
    SwitchTabRepo,
    /// Ignore tab: save the file (Ctrl+s)
    IgnoreSave,
    /// Save the working-copy changes as a patch file (`P`, app-level)
    SavePatch,
    /// Patches tab: preview the selected patch (`p`, Enter is separate)
    PreviewPatch,
    /// Patches tab: apply the selected patch (`a`)
    ApplyPatch,
    /// Patches tab: delete the selected patch file (`d`)
    DeletePatch,
    /// File history popup: scroll the commit message down (Ctrl+d)
    DetailScrollDown,
    /// File history popup: scroll the commit message up (Ctrl+u)
    DetailScrollUp,
    /// Diff view: jump to the next file's section (`]`)
    NextDiffFile,
    /// Diff view: jump to the previous file's section (`[`)
    PrevDiffFile,
    /// Diff view: show only whitespace-only changes (`w`)
    ToggleWhitespace,
    /// Diff view: show the whole file behind the diff (`f`)
    ShowFile,
    /// Show/hide the which-key shortcut hint panel (`Ctrl+h`)
    ToggleWhichKey,
}

/// Central keybindings: every `KeyAction` maps to one or more keys.
pub fn key_match(ev: &KeyEvent, action: KeyAction) -> bool {
    match action {
        KeyAction::MoveUp => is_key(ev, KeyCode::Up) || is_key(ev, KeyCode::Char('k')),
        KeyAction::MoveDown => is_key(ev, KeyCode::Down) || is_key(ev, KeyCode::Char('j')),
        KeyAction::MoveLeft => is_key(ev, KeyCode::Left) || is_key(ev, KeyCode::Char('h')),
        KeyAction::MoveRight => is_key(ev, KeyCode::Right) || is_key(ev, KeyCode::Char('l')),
        KeyAction::PageUp => is_key(ev, KeyCode::PageUp) || is_key(ev, KeyCode::Char('K')),
        KeyAction::PageDown => is_key(ev, KeyCode::PageDown) || is_key(ev, KeyCode::Char('J')),
        KeyAction::Home => is_key(ev, KeyCode::Home) || is_key(ev, KeyCode::Char('g')),
        KeyAction::End => is_key(ev, KeyCode::End) || is_key(ev, KeyCode::Char('G')),
        KeyAction::Enter => is_key(ev, KeyCode::Enter),
        KeyAction::Escape => is_key(ev, KeyCode::Esc),
        KeyAction::Quit => {
            is_key(ev, KeyCode::Char('q'))
                || (ev.code == KeyCode::Char('c') && ev.modifiers.contains(KeyModifiers::CONTROL))
        }
        KeyAction::ToggleStage => is_key(ev, KeyCode::Char(' ')),
        KeyAction::StageAll => is_key(ev, KeyCode::Char('A')),
        KeyAction::UnstageAll => is_key(ev, KeyCode::Char('U')),
        KeyAction::AddFiles => is_key(ev, KeyCode::Char('a')),
        KeyAction::RevertFiles => is_key(ev, KeyCode::Char('r')),
        KeyAction::ShowConflictDetails => is_key(ev, KeyCode::Char('x')),
        KeyAction::CancelOperation => {
            ev.code == KeyCode::Char('x') && ev.modifiers.contains(KeyModifiers::CONTROL)
        }
        KeyAction::Commit => is_key(ev, KeyCode::Char('c')),
        KeyAction::UpdateWc => is_key(ev, KeyCode::Char('u')),
        KeyAction::CleanupWc => is_key(ev, KeyCode::Char('C')),
        KeyAction::DiffFull => is_key(ev, KeyCode::Char('d')),
        KeyAction::Blame => is_key(ev, KeyCode::Char('b')),
        KeyAction::Filter => is_key(ev, KeyCode::Char('/')),
        KeyAction::ToggleFlatView => is_key(ev, KeyCode::Char('f')),
        KeyAction::SwitchBranch => is_key(ev, KeyCode::Char('s')),
        KeyAction::Refresh => is_key(ev, KeyCode::F(5)) || is_key(ev, KeyCode::Char('R')),
        KeyAction::SwitchTabStatus => is_key(ev, KeyCode::Char('1')),
        KeyAction::SwitchTabLog => is_key(ev, KeyCode::Char('2')),
        KeyAction::SwitchTabPatches => is_key(ev, KeyCode::Char('3')),
        KeyAction::SwitchTabIgnore => is_key(ev, KeyCode::Char('4')),
        KeyAction::SwitchTabRepo => is_key(ev, KeyCode::Char('5')),
        KeyAction::IgnoreSave => {
            ev.code == KeyCode::Char('s') && ev.modifiers.contains(KeyModifiers::CONTROL)
        }
        KeyAction::Help => is_key(ev, KeyCode::Char('?')),
        KeyAction::RepoInfo => is_key(ev, KeyCode::Char('i')),
        KeyAction::Confirm => is_key(ev, KeyCode::Char('y')) || is_key(ev, KeyCode::Char('Y')),
        KeyAction::Deny => is_key(ev, KeyCode::Char('n')) || is_key(ev, KeyCode::Char('N')),
        KeyAction::ClosePopup => is_key(ev, KeyCode::Esc),
        KeyAction::FocusNext => {
            is_key(ev, KeyCode::Tab) && !ev.modifiers.contains(KeyModifiers::SHIFT)
        }
        KeyAction::FocusPrev => {
            is_key(ev, KeyCode::BackTab)
                || (is_key(ev, KeyCode::Tab) && ev.modifiers.contains(KeyModifiers::SHIFT))
        }
        KeyAction::CommitConfirm => {
            (ev.code == KeyCode::Enter
                && !ev
                    .modifiers
                    .intersects(KeyModifiers::CONTROL | KeyModifiers::ALT | KeyModifiers::SHIFT))
                || (ev.code == KeyCode::Char('s') && ev.modifiers.contains(KeyModifiers::CONTROL))
        }
        KeyAction::OpenRevisionDiff => is_key(ev, KeyCode::Enter) || is_key(ev, KeyCode::Char('d')),
        KeyAction::UpdateToRevision => is_key(ev, KeyCode::Char('o')),
        KeyAction::FileHistory => is_key(ev, KeyCode::Char('t')),
        KeyAction::OpenFileFinder => {
            ev.code == KeyCode::Char('p') && ev.modifiers.contains(KeyModifiers::CONTROL)
        }
        KeyAction::ToggleMark => is_key(ev, KeyCode::Char(' ')),
        KeyAction::ViewCommitInfo => is_key(ev, KeyCode::Char('v')),
        KeyAction::OpenChangedPaths => is_key(ev, KeyCode::Char('p')),
        KeyAction::ToggleMyCommits => is_key(ev, KeyCode::Char('m')),
        KeyAction::ToggleStopOnCopy => is_key(ev, KeyCode::Char('c')),
        // In the file finder a bare 'b' is query text, so blame uses Ctrl+b
        KeyAction::BlameFileFinder => {
            ev.code == KeyCode::Char('b') && ev.modifiers.contains(KeyModifiers::CONTROL)
        }
        KeyAction::SavePatch => is_key(ev, KeyCode::Char('P')),
        // plain 'p' is free: the file finder uses Ctrl+p
        KeyAction::PreviewPatch => is_key(ev, KeyCode::Char('p')),
        // 'a'/'d' are also AddFiles/DiffFull; the patch actions only exist
        // in the patches tab, which consumes the key before the status tab
        // would ever see it
        KeyAction::ApplyPatch => is_key(ev, KeyCode::Char('a')),
        KeyAction::DeletePatch => is_key(ev, KeyCode::Char('d')),
        // Ctrl+d/u scroll the file-history popup's message pane; plain
        // d/u are separate actions and are matched without modifiers
        // via `is_key`
        KeyAction::DetailScrollDown => {
            ev.code == KeyCode::Char('d') && ev.modifiers.contains(KeyModifiers::CONTROL)
        }
        KeyAction::DetailScrollUp => {
            ev.code == KeyCode::Char('u') && ev.modifiers.contains(KeyModifiers::CONTROL)
        }
        KeyAction::NextDiffFile => is_key(ev, KeyCode::Char(']')),
        KeyAction::PrevDiffFile => is_key(ev, KeyCode::Char('[')),
        KeyAction::ToggleWhitespace => is_key(ev, KeyCode::Char('w')),
        KeyAction::ShowFile => is_key(ev, KeyCode::Char('f')),
        // Ctrl+h: global toggle for the hint panel (intercepted at the top
        // of App::handle_input so it also works inside text inputs/popups)
        KeyAction::ToggleWhichKey => {
            ev.code == KeyCode::Char('h') && ev.modifiers.contains(KeyModifiers::CONTROL)
        }
    }
}

/// Match a single key code ignoring modifiers like SHIFT for letters,
/// but rejecting CONTROL/ALT combos (Alt+q must not quit, etc.).
fn is_key(ev: &KeyEvent, code: KeyCode) -> bool {
    ev.code == code
        && !ev
            .modifiers
            .intersects(KeyModifiers::CONTROL | KeyModifiers::ALT)
}

/// When a hint applies. The which-key panel hides hints whose condition is
/// not met by the current [`HintState`]; the predicates are deliberately
/// conservative (only clearly impossible operations are hidden).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum HintWhen {
    Always,
    /// A tree/log/patch item is selected
    Selection,
    /// The selected tree item is a file
    FileSelected,
    /// The selected tree item is a directory
    DirSelected,
    /// The selected tree item is conflicted
    ConflictSelected,
    /// The selection has something `a` can add or un-add
    AddableSelected,
    /// There is a versioned target `r` can revert
    Revertable,
    /// At least one entry can be staged (`A`)
    Stageable,
    /// The commit set is non-empty (`U`)
    Staged,
    /// A status filter is active (`Esc` clears it)
    FilterActive,
    /// The active list/tree has entries (navigation keys)
    Items,
    /// Recent commit messages are available (`Tab` in the commit input)
    CommitHistory,
    /// A cancellable update/switch/cleanup is running (`Ctrl+x`)
    Cancellable,
    /// The status-pane diff has content
    DiffContent,
    /// The `.svnignore` editor has no unsaved edits (`Ctrl+C` can quit)
    IgnoreClean,
    /// Selected tree item is under version control (not `?`)
    VersionedSelection,
    /// Selected tree item is a versioned file
    VersionedFile,
}

/// Read-only snapshot of UI state used to filter which-key hints.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct HintState {
    pub has_selection: bool,
    pub selection_is_file: bool,
    pub selection_is_dir: bool,
    pub selection_conflicted: bool,
    pub selection_addable: bool,
    pub selection_versioned: bool,
    pub has_revert_target: bool,
    pub has_stageable: bool,
    pub has_staged: bool,
    pub has_filter: bool,
    pub has_items: bool,
    pub has_commit_history: bool,
    pub cancellable_operation: bool,
    pub has_diff: bool,
    pub ignore_clean: bool,
}

impl HintState {
    /// Whether a hint guarded by `when` is available in this state.
    pub fn allows(&self, when: HintWhen) -> bool {
        match when {
            HintWhen::Always => true,
            HintWhen::Selection => self.has_selection,
            HintWhen::FileSelected => self.selection_is_file,
            HintWhen::DirSelected => self.selection_is_dir,
            HintWhen::ConflictSelected => self.selection_conflicted,
            HintWhen::AddableSelected => self.selection_addable,
            HintWhen::Revertable => self.has_revert_target,
            HintWhen::Stageable => self.has_stageable,
            HintWhen::Staged => self.has_staged,
            HintWhen::FilterActive => self.has_filter,
            HintWhen::Items => self.has_items,
            HintWhen::CommitHistory => self.has_commit_history,
            HintWhen::Cancellable => self.cancellable_operation,
            HintWhen::DiffContent => self.has_diff,
            HintWhen::IgnoreClean => self.ignore_clean,
            HintWhen::VersionedSelection => self.has_selection && self.selection_versioned,
            HintWhen::VersionedFile => {
                self.has_selection && self.selection_is_file && self.selection_versioned
            }
        }
    }
}

/// A concise shortcut label shown in the which-key panel.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct KeyHint {
    /// Human readable keys, e.g. `"space"`, `"Enter / d"`, `"Ctrl+h"`
    pub keys: &'static str,
    /// Short description shown next to the keys
    pub short: &'static str,
    /// Availability condition (filtered against [`HintState`])
    pub when: HintWhen,
}

impl KeyHint {
    const fn of(action: KeyAction, short: &'static str) -> Self {
        Self {
            keys: action_label(action),
            short,
            when: HintWhen::Always,
        }
    }

    pub(crate) const fn raw(keys: &'static str, short: &'static str) -> Self {
        Self {
            keys,
            short,
            when: HintWhen::Always,
        }
    }

    const fn when(self, when: HintWhen) -> Self {
        Self {
            keys: self.keys,
            short: self.short,
            when,
        }
    }
}

/// Canonical display key label for an action. The exhaustive match forces
/// every new `KeyAction` variant to get a label (no silent gap in the
/// which-key panel).
pub const fn action_label(action: KeyAction) -> &'static str {
    match action {
        KeyAction::MoveUp => "k / ↑",
        KeyAction::MoveDown => "j / ↓",
        KeyAction::MoveLeft => "h / ←",
        KeyAction::MoveRight => "l / →",
        KeyAction::PageUp => "PgUp / K",
        KeyAction::PageDown => "PgDn / J",
        KeyAction::Home => "g / Home",
        KeyAction::End => "G / End",
        KeyAction::Enter => "Enter",
        KeyAction::Escape => "Esc",
        KeyAction::Quit => "q / Ctrl+C",
        KeyAction::ToggleStage => "space",
        KeyAction::StageAll => "A",
        KeyAction::UnstageAll => "U",
        KeyAction::AddFiles => "a",
        KeyAction::RevertFiles => "r",
        KeyAction::ShowConflictDetails => "x",
        KeyAction::CancelOperation => "Ctrl+x",
        KeyAction::Commit => "c",
        KeyAction::UpdateWc => "u",
        KeyAction::CleanupWc => "C",
        KeyAction::DiffFull => "d",
        KeyAction::Blame => "b",
        KeyAction::Filter => "/",
        KeyAction::ToggleFlatView => "f",
        KeyAction::SwitchBranch => "s",
        KeyAction::Refresh => "F5 / R",
        KeyAction::SwitchTabStatus => "1",
        KeyAction::SwitchTabLog => "2",
        KeyAction::SwitchTabPatches => "3",
        KeyAction::SwitchTabIgnore => "4",
        KeyAction::SwitchTabRepo => "5",
        KeyAction::Help => "?",
        KeyAction::RepoInfo => "i",
        KeyAction::Confirm => "y / Y",
        KeyAction::Deny => "n / N",
        KeyAction::ClosePopup => "Esc",
        KeyAction::FocusNext => "Tab",
        KeyAction::FocusPrev => "Shift+Tab",
        KeyAction::CommitConfirm => "Enter / Ctrl+s",
        KeyAction::OpenRevisionDiff => "Enter / d",
        KeyAction::UpdateToRevision => "o",
        KeyAction::FileHistory => "t",
        KeyAction::OpenFileFinder => "Ctrl+p",
        KeyAction::ToggleMark => "space",
        KeyAction::ViewCommitInfo => "v",
        KeyAction::OpenChangedPaths => "p",
        KeyAction::ToggleMyCommits => "m",
        KeyAction::ToggleStopOnCopy => "c",
        KeyAction::BlameFileFinder => "Ctrl+b",
        KeyAction::IgnoreSave => "Ctrl+s",
        KeyAction::SavePatch => "P",
        KeyAction::PreviewPatch => "p",
        KeyAction::ApplyPatch => "a",
        KeyAction::DeletePatch => "d",
        KeyAction::DetailScrollDown => "Ctrl+d",
        KeyAction::DetailScrollUp => "Ctrl+u",
        KeyAction::NextDiffFile => "]",
        KeyAction::PrevDiffFile => "[",
        KeyAction::ToggleWhitespace => "w",
        KeyAction::ShowFile => "f",
        KeyAction::ToggleWhichKey => "Ctrl+h",
    }
}

/// The UI context whose shortcuts the which-key panel lists.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum HintContext {
    StatusTree,
    StatusDiff,
    StatusCommit,
    CommitHistory,
    LogList,
    LogDetail,
    Patches,
    IgnoreEditor,
    RepoTree,
    RepoPreview,
    PopupDiff,
    PopupBlame,
    PopupFileLog,
    PopupFileFinder,
    PopupConfirm,
    PopupMessage,
    PopupOutput,
    PopupSwitch,
    PopupLogSearch,
    PopupStatusFilter,
    PopupHelp,
    PopupChangedPaths,
}

/// Every hint context, for exhaustive tests and maintenance checks.
pub const ALL_HINT_CONTEXTS: [HintContext; 22] = [
    HintContext::StatusTree,
    HintContext::StatusDiff,
    HintContext::StatusCommit,
    HintContext::CommitHistory,
    HintContext::LogList,
    HintContext::LogDetail,
    HintContext::Patches,
    HintContext::IgnoreEditor,
    HintContext::RepoTree,
    HintContext::RepoPreview,
    HintContext::PopupDiff,
    HintContext::PopupBlame,
    HintContext::PopupFileLog,
    HintContext::PopupFileFinder,
    HintContext::PopupConfirm,
    HintContext::PopupMessage,
    HintContext::PopupOutput,
    HintContext::PopupSwitch,
    HintContext::PopupLogSearch,
    HintContext::PopupStatusFilter,
    HintContext::PopupHelp,
    HintContext::PopupChangedPaths,
];

/// One titled group of hints shown by the which-key panel.
pub struct HintGroup {
    pub title: &'static str,
    pub hints: &'static [KeyHint],
}

pub fn context_title(ctx: HintContext) -> &'static str {
    match ctx {
        HintContext::StatusTree => "Status · Files",
        HintContext::StatusDiff => "Status · Diff",
        HintContext::StatusCommit => "Status · Commit",
        HintContext::CommitHistory => "Status · Commit history",
        HintContext::LogList => "Log · Revisions",
        HintContext::LogDetail => "Log · Details",
        HintContext::Patches => "Patches",
        HintContext::IgnoreEditor => ".svnignore editor",
        HintContext::RepoTree => "Repository · Tree",
        HintContext::RepoPreview => "Repository · Preview",
        HintContext::PopupDiff => "Diff viewer",
        HintContext::PopupBlame => "Blame",
        HintContext::PopupFileLog => "File history",
        HintContext::PopupFileFinder => "File finder",
        HintContext::PopupConfirm => "Confirm",
        HintContext::PopupMessage => "Message",
        HintContext::PopupOutput => "Output",
        HintContext::PopupSwitch => "Switch working copy",
        HintContext::PopupLogSearch => "Search commits",
        HintContext::PopupStatusFilter => "Filter status files",
        HintContext::PopupHelp => "Help",
        HintContext::PopupChangedPaths => "Changed paths",
    }
}

const GLOBAL_HINTS: &[KeyHint] = &[
    KeyHint::raw("1-5", "Switch tab"),
    KeyHint::of(KeyAction::OpenFileFinder, "Find file"),
    KeyHint::of(KeyAction::SavePatch, "Save patch"),
    KeyHint::of(KeyAction::CleanupWc, "Clean up working copy"),
    KeyHint::of(KeyAction::CancelOperation, "Cancel operation").when(HintWhen::Cancellable),
    KeyHint::of(KeyAction::RepoInfo, "Repository info"),
    KeyHint::of(KeyAction::Refresh, "Refresh"),
    KeyHint::of(KeyAction::Help, "Full help"),
    KeyHint::of(KeyAction::Quit, "Quit"),
];

const STATUS_TREE_HINTS: &[KeyHint] = &[
    KeyHint::raw("j / k", "Move selection").when(HintWhen::Items),
    KeyHint::raw("g / G", "First / last").when(HintWhen::Items),
    KeyHint::raw("PgUp / PgDn", "Page up / down").when(HintWhen::Items),
    KeyHint::raw("h / l", "Collapse / expand dir").when(HintWhen::DirSelected),
    KeyHint::of(KeyAction::ToggleStage, "Stage / unstage").when(HintWhen::Selection),
    KeyHint::of(KeyAction::StageAll, "Stage all").when(HintWhen::Stageable),
    KeyHint::of(KeyAction::UnstageAll, "Unstage all").when(HintWhen::Staged),
    KeyHint::of(KeyAction::AddFiles, "Add / undo add").when(HintWhen::AddableSelected),
    KeyHint::of(KeyAction::RevertFiles, "Revert").when(HintWhen::Revertable),
    KeyHint::of(KeyAction::ShowConflictDetails, "Conflict details")
        .when(HintWhen::ConflictSelected),
    KeyHint::of(KeyAction::OpenRevisionDiff, "Diff / expand").when(HintWhen::Selection),
    KeyHint::of(KeyAction::Blame, "Blame").when(HintWhen::VersionedFile),
    KeyHint::of(KeyAction::FileHistory, "File history").when(HintWhen::VersionedSelection),
    KeyHint::of(KeyAction::Filter, "Filter files"),
    KeyHint::of(KeyAction::ToggleFlatView, "Flat view"),
    KeyHint::of(KeyAction::Escape, "Clear filter").when(HintWhen::FilterActive),
    KeyHint::of(KeyAction::Commit, "Commit"),
    KeyHint::of(KeyAction::UpdateWc, "Update"),
    KeyHint::of(KeyAction::SwitchBranch, "Switch branch"),
    KeyHint::raw("Tab / Shift+Tab", "Cycle pane focus"),
];

const STATUS_DIFF_HINTS: &[KeyHint] = &[
    KeyHint::raw("j / k", "Scroll diff").when(HintWhen::DiffContent),
    KeyHint::raw("PgUp / PgDn", "Page diff").when(HintWhen::DiffContent),
    KeyHint::raw("h / l", "Scroll horizontally").when(HintWhen::DiffContent),
    KeyHint::raw("g / G", "Top / bottom").when(HintWhen::DiffContent),
    KeyHint::of(KeyAction::ToggleWhitespace, "Whitespace only").when(HintWhen::DiffContent),
    KeyHint::of(KeyAction::ShowFile, "Whole file").when(HintWhen::FileSelected),
    KeyHint::of(KeyAction::OpenRevisionDiff, "Diff popup").when(HintWhen::FileSelected),
    KeyHint::of(KeyAction::ToggleStage, "Stage / unstage").when(HintWhen::Selection),
    KeyHint::of(KeyAction::StageAll, "Stage all").when(HintWhen::Stageable),
    KeyHint::of(KeyAction::UnstageAll, "Unstage all").when(HintWhen::Staged),
    KeyHint::of(KeyAction::AddFiles, "Add / undo add").when(HintWhen::AddableSelected),
    KeyHint::of(KeyAction::RevertFiles, "Revert").when(HintWhen::Revertable),
    KeyHint::of(KeyAction::ShowConflictDetails, "Conflict details")
        .when(HintWhen::ConflictSelected),
    KeyHint::of(KeyAction::Blame, "Blame").when(HintWhen::VersionedFile),
    KeyHint::of(KeyAction::FileHistory, "File history").when(HintWhen::VersionedSelection),
    KeyHint::of(KeyAction::ToggleFlatView, "Flat view").when(HintWhen::DirSelected),
    KeyHint::of(KeyAction::Filter, "Filter files"),
    KeyHint::of(KeyAction::Escape, "Clear filter").when(HintWhen::FilterActive),
    KeyHint::of(KeyAction::Commit, "Commit"),
    KeyHint::of(KeyAction::UpdateWc, "Update"),
    KeyHint::of(KeyAction::SwitchBranch, "Switch branch"),
    KeyHint::raw("Tab / Shift+Tab", "Cycle pane focus"),
];

const STATUS_COMMIT_HINTS: &[KeyHint] = &[
    KeyHint::of(KeyAction::CommitConfirm, "Commit"),
    KeyHint::raw("Tab", "Recent commit messages").when(HintWhen::CommitHistory),
    KeyHint::of(KeyAction::Escape, "Back to files"),
    KeyHint::raw("Shift+Tab", "Previous pane"),
    KeyHint::raw("typing", "Edit the commit message"),
    KeyHint::raw("←/→", "Move cursor"),
    KeyHint::raw("Home / End", "Line start / end"),
    KeyHint::raw("Backspace", "Delete char"),
    KeyHint::raw("F5", "Refresh"),
    KeyHint::of(KeyAction::OpenFileFinder, "Find file"),
    KeyHint::of(KeyAction::CancelOperation, "Cancel operation").when(HintWhen::Cancellable),
    KeyHint::raw("Ctrl+C", "Quit"),
];

const COMMIT_HISTORY_HINTS: &[KeyHint] = &[
    KeyHint::raw("↑ / ↓ / Tab", "Move selection"),
    KeyHint::raw("Enter", "Fill message"),
    KeyHint::raw("Esc", "Close picker"),
];

const LOG_LIST_HINTS: &[KeyHint] = &[
    KeyHint::raw("j / k", "Move selection").when(HintWhen::Items),
    KeyHint::raw("g / G", "First / last revision").when(HintWhen::Items),
    KeyHint::raw("PgUp / PgDn", "Page up / down").when(HintWhen::Items),
    KeyHint::of(KeyAction::OpenRevisionDiff, "Diff of revision").when(HintWhen::Selection),
    KeyHint::of(KeyAction::ToggleMark, "Mark / unmark").when(HintWhen::Selection),
    KeyHint::of(KeyAction::ViewCommitInfo, "Commit info").when(HintWhen::Selection),
    KeyHint::of(KeyAction::OpenChangedPaths, "Changed paths").when(HintWhen::Selection),
    KeyHint::of(KeyAction::UpdateToRevision, "Update to revision").when(HintWhen::Selection),
    KeyHint::of(KeyAction::ToggleMyCommits, "My commits"),
    KeyHint::of(KeyAction::Filter, "Search commits"),
    KeyHint::raw("Tab / Shift+Tab", "Cycle pane focus"),
    KeyHint::of(KeyAction::Escape, "Clear filter / back"),
];

const LOG_DETAIL_HINTS: &[KeyHint] = &[
    KeyHint::raw("j / k", "Scroll details").when(HintWhen::Items),
    KeyHint::raw("PgUp / PgDn", "Page details").when(HintWhen::Items),
    KeyHint::raw("g / G", "Top / bottom").when(HintWhen::Items),
    KeyHint::raw("Tab / Shift+Tab", "Back to list"),
    KeyHint::of(KeyAction::OpenRevisionDiff, "Diff of revision").when(HintWhen::Selection),
    KeyHint::of(KeyAction::ToggleMark, "Mark / unmark").when(HintWhen::Selection),
    KeyHint::of(KeyAction::ViewCommitInfo, "Commit info").when(HintWhen::Selection),
    KeyHint::of(KeyAction::OpenChangedPaths, "Changed paths").when(HintWhen::Selection),
    KeyHint::of(KeyAction::UpdateToRevision, "Update to revision").when(HintWhen::Selection),
    KeyHint::of(KeyAction::ToggleMyCommits, "My commits"),
    KeyHint::of(KeyAction::Filter, "Search commits"),
    KeyHint::of(KeyAction::Escape, "Clear filter / back"),
];

const PATCHES_HINTS: &[KeyHint] = &[
    KeyHint::raw("j / k", "Move selection").when(HintWhen::Items),
    KeyHint::raw("g / G", "First / last").when(HintWhen::Items),
    KeyHint::raw("PgUp / PgDn", "Page up / down").when(HintWhen::Items),
    KeyHint::raw("Enter / p", "Preview patch").when(HintWhen::Selection),
    KeyHint::of(KeyAction::ApplyPatch, "Apply patch").when(HintWhen::Selection),
    KeyHint::of(KeyAction::DeletePatch, "Delete patch").when(HintWhen::Selection),
    KeyHint::of(KeyAction::Escape, "Back to status"),
];

const IGNORE_HINTS: &[KeyHint] = &[
    KeyHint::of(KeyAction::IgnoreSave, "Save .svnignore"),
    KeyHint::raw("F5", "Reload from disk"),
    KeyHint::of(KeyAction::Escape, "Back to status"),
    KeyHint::raw("typing", "Edit .svnignore"),
    KeyHint::raw("Ctrl+C", "Quit").when(HintWhen::IgnoreClean),
];

const REPO_TREE_HINTS: &[KeyHint] = &[
    KeyHint::raw("j / k", "Move selection"),
    KeyHint::raw("g / G", "First / last"),
    KeyHint::raw("PgUp / PgDn", "Page up / down"),
    KeyHint::of(KeyAction::MoveLeft, "Collapse directory"),
    KeyHint::raw("l / Enter", "Expand / preview"),
    KeyHint::of(KeyAction::FileHistory, "Recent revisions"),
    KeyHint::raw("Tab / Shift+Tab", "Focus preview"),
    KeyHint::of(KeyAction::Escape, "Back to status"),
];

const REPO_PREVIEW_HINTS: &[KeyHint] = &[
    KeyHint::raw("j / k", "Scroll preview"),
    KeyHint::raw("PgUp / PgDn", "Page preview"),
    KeyHint::raw("g / G", "Top / bottom"),
    KeyHint::raw("h / l", "Scroll horizontally"),
    KeyHint::raw("Tab / Shift+Tab", "Back to tree"),
    KeyHint::raw("Enter", "Expand / preview"),
    KeyHint::of(KeyAction::FileHistory, "Recent revisions"),
    KeyHint::of(KeyAction::Escape, "Back to status"),
];

const POPUP_DIFF_HINTS: &[KeyHint] = &[
    KeyHint::raw("j / k", "Scroll"),
    KeyHint::raw("PgUp / PgDn", "Page"),
    KeyHint::raw("g / G", "Top / bottom"),
    KeyHint::raw("h / l", "Scroll horizontally"),
    KeyHint::of(KeyAction::Filter, "Search text"),
    KeyHint::raw("n / N", "Next / previous match"),
    KeyHint::raw("[ / ]", "Previous / next file"),
    KeyHint::of(KeyAction::ToggleWhitespace, "Whitespace only"),
    KeyHint::of(KeyAction::ShowFile, "Whole file"),
    KeyHint::of(KeyAction::Refresh, "Reload"),
    KeyHint::raw("Esc / q", "Close / clear search"),
];

const POPUP_BLAME_HINTS: &[KeyHint] = &[
    KeyHint::raw("j / k", "Move cursor"),
    KeyHint::raw("PgUp / PgDn", "Page"),
    KeyHint::raw("g / G", "First / last line"),
    KeyHint::raw("h / l", "Scroll horizontally"),
    KeyHint::of(KeyAction::Filter, "Search text"),
    KeyHint::raw("n / N", "Next / previous match"),
    KeyHint::raw("Enter", "Diff of line's revision"),
    KeyHint::raw("Esc / q", "Close / clear search"),
];

const POPUP_FILE_LOG_HINTS: &[KeyHint] = &[
    KeyHint::raw("j / k", "Move selection"),
    KeyHint::raw("PgUp / PgDn", "Page"),
    KeyHint::raw("g / G", "First / last"),
    KeyHint::of(KeyAction::OpenRevisionDiff, "Diff of revision"),
    KeyHint::of(KeyAction::Blame, "Blame file"),
    KeyHint::of(KeyAction::ToggleStopOnCopy, "Stop at copy"),
    KeyHint::raw("Ctrl+d / Ctrl+u", "Scroll message"),
    KeyHint::raw("Esc / q", "Close"),
];

const POPUP_FILE_FINDER_HINTS: &[KeyHint] = &[
    KeyHint::raw("typing", "Filter files"),
    KeyHint::raw("↑ / ↓", "Move selection"),
    KeyHint::raw("PgUp / PgDn", "Page"),
    KeyHint::raw("Enter", "Open file history"),
    KeyHint::of(KeyAction::BlameFileFinder, "Blame file"),
    KeyHint::raw("Backspace", "Delete char"),
    KeyHint::of(KeyAction::Escape, "Cancel"),
];

const POPUP_CONFIRM_HINTS: &[KeyHint] = &[
    KeyHint::of(KeyAction::Confirm, "Confirm"),
    KeyHint::of(KeyAction::Deny, "Deny"),
    KeyHint::raw("j / k", "Scroll message"),
    KeyHint::raw("PgUp / PgDn", "Page message"),
    KeyHint::raw("g / G", "Top / bottom"),
    KeyHint::of(KeyAction::Escape, "Cancel"),
];

const POPUP_MESSAGE_HINTS: &[KeyHint] = &[
    KeyHint::raw("j / k", "Scroll"),
    KeyHint::raw("PgUp / PgDn", "Page"),
    KeyHint::raw("g / G", "Top / bottom"),
    KeyHint::raw("other key", "Close"),
];

const POPUP_OUTPUT_HINTS: &[KeyHint] = &[
    KeyHint::raw("j / k", "Scroll"),
    KeyHint::raw("PgUp / PgDn", "Page"),
    KeyHint::raw("g / G", "Top / bottom"),
    KeyHint::raw("Esc / q / Enter", "Close"),
];

const POPUP_SWITCH_HINTS: &[KeyHint] = &[
    KeyHint::raw("typing", "Edit switch target"),
    KeyHint::raw("↑ / ↓", "Pick target"),
    KeyHint::raw("Enter", "Switch to target"),
    KeyHint::raw("Backspace", "Delete char"),
    KeyHint::of(KeyAction::Escape, "Cancel"),
];

const POPUP_LOG_SEARCH_HINTS: &[KeyHint] = &[
    KeyHint::raw("typing", "Filter loaded commits"),
    KeyHint::raw("Enter", "Search all history"),
    KeyHint::raw("Backspace", "Delete char"),
    KeyHint::of(KeyAction::Escape, "Cancel / restore"),
];

const POPUP_STATUS_FILTER_HINTS: &[KeyHint] = &[
    KeyHint::raw("typing", "Filter status files"),
    KeyHint::raw("Enter", "Keep filter"),
    KeyHint::raw("Backspace", "Delete char"),
    KeyHint::of(KeyAction::Escape, "Cancel / restore"),
];

const POPUP_HELP_HINTS: &[KeyHint] = &[
    KeyHint::raw("j / k", "Scroll"),
    KeyHint::raw("PgUp / PgDn", "Page"),
    KeyHint::raw("q / Esc / ?", "Close"),
];

const POPUP_CHANGED_PATHS_HINTS: &[KeyHint] = &[
    KeyHint::raw("j / k", "Move selection"),
    KeyHint::raw("PgUp / PgDn", "Page"),
    KeyHint::raw("g / G", "First / last"),
    KeyHint::raw("Enter", "Diff of that file"),
    KeyHint::raw("Esc / q", "Close"),
];

/// Whether `?` actually opens the full help popup in `ctx`. Only those
/// contexts may advertise it in the panel footer.
pub fn context_supports_help(ctx: HintContext) -> bool {
    matches!(
        ctx,
        HintContext::StatusTree
            | HintContext::StatusDiff
            | HintContext::LogList
            | HintContext::LogDetail
            | HintContext::Patches
            | HintContext::RepoTree
            | HintContext::RepoPreview
            | HintContext::PopupBlame
            | HintContext::PopupFileLog
    )
}

/// Hints for `ctx`, with a trailing `Global` group for contexts where
/// app-level shortcuts are reachable (text inputs and modal popups swallow
/// or reinterpret most app-level keys, so those contexts only list their own).
pub fn context_hint_groups(ctx: HintContext) -> Vec<HintGroup> {
    let (hints, with_global) = match ctx {
        HintContext::StatusTree => (STATUS_TREE_HINTS, true),
        HintContext::StatusDiff => (STATUS_DIFF_HINTS, true),
        HintContext::StatusCommit => (STATUS_COMMIT_HINTS, false),
        HintContext::CommitHistory => (COMMIT_HISTORY_HINTS, false),
        HintContext::LogList => (LOG_LIST_HINTS, true),
        HintContext::LogDetail => (LOG_DETAIL_HINTS, true),
        HintContext::Patches => (PATCHES_HINTS, true),
        HintContext::IgnoreEditor => (IGNORE_HINTS, false),
        HintContext::RepoTree => (REPO_TREE_HINTS, true),
        HintContext::RepoPreview => (REPO_PREVIEW_HINTS, true),
        HintContext::PopupDiff => (POPUP_DIFF_HINTS, false),
        HintContext::PopupBlame => (POPUP_BLAME_HINTS, false),
        HintContext::PopupFileLog => (POPUP_FILE_LOG_HINTS, false),
        HintContext::PopupFileFinder => (POPUP_FILE_FINDER_HINTS, false),
        HintContext::PopupConfirm => (POPUP_CONFIRM_HINTS, false),
        HintContext::PopupMessage => (POPUP_MESSAGE_HINTS, false),
        HintContext::PopupOutput => (POPUP_OUTPUT_HINTS, false),
        HintContext::PopupSwitch => (POPUP_SWITCH_HINTS, false),
        HintContext::PopupLogSearch => (POPUP_LOG_SEARCH_HINTS, false),
        HintContext::PopupStatusFilter => (POPUP_STATUS_FILTER_HINTS, false),
        HintContext::PopupHelp => (POPUP_HELP_HINTS, false),
        HintContext::PopupChangedPaths => (POPUP_CHANGED_PATHS_HINTS, false),
    };
    let mut groups = vec![HintGroup {
        title: context_title(ctx),
        hints,
    }];
    if with_global {
        groups.push(HintGroup {
            title: "Global",
            hints: GLOBAL_HINTS,
        });
    }
    groups
}

/// A titled section of the help popup: the bindings of one context
/// (global keys, one per tab, popup-specific keys).
pub struct KeyGroup {
    pub title: &'static str,
    pub bindings: Vec<KeyBinding>,
}

/// Build the default binding list for the help popup, grouped by the
/// context in which the keys are active.
pub fn all_binding_groups() -> Vec<KeyGroup> {
    vec![
        KeyGroup {
            title: "Global",
            bindings: vec![
                KeyBinding::new(
                    "1 / 2 / 3 / 4 / 5",
                    "Switch tab: status / log / patches / .svnignore / repository",
                ),
                KeyBinding::new(
                    "Tab / Shift+Tab",
                    "Cycle pane focus (status: tree/diff/commit, log: list/details); in the commit input Tab opens history",
                ),
                KeyBinding::new("Ctrl+p", "Fuzzy find a working-copy file"),
                KeyBinding::new("P", "Save working-copy changes as a patch file (no revert)"),
                KeyBinding::new(
                    "C",
                    "Clean up the working copy (svn cleanup: remove stale locks)",
                ),
                KeyBinding::new(
                    "Ctrl+x",
                    "Cancel the running update/switch/cleanup (asks for confirmation)",
                ),
                KeyBinding::new("F5 / R", "Refresh status / log / patch list"),
                KeyBinding::new("i", "Show repository / working-copy info (svn info)"),
                KeyBinding::new(
                    "Ctrl+h",
                    "Show the shortcuts available in the current context (which-key panel)",
                ),
                KeyBinding::new("?", "Show this help"),
                KeyBinding::new(
                    "q / Ctrl+C",
                    "Quit svnui (deferred during working-copy mutations)",
                ),
            ],
        },
        KeyGroup {
            title: "Status tab",
            bindings: vec![
                KeyBinding::new("j / ↓ / k / ↑", "Move selection"),
                KeyBinding::new(
                    "h / ← / l / →",
                    "Collapse / expand directory (an unversioned dir is read from disk)",
                ),
                KeyBinding::new("g / G", "Jump to first / last entry"),
                KeyBinding::new("PgUp / PgDn", "Page up / down"),
                KeyBinding::new("space", "Stage / unstage (toggle commit set)"),
                KeyBinding::new("A / U", "Stage all changes / unstage all"),
                KeyBinding::new(
                    "a",
                    "Add selected files (svn add); on a scheduled add ('A'): undo the add",
                ),
                KeyBinding::new(
                    "r",
                    "Revert selected files (or the whole staged set; svn revert un-schedules 'A' paths)",
                ),
                KeyBinding::new(
                    "x",
                    "Show conflict details (read-only; resolve in your editor/svn)",
                ),
                KeyBinding::new(
                    "Enter / d",
                    "Diff of selected file (Enter also expands a directory)",
                ),
                KeyBinding::new("b", "Blame file (svn blame)"),
                KeyBinding::new("t", "File history (svn log of selected file)"),
                KeyBinding::new("/", "Filter status files (popup)"),
                KeyBinding::new("f", "Toggle flat view (only M/A/D files, compact paths)"),
                KeyBinding::new("Esc", "Clear the active status filter"),
                KeyBinding::new("c", "Focus commit message / commit"),
                KeyBinding::new("Enter / Ctrl+s", "Commit (in commit input)"),
                KeyBinding::new("Tab", "Commit input: pick a recent message (yours first)"),
                KeyBinding::new("u", "Update working copy (svn update)"),
                KeyBinding::new("s", "Switch working copy to another branch (svn switch)"),
            ],
        },
        KeyGroup {
            title: "Log tab",
            bindings: vec![
                KeyBinding::new("j / ↓ / k / ↑", "Move selection"),
                KeyBinding::new("g / G", "Jump to first / last revision"),
                KeyBinding::new("PgUp / PgDn", "Page up / down"),
                KeyBinding::new("Enter / d", "Diff of selected / marked revisions"),
                KeyBinding::new("space", "Mark / unmark revision (range diff)"),
                KeyBinding::new("v", "Show full commit info"),
                KeyBinding::new(
                    "p",
                    "Pick a changed path → diff of that file at the revision",
                ),
                KeyBinding::new("o", "Update working copy to selected revision"),
                KeyBinding::new("/", "Filter loaded commits / search all history"),
                KeyBinding::new(
                    "m",
                    "Show my commits (latest 200; older 20 prefetch in the background)",
                ),
                KeyBinding::new("Tab", "Focus the details pane (j/k scroll it)"),
                KeyBinding::new(
                    "Esc",
                    "Clear filter, exit mine/search, else back to the status tab",
                ),
            ],
        },
        KeyGroup {
            title: "Patches tab",
            bindings: vec![
                KeyBinding::new("j / ↓ / k / ↑", "Move selection"),
                KeyBinding::new("g / G", "Jump to first / last patch"),
                KeyBinding::new("PgUp / PgDn", "Page up / down"),
                KeyBinding::new("Enter / p", "Preview patch (diff view)"),
                KeyBinding::new("a", "Apply patch (svn patch, confirmed)"),
                KeyBinding::new("d", "Delete patch file (confirmed)"),
                KeyBinding::new("Esc", "Back to the status tab"),
            ],
        },
        KeyGroup {
            title: "Ignore tab (.svnignore editor)",
            bindings: vec![
                KeyBinding::new("Ctrl+s", "Save .svnignore (refreshes the status filter)"),
                KeyBinding::new("F5", "Reload from disk (only with no unsaved edits)"),
                KeyBinding::new("Esc", "Back to the status tab"),
            ],
        },
        KeyGroup {
            title: "Repository tab (read-only)",
            bindings: vec![
                KeyBinding::new("j / ↓ / k / ↑", "Move selection"),
                KeyBinding::new("h / ←", "Collapse directory"),
                KeyBinding::new("l / → / Enter", "Expand directory / preview file at HEAD"),
                KeyBinding::new("t", "Show recent revisions (svn log) for the selection"),
                KeyBinding::new("Tab", "Focus the file preview (scroll with j/k/h/l)"),
                KeyBinding::new("F5 / R", "Reload the selected directory / file"),
                KeyBinding::new("Esc", "Back to the status tab"),
            ],
        },
        KeyGroup {
            title: "Popups",
            bindings: vec![
                KeyBinding::new("F5 / R", "Diff popup: reload the diff"),
                KeyBinding::new("/", "Diff / blame popup: search text (live)"),
                KeyBinding::new("n / N", "Diff / blame search: next / previous match"),
                KeyBinding::new(
                    "h / l",
                    "Diff / blame popup: scroll long lines left / right",
                ),
                KeyBinding::new(
                    "[ / ]",
                    "Diff view: previous / next file in a multi-file diff",
                ),
                KeyBinding::new("w", "Diff view: show only whitespace-only changes (toggle)"),
                KeyBinding::new(
                    "f",
                    "Diff view: show the whole file (toggle back to the diff)",
                ),
                KeyBinding::new("Enter / d", "File history: diff of the selected revision"),
                KeyBinding::new("c", "File history: toggle --stop-on-copy (branch point)"),
                KeyBinding::new("Enter", "Blame popup: diff of the cursor line's revision"),
                KeyBinding::new("Ctrl+b", "File finder: blame highlighted file"),
                KeyBinding::new("b", "File history popup: blame the file"),
                KeyBinding::new(
                    "Ctrl+d / Ctrl+u",
                    "File history popup: scroll commit message",
                ),
                KeyBinding::new(
                    "Enter / ↑ / ↓",
                    "Switch popup: confirm / pick a branch; Esc cancels",
                ),
                KeyBinding::new(
                    "Enter / ↑ / ↓",
                    "File finder: open history / move; Ctrl+b blames",
                ),
                KeyBinding::new(
                    "Enter / Esc",
                    "Status filter / log search: keep / cancel input",
                ),
                KeyBinding::new("y / n", "Confirm popup: yes / no (Esc cancels)"),
                KeyBinding::new("j / k / g / G", "Message / output popup: scroll"),
                KeyBinding::new("j / k / PgUp / PgDn", "This help: scroll"),
                KeyBinding::new("Esc", "Close popup / cancel / clear search highlights"),
            ],
        },
    ]
}

#[cfg(test)]
mod tests {
    use super::*;
    use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};

    fn key(code: KeyCode) -> KeyEvent {
        KeyEvent::new(code, KeyModifiers::NONE)
    }

    #[test]
    fn navigation_keys() {
        assert!(key_match(&key(KeyCode::Char('j')), KeyAction::MoveDown));
        assert!(key_match(&key(KeyCode::Down), KeyAction::MoveDown));
        assert!(!key_match(&key(KeyCode::Char('j')), KeyAction::MoveUp));
        assert!(key_match(&key(KeyCode::Char('k')), KeyAction::MoveUp));
        assert!(key_match(&key(KeyCode::Up), KeyAction::MoveUp));
        assert!(key_match(&key(KeyCode::Char('h')), KeyAction::MoveLeft));
        assert!(key_match(&key(KeyCode::Left), KeyAction::MoveLeft));
        assert!(key_match(&key(KeyCode::Char('l')), KeyAction::MoveRight));
        assert!(key_match(&key(KeyCode::Right), KeyAction::MoveRight));
        assert!(key_match(&key(KeyCode::PageUp), KeyAction::PageUp));
        assert!(key_match(&key(KeyCode::Char('K')), KeyAction::PageUp));
        assert!(key_match(&key(KeyCode::PageDown), KeyAction::PageDown));
        assert!(key_match(&key(KeyCode::Char('J')), KeyAction::PageDown));
        assert!(key_match(&key(KeyCode::Home), KeyAction::Home));
        assert!(key_match(&key(KeyCode::Char('g')), KeyAction::Home));
        assert!(key_match(&key(KeyCode::End), KeyAction::End));
        assert!(key_match(&key(KeyCode::Char('G')), KeyAction::End));
    }

    #[test]
    fn action_keys() {
        assert!(key_match(&key(KeyCode::Enter), KeyAction::Enter));
        assert!(key_match(&key(KeyCode::Esc), KeyAction::Escape));
        assert!(key_match(&key(KeyCode::Char('q')), KeyAction::Quit));
        assert!(!key_match(&key(KeyCode::Char('q')), KeyAction::Commit));
        assert!(key_match(&key(KeyCode::Char(' ')), KeyAction::ToggleStage));
        assert!(key_match(&key(KeyCode::Char('A')), KeyAction::StageAll));
        assert!(key_match(&key(KeyCode::Char('U')), KeyAction::UnstageAll));
        // lowercase a/u keep their own actions, no overlap with A/U
        assert!(!key_match(&key(KeyCode::Char('a')), KeyAction::StageAll));
        assert!(!key_match(&key(KeyCode::Char('u')), KeyAction::UnstageAll));
        assert!(key_match(&key(KeyCode::Char('a')), KeyAction::AddFiles));
        assert!(key_match(&key(KeyCode::Char('r')), KeyAction::RevertFiles));
        assert!(key_match(
            &key(KeyCode::Char('x')),
            KeyAction::ShowConflictDetails
        ));
        assert!(key_match(&key(KeyCode::Char('c')), KeyAction::Commit));
        assert!(key_match(&key(KeyCode::Char('u')), KeyAction::UpdateWc));
        assert!(key_match(&key(KeyCode::Char('C')), KeyAction::CleanupWc));
        // 'c' stays commit, Ctrl+C is not cleanup
        assert!(!key_match(&key(KeyCode::Char('c')), KeyAction::CleanupWc));
        assert!(!key_match(
            &KeyEvent::new(KeyCode::Char('C'), KeyModifiers::CONTROL),
            KeyAction::CleanupWc
        ));
        assert!(key_match(&key(KeyCode::Char('d')), KeyAction::DiffFull));
        assert!(key_match(&key(KeyCode::Char('b')), KeyAction::Blame));
        assert!(key_match(&key(KeyCode::Char('/')), KeyAction::Filter));
        assert!(key_match(
            &key(KeyCode::Char('f')),
            KeyAction::ToggleFlatView
        ));
        // Ctrl+f / Alt+f must not toggle the flat view
        assert!(!key_match(
            &KeyEvent::new(KeyCode::Char('f'), KeyModifiers::CONTROL),
            KeyAction::ToggleFlatView
        ));
        assert!(!key_match(
            &KeyEvent::new(KeyCode::Char('f'), KeyModifiers::ALT),
            KeyAction::ToggleFlatView
        ));
        assert!(key_match(
            &key(KeyCode::Char('w')),
            KeyAction::ToggleWhitespace
        ));
        assert!(key_match(&key(KeyCode::Char(']')), KeyAction::NextDiffFile));
        assert!(key_match(&key(KeyCode::Char('[')), KeyAction::PrevDiffFile));
        assert!(key_match(&key(KeyCode::F(5)), KeyAction::Refresh));
        assert!(key_match(&key(KeyCode::Char('R')), KeyAction::Refresh));
        assert!(key_match(
            &key(KeyCode::Char('1')),
            KeyAction::SwitchTabStatus
        ));
        assert!(key_match(&key(KeyCode::Char('2')), KeyAction::SwitchTabLog));
        assert!(key_match(&key(KeyCode::Char('?')), KeyAction::Help));
        assert!(key_match(&key(KeyCode::Char('i')), KeyAction::RepoInfo));
        assert!(key_match(&key(KeyCode::Char('y')), KeyAction::Confirm));
        assert!(key_match(&key(KeyCode::Char('Y')), KeyAction::Confirm));
        assert!(key_match(&key(KeyCode::Char('n')), KeyAction::Deny));
        assert!(key_match(&key(KeyCode::Esc), KeyAction::ClosePopup));
        assert!(key_match(
            &key(KeyCode::Char('o')),
            KeyAction::UpdateToRevision
        ));
        assert!(key_match(&key(KeyCode::Enter), KeyAction::OpenRevisionDiff));
        assert!(key_match(
            &key(KeyCode::Char('d')),
            KeyAction::OpenRevisionDiff
        ));
        assert!(key_match(&key(KeyCode::Char('t')), KeyAction::FileHistory));
        let ctrl_p = KeyEvent::new(KeyCode::Char('p'), KeyModifiers::CONTROL);
        assert!(key_match(&ctrl_p, KeyAction::OpenFileFinder));
        // plain 'p' must not open the finder
        assert!(!key_match(
            &key(KeyCode::Char('p')),
            KeyAction::OpenFileFinder
        ));
        assert!(key_match(&key(KeyCode::Char(' ')), KeyAction::ToggleMark));
        assert!(key_match(
            &key(KeyCode::Char('v')),
            KeyAction::ViewCommitInfo
        ));
        assert!(key_match(
            &key(KeyCode::Char('m')),
            KeyAction::ToggleMyCommits
        ));
        assert!(!key_match(
            &key(KeyCode::Char('M')),
            KeyAction::ToggleMyCommits
        ));
        // 'v' must not clash with other log-tab actions
        assert!(!key_match(&key(KeyCode::Char('v')), KeyAction::Blame));
        assert!(!key_match(&key(KeyCode::Char('v')), KeyAction::Quit));
        // finder blame is Ctrl+b; plain 'b' is query text there
        let ctrl_b = KeyEvent::new(KeyCode::Char('b'), KeyModifiers::CONTROL);
        assert!(key_match(&ctrl_b, KeyAction::BlameFileFinder));
        assert!(!key_match(
            &key(KeyCode::Char('b')),
            KeyAction::BlameFileFinder
        ));
        // ... and plain 'b' stays the regular blame action elsewhere
        assert!(key_match(&key(KeyCode::Char('b')), KeyAction::Blame));
        assert!(!key_match(&ctrl_b, KeyAction::Blame));
        // patch management keys
        assert!(key_match(&key(KeyCode::Char('P')), KeyAction::SavePatch));
        assert!(!key_match(&key(KeyCode::Char('p')), KeyAction::SavePatch));
        assert!(key_match(
            &key(KeyCode::Char('3')),
            KeyAction::SwitchTabPatches
        ));
        assert!(key_match(&key(KeyCode::Char('p')), KeyAction::PreviewPatch));
        assert!(key_match(&key(KeyCode::Char('a')), KeyAction::ApplyPatch));
        assert!(key_match(&key(KeyCode::Char('d')), KeyAction::DeletePatch));
        // 'p' must not clash with the finder (Ctrl+p) or the save key
        assert!(!key_match(&ctrl_p, KeyAction::PreviewPatch));
        assert!(!key_match(&ctrl_p, KeyAction::SavePatch));
        // Ctrl+h toggles the which-key panel; plain 'h' stays MoveLeft
        let ctrl_h = KeyEvent::new(KeyCode::Char('h'), KeyModifiers::CONTROL);
        assert!(key_match(&ctrl_h, KeyAction::ToggleWhichKey));
        assert!(!key_match(
            &key(KeyCode::Char('h')),
            KeyAction::ToggleWhichKey
        ));
        assert!(!key_match(&ctrl_h, KeyAction::MoveLeft));
        assert!(!key_match(&ctrl_h, KeyAction::Help));
    }

    #[test]
    fn tab_and_commit_confirm() {
        assert!(key_match(&key(KeyCode::Tab), KeyAction::FocusNext));
        let shift_tab = KeyEvent::new(KeyCode::BackTab, KeyModifiers::SHIFT);
        assert!(key_match(&shift_tab, KeyAction::FocusPrev));
        // Enter commits (no shift)
        assert!(key_match(&key(KeyCode::Enter), KeyAction::CommitConfirm));
        // Ctrl+s commits
        let ctrl_s = KeyEvent::new(KeyCode::Char('s'), KeyModifiers::CONTROL);
        assert!(key_match(&ctrl_s, KeyAction::CommitConfirm));
        // plain 's' does not
        assert!(!key_match(
            &key(KeyCode::Char('s')),
            KeyAction::CommitConfirm
        ));
        // ctrl-modified letters are rejected by plain char matches
        let ctrl_j = KeyEvent::new(KeyCode::Char('j'), KeyModifiers::CONTROL);
        assert!(!key_match(&ctrl_j, KeyAction::MoveDown));
    }

    #[test]
    fn help_lists_current_features() {
        let groups = all_binding_groups();
        let all: Vec<(&str, &str)> = groups
            .iter()
            .flat_map(|g| {
                g.bindings
                    .iter()
                    .map(|b| (b.keys.as_str(), b.description.as_str()))
            })
            .collect();
        let has = |keys: &str, needle: &str| {
            all.iter()
                .any(|(k, d)| k.contains(keys) && d.contains(needle))
        };
        // recently added features must stay documented (help went stale
        // before: the flat view and the whole-file diff `f` were missing)
        assert!(has("f", "flat view"));
        assert!(has("f", "whole file"));
        assert!(has("w", "whitespace"));
        assert!(has("C", "Clean up"));
        assert!(has("s", "Switch working copy"));
        assert!(has("Ctrl+C", "Quit"));
        assert!(has("Ctrl+p", "Fuzzy"));
        assert!(has("Ctrl+b", "blame"));
        assert!(has("y / n", "Confirm popup"));
        assert!(has("[ / ]", "previous / next file"));
        assert!(has("Ctrl+h", "shortcuts"));
    }

    #[test]
    fn modifier_hygiene() {
        // Alt+letter must not trigger bare-letter actions
        let alt_q = KeyEvent::new(KeyCode::Char('q'), KeyModifiers::ALT);
        assert!(!key_match(&alt_q, KeyAction::Quit));
        // Ctrl+C also quits (raw mode turns it into a key, not SIGINT)
        let ctrl_c = KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL);
        assert!(key_match(&ctrl_c, KeyAction::Quit));
        assert!(!key_match(&ctrl_c, KeyAction::Commit));
        let alt_c = KeyEvent::new(KeyCode::Char('c'), KeyModifiers::ALT);
        assert!(!key_match(&alt_c, KeyAction::Commit));
        // Ctrl+Enter / Alt+Enter must not commit
        let ctrl_enter = KeyEvent::new(KeyCode::Enter, KeyModifiers::CONTROL);
        assert!(!key_match(&ctrl_enter, KeyAction::CommitConfirm));
        let alt_enter = KeyEvent::new(KeyCode::Enter, KeyModifiers::ALT);
        assert!(!key_match(&alt_enter, KeyAction::CommitConfirm));
        // Shift stays tolerated for letters (caps-lock style typing)
        let shift_a = KeyEvent::new(KeyCode::Char('a'), KeyModifiers::SHIFT);
        assert!(key_match(&shift_a, KeyAction::AddFiles));
        assert!(key_match(&shift_a, KeyAction::ApplyPatch));
        let shift_d = KeyEvent::new(KeyCode::Char('d'), KeyModifiers::SHIFT);
        assert!(key_match(&shift_d, KeyAction::DiffFull));
        // Ctrl+d/u are the file-history popup's scroll keys; plain d/u
        // do not match them
        let ctrl_d = KeyEvent::new(KeyCode::Char('d'), KeyModifiers::CONTROL);
        let ctrl_u = KeyEvent::new(KeyCode::Char('u'), KeyModifiers::CONTROL);
        assert!(key_match(&ctrl_d, KeyAction::DetailScrollDown));
        assert!(key_match(&ctrl_u, KeyAction::DetailScrollUp));
        assert!(!key_match(
            &key(KeyCode::Char('d')),
            KeyAction::DetailScrollDown
        ));
        assert!(!key_match(
            &key(KeyCode::Char('u')),
            KeyAction::DetailScrollUp
        ));
        assert!(!key_match(&ctrl_d, KeyAction::DetailScrollUp));
        // ... and the Ctrl combos don't fire the plain-letter actions
        assert!(!key_match(&ctrl_d, KeyAction::DiffFull));
        assert!(!key_match(&ctrl_u, KeyAction::UpdateWc));
    }

    #[test]
    fn hint_state_gates_every_condition() {
        let none = HintState::default();
        assert!(none.allows(HintWhen::Always));
        let all_conditions = [
            HintWhen::Selection,
            HintWhen::FileSelected,
            HintWhen::DirSelected,
            HintWhen::ConflictSelected,
            HintWhen::AddableSelected,
            HintWhen::Revertable,
            HintWhen::Stageable,
            HintWhen::Staged,
            HintWhen::FilterActive,
            HintWhen::Items,
            HintWhen::CommitHistory,
            HintWhen::Cancellable,
            HintWhen::DiffContent,
            HintWhen::IgnoreClean,
            HintWhen::VersionedSelection,
            HintWhen::VersionedFile,
        ];
        for when in all_conditions {
            assert!(!none.allows(when), "{when:?}");
        }
        let all = HintState {
            has_selection: true,
            selection_is_file: true,
            selection_is_dir: true,
            selection_conflicted: true,
            selection_addable: true,
            selection_versioned: true,
            has_revert_target: true,
            has_stageable: true,
            has_staged: true,
            has_filter: true,
            has_items: true,
            has_commit_history: true,
            cancellable_operation: true,
            has_diff: true,
            ignore_clean: true,
        };
        for when in all_conditions {
            assert!(all.allows(when), "{when:?}");
        }
        // composite versioned predicates need both halves
        let dir_only = HintState {
            has_selection: true,
            selection_is_dir: true,
            selection_versioned: false,
            ..all
        };
        assert!(!dir_only.allows(HintWhen::VersionedSelection));
        assert!(!dir_only.allows(HintWhen::VersionedFile));
        let unversioned_file = HintState {
            has_selection: true,
            selection_is_file: true,
            selection_versioned: false,
            ..all
        };
        assert!(!unversioned_file.allows(HintWhen::VersionedFile));
        assert!(!unversioned_file.allows(HintWhen::VersionedSelection));
        // VersionedFile also requires an actual selection
        let no_selection = HintState {
            has_selection: false,
            selection_is_file: true,
            selection_versioned: true,
            ..all
        };
        assert!(!no_selection.allows(HintWhen::VersionedFile));
        assert!(!no_selection.allows(HintWhen::VersionedSelection));
    }

    #[test]
    fn bindings_list_is_nonempty() {
        let groups = all_binding_groups();
        assert!(groups.len() >= 5);
        for g in &groups {
            assert!(!g.title.is_empty());
            assert!(!g.bindings.is_empty());
            for b in &g.bindings {
                assert!(!b.keys.is_empty());
                assert!(!b.description.is_empty());
            }
        }
    }

    #[test]
    fn action_labels_cover_every_action() {
        // Runtime exercise of action_label (the const tables alone don't
        // count as coverage) plus a compile-time reminder to add new
        // actions here when the enum grows.
        let actions = [
            KeyAction::MoveUp,
            KeyAction::MoveDown,
            KeyAction::MoveLeft,
            KeyAction::MoveRight,
            KeyAction::PageUp,
            KeyAction::PageDown,
            KeyAction::Home,
            KeyAction::End,
            KeyAction::Enter,
            KeyAction::Escape,
            KeyAction::Quit,
            KeyAction::ToggleStage,
            KeyAction::StageAll,
            KeyAction::UnstageAll,
            KeyAction::AddFiles,
            KeyAction::RevertFiles,
            KeyAction::ShowConflictDetails,
            KeyAction::CancelOperation,
            KeyAction::Commit,
            KeyAction::UpdateWc,
            KeyAction::CleanupWc,
            KeyAction::DiffFull,
            KeyAction::Blame,
            KeyAction::Filter,
            KeyAction::ToggleFlatView,
            KeyAction::SwitchBranch,
            KeyAction::Refresh,
            KeyAction::SwitchTabStatus,
            KeyAction::SwitchTabLog,
            KeyAction::SwitchTabPatches,
            KeyAction::SwitchTabIgnore,
            KeyAction::SwitchTabRepo,
            KeyAction::Help,
            KeyAction::RepoInfo,
            KeyAction::Confirm,
            KeyAction::Deny,
            KeyAction::ClosePopup,
            KeyAction::FocusNext,
            KeyAction::FocusPrev,
            KeyAction::CommitConfirm,
            KeyAction::OpenRevisionDiff,
            KeyAction::UpdateToRevision,
            KeyAction::FileHistory,
            KeyAction::OpenFileFinder,
            KeyAction::ToggleMark,
            KeyAction::ViewCommitInfo,
            KeyAction::OpenChangedPaths,
            KeyAction::ToggleStopOnCopy,
            KeyAction::BlameFileFinder,
            KeyAction::IgnoreSave,
            KeyAction::SavePatch,
            KeyAction::PreviewPatch,
            KeyAction::ApplyPatch,
            KeyAction::DeletePatch,
            KeyAction::DetailScrollDown,
            KeyAction::DetailScrollUp,
            KeyAction::NextDiffFile,
            KeyAction::PrevDiffFile,
            KeyAction::ToggleWhitespace,
            KeyAction::ShowFile,
            KeyAction::ToggleWhichKey,
        ];
        for action in actions {
            let label = action_label(action);
            assert!(!label.is_empty(), "{action:?}");
            assert!(!label.contains('\n'), "{action:?}");
        }
        assert_eq!(action_label(KeyAction::Confirm), "y / Y");
        assert_eq!(action_label(KeyAction::Deny), "n / N");
        assert_eq!(action_label(KeyAction::ToggleWhichKey), "Ctrl+h");

        // every context exposes at least one hint, and every hint table
        // resolves to actual labels/descriptions
        for ctx in ALL_HINT_CONTEXTS {
            let groups = context_hint_groups(ctx);
            assert!(!groups.is_empty(), "{ctx:?}");
            for g in groups {
                for h in g.hints {
                    assert!(!h.keys.is_empty(), "{ctx:?}");
                    assert!(!h.short.is_empty(), "{ctx:?}");
                }
            }
        }
    }
}
