//! Which-key shortcut hint panel: a non-modal overlay listing the
//! shortcuts available in the current context.
//!
//! The panel is triggered only by `Ctrl+h` (see `App::handle_input`); there
//! is no idle timer and no auto-hide. The next input hides it and is then
//! processed normally, so the panel never swallows a key.

use crate::keys::{
    HintContext, HintState, KeyHint, context_hint_groups, context_supports_help, context_title,
};
use crate::strings::{MSG, TITLE};
use crate::ui::style::Theme;
use ratatui::Frame;
use ratatui::layout::Rect;
use ratatui::style::Style;
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, Borders, Clear};
use unicode_width::{UnicodeWidthChar, UnicodeWidthStr};

/// Minimum screen area the panel needs to be drawn at all.
const MIN_WIDTH: u16 = 30;
const MIN_HEIGHT: u16 = 6;
/// The panel never grows wider than this even on huge terminals.
const MAX_WIDTH: u16 = 96;
/// Upper bound on the number of key/description columns.
const MAX_COLS: usize = 4;
/// Horizontal gap between columns, in display columns.
const COL_GAP: usize = 2;
/// Gap between the key column and its description.
const KEY_DESC_GAP: usize = 2;

/// Visibility state of the which-key panel.
///
/// Deliberately stateless beyond the flag: no timers, no eligibility
/// tracking. `Ctrl+h` toggles it; any other input hides it.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct WhichKeyState {
    visible: bool,
}

impl WhichKeyState {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn toggle(&mut self) {
        self.visible = !self.visible;
    }

    pub fn hide(&mut self) {
        self.visible = false;
    }

    pub fn is_visible(&self) -> bool {
        self.visible
    }
}

fn display_width(s: &str) -> usize {
    UnicodeWidthStr::width(s)
}

/// Truncate `s` to at most `max` display columns, appending `…` when
/// something was cut. Never splits a wide (CJK) character mid-cell.
fn truncate_width(s: &str, max: usize) -> String {
    if display_width(s) <= max {
        return s.to_string();
    }
    if max == 0 {
        return String::new();
    }
    // Reserve one column for the ellipsis.
    let budget = max - 1;
    let mut out = String::new();
    let mut used = 0usize;
    for ch in s.chars() {
        let w = UnicodeWidthChar::width(ch).unwrap_or(0);
        if used + w > budget {
            break;
        }
        out.push(ch);
        used += w;
    }
    out.push('…');
    out
}

/// Fit `s` into exactly `width` display columns (truncating or padding).
fn pad_width(s: &str, width: usize) -> String {
    let mut out = truncate_width(s, width);
    let used = display_width(&out);
    if used < width {
        out.push_str(&" ".repeat(width - used));
    }
    out
}

/// Footer text that fits `width` columns. `? help` is only advertised in
/// contexts where `?` really opens the help popup; on narrow panels lower
/// priority parts are dropped first (and `Ctrl+h close` always survives
/// when there is room for it).
fn footer_text(ctx: HintContext, truncated: bool, width: usize) -> String {
    let sep = "  ·  ";
    let close = MSG.which_key_close;
    let more = MSG.which_key_more;
    let help = context_supports_help(ctx);
    let mut candidates: Vec<String> = Vec::new();
    if truncated {
        if help {
            candidates.push(format!("{more}{sep}{}{sep}{close}", MSG.which_key_help));
        }
        candidates.push(format!("{more}{sep}{close}"));
    }
    if help {
        candidates.push(format!("{}{sep}{close}", MSG.which_key_help));
    }
    candidates.push(close.to_string());
    candidates
        .into_iter()
        .find(|s| display_width(s) <= width)
        .unwrap_or_else(|| close.to_string())
}

/// Push one column-major grid of hints (which-key style: fill one column
/// top to bottom). `rows_used` is the row count used for the index layout;
/// the final column may be shorter.
fn push_grid(
    lines: &mut Vec<Line<'static>>,
    hints: &[&KeyHint],
    rows_used: usize,
    cols: usize,
    key_col: usize,
    desc_w: usize,
    theme: &Theme,
) {
    for row in 0..rows_used {
        let mut spans: Vec<Span<'static>> = Vec::new();
        for col in 0..cols {
            let idx = col * rows_used + row;
            if idx >= hints.len() {
                continue;
            }
            let hint = hints[idx];
            spans.push(Span::styled(pad_width(hint.keys, key_col), theme.info));
            spans.push(Span::raw(" ".repeat(KEY_DESC_GAP)));
            spans.push(Span::styled(pad_width(hint.short, desc_w), theme.text));
            if col + 1 < cols && (col + 1) * rows_used + row < hints.len() {
                spans.push(Span::raw(" ".repeat(COL_GAP)));
            }
        }
        lines.push(Line::from(spans));
    }
}

/// Compact flow layout for the trailing `Global` group: `key short · key
/// short · …` wrapped at item boundaries, saving the rows a full grid
/// would need while still styling keys distinctly.
fn global_flow_lines(
    title: &'static str,
    hints: &[&KeyHint],
    width: usize,
    theme: &Theme,
) -> (Vec<Line<'static>>, bool) {
    if hints.is_empty() {
        return (Vec::new(), false);
    }
    let mut truncated = false;
    let sep = "  ·  ";
    let sep_w = display_width(sep);
    let mut prefix = format!(" {}  ", title);
    if display_width(&prefix) > width {
        prefix = truncate_width(&prefix, width);
        truncated = true;
    }
    let prefix_w = display_width(&prefix);

    let mut lines: Vec<Line<'static>> = Vec::new();
    let mut spans: Vec<Span<'static>> = vec![Span::styled(prefix, theme.dim)];
    let mut cur_w = prefix_w;
    let mut has_item = false;

    for hint in hints {
        // Hard-truncate pathological items that cannot fit even on a fresh
        // line (the real strings fit at MIN_WIDTH; this only protects
        // narrower direct callers/tests).
        // Reserve at least one column for the description (plus the gap), so
        // `keys + " " + short` can never exceed `width`.
        let max_key = width.saturating_sub(2);
        let keys = if display_width(hint.keys) > max_key {
            truncated = true;
            truncate_width(hint.keys, max_key)
        } else {
            hint.keys.to_string()
        };
        let key_w = display_width(&keys);
        let short = if key_w + 1 + display_width(hint.short) > width {
            truncated = true;
            truncate_width(hint.short, width.saturating_sub(key_w + 1))
        } else {
            hint.short.to_string()
        };
        let item_w = key_w + 1 + display_width(&short);
        let need = item_w + if has_item { sep_w } else { 0 };
        // Wrap before the item when it cannot fit on the current line. An
        // empty first line keeps the dim `Global` label as its own heading.
        if cur_w > 0 && cur_w + need > width {
            lines.push(Line::from(spans));
            spans = Vec::new();
            cur_w = 0;
            has_item = false;
        }
        if has_item {
            spans.push(Span::styled(sep.to_string(), theme.dim));
            cur_w += sep_w;
        }
        spans.push(Span::styled(keys, theme.info));
        spans.push(Span::raw(" "));
        spans.push(Span::styled(short, theme.text));
        cur_w += item_w;
        has_item = true;
    }
    // `hints` is non-empty (early return above), so the loop always leaves
    // at least one item in `spans`.
    lines.push(Line::from(spans));
    (lines, truncated)
}

/// Draw the context-sensitive shortcut panel at the bottom of `area`
/// (which should already exclude the status bar row). Does nothing when
/// `area` is too small.
pub fn draw_which_key(
    f: &mut Frame,
    area: Rect,
    theme: &Theme,
    ctx: HintContext,
    state: &HintState,
) {
    if area.width < MIN_WIDTH || area.height < MIN_HEIGHT {
        return;
    }
    let all_groups = context_hint_groups(ctx);
    // Filter unavailable hints per group; keep the group indices so the
    // trailing Global group (when present) still gets its compact layout.
    let filtered: Vec<Vec<&KeyHint>> = all_groups
        .iter()
        .map(|g| {
            g.hints
                .iter()
                .filter(|h| state.allows(h.when))
                .collect::<Vec<_>>()
        })
        .collect();
    // By contract `context_hint_groups` returns the context group followed
    // by an optional `Global` group; locate them by title so a future group
    // cannot silently shift the indices.
    let global_pos = all_groups.iter().position(|g| g.title == "Global");
    let primary_pos = all_groups.iter().position(|g| g.title != "Global");
    let primary: &[&KeyHint] = primary_pos
        .and_then(|i| filtered.get(i))
        .map_or(&[], Vec::as_slice);
    let global: &[&KeyHint] = global_pos
        .and_then(|i| filtered.get(i))
        .map_or(&[], Vec::as_slice);
    let global_title = global_pos.map_or("Global", |i| all_groups[i].title);
    if primary.is_empty() && global.is_empty() {
        return;
    }

    let panel_w = area.width.saturating_sub(2).min(MAX_WIDTH);
    let inner_w = usize::from(panel_w.saturating_sub(2)).max(1);

    // Geometry for the context grid: size columns from the widest visible
    // key/description so wider terminals never truncate descriptions that
    // a narrower one showed in full.
    let (key_col, desc_w, cols, context_rows_full) = if primary.is_empty() {
        (1, 1, 1, 0)
    } else {
        let key_col = primary
            .iter()
            .map(|h| display_width(h.keys))
            .max()
            .unwrap_or(1)
            .max(1);
        let max_desc = primary
            .iter()
            .map(|h| display_width(h.short))
            .max()
            .unwrap_or(1)
            .max(1);
        let min_col = key_col + KEY_DESC_GAP + max_desc;
        let cols = ((inner_w + COL_GAP) / (min_col + COL_GAP)).clamp(1, MAX_COLS);
        let col_w = inner_w.saturating_sub(COL_GAP * (cols - 1)) / cols;
        let desc_w = col_w.saturating_sub(key_col + KEY_DESC_GAP).max(1);
        (key_col, desc_w, cols, primary.len().div_ceil(cols))
    };

    let (global_lines, global_truncated) = global_flow_lines(global_title, global, inner_w, theme);
    let full_rows = context_rows_full + global_lines.len();
    // Borders (2) + footer (1) around the content rows.
    let desired_h = full_rows + 3;
    let panel_h = desired_h.min(usize::from(area.height)).max(4);
    let max_content_rows = panel_h.saturating_sub(3);

    let mut lines: Vec<Line<'static>> = Vec::new();
    let mut grid_truncated = false;
    if !primary.is_empty() {
        if context_rows_full <= max_content_rows {
            push_grid(
                &mut lines,
                primary,
                context_rows_full,
                cols,
                key_col,
                desc_w,
                theme,
            );
        } else {
            let take = (max_content_rows * cols).min(primary.len());
            push_grid(
                &mut lines,
                &primary[..take],
                max_content_rows,
                cols,
                key_col,
                desc_w,
                theme,
            );
            grid_truncated = true;
        }
    }
    let mut truncated = grid_truncated;
    if !grid_truncated && !global_lines.is_empty() {
        let remaining = max_content_rows.saturating_sub(lines.len());
        if global_lines.len() <= remaining {
            lines.extend(global_lines.iter().cloned());
            truncated |= global_truncated;
        } else {
            if remaining > 0 {
                lines.extend(global_lines.iter().take(remaining).cloned());
            }
            truncated = true;
        }
    }
    let footer = footer_text(ctx, truncated, inner_w);
    lines.push(Line::from(Span::styled(footer, theme.dim)));

    let x = area.x + (area.width - panel_w) / 2;
    let y = area.y + area.height - panel_h as u16;
    let rect = Rect::new(x, y, panel_w, panel_h as u16);
    // Clear the cells behind the panel so the tab content does not bleed
    // through.
    f.render_widget(Clear, rect);
    let title = format!(" {} · {} ", TITLE.which_key, context_title(ctx));
    let block = Block::default()
        .borders(Borders::ALL)
        .border_style(Style::default().fg(theme.popup_border))
        .title(Line::from(Span::styled(title, theme.title_focused)));
    let inner = block.inner(rect);
    f.render_widget(block, rect);
    crate::ui::render_lines(f, inner, &lines, 0, &[]);
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::keys::HintContext;
    use crate::test_support as ts;
    use crate::ui::style::Theme;

    use crate::keys::ALL_HINT_CONTEXTS;

    /// A state where every conditioned hint is allowed; used by the
    /// layout/footer tests that care about the complete table.
    fn full_state() -> HintState {
        HintState {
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
        }
    }

    fn dump_with(ctx: HintContext, state: HintState) -> String {
        let theme = Theme::default();
        let t = ts::render(100, 30, |f| {
            draw_which_key(f, Rect::new(0, 0, 100, 30), &theme, ctx, &state);
        });
        ts::dump(&t)
    }

    fn dump(ctx: HintContext) -> String {
        dump_with(ctx, full_state())
    }

    #[test]
    fn state_toggles_and_hides() {
        let mut state = WhichKeyState::new();
        assert!(!state.is_visible());
        state.toggle();
        assert!(state.is_visible());
        state.toggle();
        assert!(!state.is_visible());
        state.toggle();
        state.hide();
        assert!(!state.is_visible());
    }

    #[test]
    fn width_helpers_handle_cjk_and_truncation() {
        assert_eq!(truncate_width("abcdef", 6), "abcdef");
        assert_eq!(truncate_width("abcdef", 4), "abc…");
        assert_eq!(truncate_width("abcdef", 1), "…");
        assert_eq!(truncate_width("abcdef", 0), "");
        // a wide char counts as two cells and is never split
        assert_eq!(truncate_width("中文ab", 3), "中…");
        assert_eq!(truncate_width("中文ab", 2), "…");
        assert_eq!(pad_width("ab", 5), "ab   ");
        assert_eq!(pad_width("中文", 5), "中文 ");
        assert_eq!(display_width("中文"), 4);
    }

    #[test]
    fn draws_context_hints_and_compact_global_group() {
        let s = dump(HintContext::StatusTree);
        assert!(s.contains("Which-key"), "{s}");
        assert!(s.contains("Status · Files"), "{s}");
        assert!(s.contains("Stage / unstage"), "{s}");
        assert!(s.contains("Tab / Shift+Tab"), "{s}");
        assert!(s.contains("Ctrl+h close"), "{s}");
        assert!(s.contains("? help"), "{s}");
        // Global is a compact flow line: the label shares a row with items
        let global_row = s
            .lines()
            .find(|l| l.contains("Global"))
            .expect("Global row");
        assert!(
            global_row.contains("Switch tab") || global_row.contains("Find file"),
            "{global_row}"
        );
        assert!(s.contains("Quit"), "{s}");
        assert!(s.contains("┌ Which-key"), "{s}");

        // popups do not add the global group (app-level keys are blocked)
        let s2 = dump(HintContext::PopupConfirm);
        assert!(s2.contains("Confirm"), "{s2}");
        assert!(s2.contains("Deny"), "{s2}");
        assert!(s2.contains("y / Y"), "{s2}");
        assert!(!s2.contains("Quit"), "{s2}");
        assert!(!s2.contains("Global"), "{s2}");
        assert!(!s2.contains("? help"), "{s2}");
        assert!(s2.contains("Ctrl+h close"), "{s2}");
    }

    #[test]
    fn footer_help_is_only_shown_where_question_mark_works() {
        for ctx in ALL_HINT_CONTEXTS {
            let s = dump(ctx);
            let has_help = s.contains("? help");
            assert_eq!(has_help, context_supports_help(ctx), "context {ctx:?}\n{s}");
            assert!(s.contains("Ctrl+h close"), "context {ctx:?}\n{s}");
        }
    }

    #[test]
    fn commits_and_ignore_editor_do_not_list_global_keys() {
        for ctx in [
            HintContext::StatusCommit,
            HintContext::CommitHistory,
            HintContext::IgnoreEditor,
        ] {
            let s = dump(ctx);
            assert!(!s.contains("Switch tab"), "context {ctx:?}\n{s}");
            assert!(!s.contains("q / Ctrl+C"), "context {ctx:?}\n{s}");
            assert!(!s.contains("? help"), "context {ctx:?}\n{s}");
        }
        let s = dump(HintContext::StatusCommit);
        assert!(s.contains("Recent commit"), "{s}");
        assert!(s.contains("Commit"), "{s}");
        let history = dump(HintContext::CommitHistory);
        assert!(history.contains("Fill message"), "{history}");
        assert!(history.contains("Close picker"), "{history}");
    }

    #[test]
    fn empty_tree_hides_unavailable_actions() {
        let s = dump_with(HintContext::StatusTree, HintState::default());
        for hidden in [
            "Stage / unstage",
            "Stage all",
            "Unstage all",
            "Add / undo add",
            "Revert",
            "Conflict details",
            "Diff / expand",
            "Blame",
            "File history",
            "Clear filter",
            "Collapse / expand dir",
            "Move selection",
            "Cancel operation",
        ] {
            assert!(!s.contains(hidden), "should hide {hidden}\n{s}");
        }
        for shown in [
            "Commit",
            "Update",
            "Switch branch",
            "Filter files",
            "Flat view",
            "Cycle pane focus",
            "Switch tab",
            "Find file",
            "Save patch",
            "Clean up working copy",
            "Repository info",
            "Refresh",
            "Full help",
            "Quit",
        ] {
            assert!(s.contains(shown), "should show {shown}\n{s}");
        }
    }

    #[test]
    fn modified_file_selection_shows_only_applicable_tree_actions() {
        let state = HintState {
            has_selection: true,
            selection_is_file: true,
            selection_versioned: true,
            has_revert_target: true,
            has_stageable: true,
            has_items: true,
            ..HintState::default()
        };
        let s = dump_with(HintContext::StatusTree, state);
        for shown in [
            "Move selection",
            "Stage / unstage",
            "Stage all",
            "Revert",
            "Diff / expand",
            "Blame",
            "File history",
            "Filter files",
            "Flat view",
            "Commit",
        ] {
            assert!(s.contains(shown), "should show {shown}\n{s}");
        }
        for hidden in [
            "Unstage all",
            "Add / undo add",
            "Conflict details",
            "Clear filter",
            "Collapse / expand dir",
            "Cancel operation",
        ] {
            assert!(!s.contains(hidden), "should hide {hidden}\n{s}");
        }

        // a conflicted selection additionally offers `x` and needs no filter
        let state = HintState {
            selection_conflicted: true,
            ..state
        };
        let s = dump_with(HintContext::StatusTree, state);
        assert!(s.contains("Conflict details"), "{s}");
    }

    #[test]
    fn unversioned_selection_hides_blame_and_history() {
        let state = HintState {
            has_selection: true,
            selection_is_file: true,
            selection_addable: true,
            selection_versioned: false,
            has_items: true,
            ..HintState::default()
        };
        let s = dump_with(HintContext::StatusTree, state);
        assert!(s.contains("Add / undo add"), "{s}");
        assert!(s.contains("Diff / expand"), "{s}");
        assert!(!s.contains("Blame"), "{s}");
        assert!(!s.contains("File history"), "{s}");
        assert!(!s.contains("Revert"), "{s}");
    }

    #[test]
    fn diff_and_dir_states_filter_their_own_hints() {
        // StatusDiff without content: no scroll/file hints, but tree
        // fallback actions still follow the selection state.
        let state = HintState {
            has_selection: true,
            selection_is_dir: true,
            selection_versioned: true,
            has_items: true,
            has_diff: false,
            has_filter: true,
            ..HintState::default()
        };
        let s = dump_with(HintContext::StatusDiff, state);
        for hidden in [
            "Scroll diff",
            "Page diff",
            "Scroll horizontally",
            "Whitespace only",
            "Whole file",
            "Blame",
            "Diff popup",
        ] {
            assert!(!s.contains(hidden), "should hide {hidden}\n{s}");
        }
        for shown in [
            "Flat view",
            "Clear filter",
            "File history",
            "Stage / unstage",
        ] {
            assert!(s.contains(shown), "should show {shown}\n{s}");
        }

        // file selection in StatusDiff: Diff popup/Whole file/Blame appear,
        // Flat view no longer does, and multi-file [ / ] is popup-only
        let file_state = HintState {
            has_selection: true,
            selection_is_file: true,
            selection_versioned: true,
            has_diff: true,
            has_items: true,
            ..HintState::default()
        };
        let s = dump_with(HintContext::StatusDiff, file_state);
        for shown in ["Diff popup", "Whole file", "Blame", "Scroll diff"] {
            assert!(s.contains(shown), "should show {shown}\n{s}");
        }
        assert!(!s.contains("Flat view"), "{s}");
        assert!(!s.contains("Previous / next file"), "{s}");

        // with diff content the viewer hints come back; Cancellable gates Ctrl+x
        let state = HintState {
            selection_is_dir: true,
            has_selection: true,
            selection_versioned: true,
            has_diff: true,
            has_items: true,
            ..HintState::default()
        };
        let s = dump_with(HintContext::StatusDiff, state);
        assert!(s.contains("Scroll diff"), "{s}");
        assert!(s.contains("Whitespace only"), "{s}");
        assert!(!s.contains("Clear filter"), "{s}");
        assert!(!s.contains("Cancel operation"), "{s}");
        let state = HintState {
            cancellable_operation: true,
            ..state
        };
        let s = dump_with(HintContext::StatusTree, state);
        assert!(s.contains("Cancel operation"), "{s}");
    }

    #[test]
    fn ignore_editor_only_lists_quit_when_clean() {
        let s = dump_with(HintContext::IgnoreEditor, HintState::default());
        assert!(!s.contains("Ctrl+C"), "{s}");
        let clean = HintState {
            ignore_clean: true,
            ..HintState::default()
        };
        let s = dump_with(HintContext::IgnoreEditor, clean);
        assert!(s.contains("Ctrl+C"), "{s}");
        assert!(s.contains("Quit"), "{s}");
    }

    #[test]
    fn global_flow_lines_fit_the_panel_width() {
        let all = full_state();
        let hints: Vec<&KeyHint> = context_hint_groups(HintContext::StatusTree)
            .last()
            .expect("global group")
            .hints
            .iter()
            .filter(|h| all.allows(h.when))
            .collect();
        let theme = Theme::default();
        for width in [26usize, 40, 60, 89, 94] {
            let (lines, truncated) = global_flow_lines("Global", &hints, width, &theme);
            assert!(!truncated, "width {width}");
            assert!(!lines.is_empty());
            for line in &lines {
                let w: usize = line.spans.iter().map(|s| display_width(&s.content)).sum();
                assert!(w <= width, "width {width} line {w}: {line:?}");
            }
            let text: String = lines
                .iter()
                .flat_map(|l| l.spans.iter().map(|s| s.content.as_ref()))
                .collect();
            for key in ["Ctrl+p", "Ctrl+x", "F5 / R", "Quit"] {
                assert!(text.contains(key), "width {width} missing {key}: {text}");
            }
        }
        // pathological narrow widths: both key and description are truncated
        // and the caller is told about it
        let long = KeyHint::raw("x", "a very long description");
        for width in [10usize, 5] {
            let (lines, truncated) = global_flow_lines("Global", &[&long], width, &theme);
            assert!(truncated, "width {width}");
            for line in &lines {
                let w: usize = line.spans.iter().map(|s| display_width(&s.content)).sum();
                assert!(w <= width, "width {width} line {w}: {line:?}");
            }
        }
        let long_key = KeyHint::raw("a-very-long-key", "desc");
        let (lines, truncated) = global_flow_lines("Global", &[&long_key], 10, &theme);
        assert!(truncated);
        for line in &lines {
            let w: usize = line.spans.iter().map(|s| display_width(&s.content)).sum();
            assert!(w <= 10, "line width {w}: {line:?}");
        }
    }

    #[test]
    fn log_patches_and_commit_hints_follow_state() {
        // empty log: navigation and revision actions are hidden
        let s = dump_with(HintContext::LogList, HintState::default());
        for hidden in [
            "Move selection",
            "Diff of revision",
            "Mark / unmark",
            "Commit info",
            "Changed paths",
            "Update to revision",
        ] {
            assert!(!s.contains(hidden), "should hide {hidden}\n{s}");
        }
        for shown in [
            "Search commits",
            "Cycle pane focus",
            "Clear filter / back",
            "Switch tab",
        ] {
            assert!(s.contains(shown), "should show {shown}\n{s}");
        }

        // empty patches list: only leaving / global keys remain
        let s = dump_with(HintContext::Patches, HintState::default());
        for hidden in [
            "Move selection",
            "Preview patch",
            "Apply patch",
            "Delete patch",
        ] {
            assert!(!s.contains(hidden), "should hide {hidden}\n{s}");
        }
        assert!(s.contains("Back to status"), "{s}");

        // commit input without history / cancellable operation
        let s = dump_with(HintContext::StatusCommit, HintState::default());
        assert!(!s.contains("Recent commit messages"), "{s}");
        assert!(!s.contains("Cancel operation"), "{s}");
        for shown in ["Commit", "Shift+Tab", "Find file", "Ctrl+C", "Refresh"] {
            assert!(s.contains(shown), "should show {shown}\n{s}");
        }
        let s = dump_with(HintContext::CommitHistory, HintState::default());
        assert!(s.contains("Fill message"), "{s}");
    }

    #[test]
    fn narrow_and_degenerate_terminals_are_safe() {
        let theme = Theme::default();
        let state = full_state();
        // below the minimum size: nothing drawn (no panic)
        let t = ts::render(20, 5, |f| {
            draw_which_key(
                f,
                Rect::new(0, 0, 20, 5),
                &theme,
                HintContext::StatusTree,
                &state,
            );
        });
        assert!(!ts::dump(&t).contains("Which-key"));

        // tiny but valid: fewer hints fit and the footer says so; the
        // close hint wins over the lower-priority `? help` on narrow panels
        let t = ts::render(30, 6, |f| {
            draw_which_key(
                f,
                Rect::new(0, 0, 30, 6),
                &theme,
                HintContext::StatusTree,
                &state,
            );
        });
        let s = ts::dump(&t);
        assert!(s.contains("Which-key"), "{s}");
        assert!(s.contains("… more"), "{s}");
        assert!(s.contains("Ctrl+h close"), "{s}");
        assert!(!s.contains("? help"), "{s}");

        // zero-area rect is ignored
        let t = ts::render(10, 10, |f| {
            draw_which_key(
                f,
                Rect::new(0, 0, 0, 0),
                &theme,
                HintContext::StatusTree,
                &state,
            );
        });
        assert!(!ts::dump(&t).contains("Which-key"));
    }

    #[test]
    fn short_contexts_use_up_to_four_columns() {
        // PopupHelp only has three short hints: they share one row.
        let s = dump(HintContext::PopupHelp);
        let row = s
            .lines()
            .find(|l| l.contains("Scroll"))
            .expect("hint row present");
        assert!(row.contains("Page"), "{row}");
        assert!(row.contains("Close"), "{row}");
    }

    #[test]
    fn every_context_has_hints_and_a_title() {
        for ctx in ALL_HINT_CONTEXTS {
            let groups = context_hint_groups(ctx);
            assert!(!groups.is_empty(), "{ctx:?}");
            assert!(!context_title(ctx).is_empty(), "{ctx:?}");
            for g in &groups {
                assert!(!g.title.is_empty(), "{ctx:?}");
                assert!(!g.hints.is_empty(), "{ctx:?}");
                for h in g.hints {
                    assert!(!h.keys.is_empty(), "{ctx:?}");
                    assert!(!h.short.is_empty(), "{ctx:?}");
                }
            }
        }
    }
}
