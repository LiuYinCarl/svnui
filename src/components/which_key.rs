//! Which-key shortcut hint panel: a non-modal overlay listing the
//! shortcuts available in the current context.
//!
//! The panel is triggered only by `Ctrl+h` (see `App::handle_input`); there
//! is no idle timer and no auto-hide. The next input hides it and is then
//! processed normally, so the panel never swallows a key.

use crate::keys::{
    HintContext, HintGroup, KeyHint, context_hint_groups, context_supports_help, context_title,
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
    hints: &[KeyHint],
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
            let hint = &hints[idx];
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

/// Draw the context-sensitive shortcut panel at the bottom of `area`
/// (which should already exclude the status bar row). Does nothing when
/// `area` is too small.
pub fn draw_which_key(f: &mut Frame, area: Rect, theme: &Theme, ctx: HintContext) {
    if area.width < MIN_WIDTH || area.height < MIN_HEIGHT {
        return;
    }
    let all_groups = context_hint_groups(ctx);
    let groups: Vec<&HintGroup> = all_groups.iter().filter(|g| !g.hints.is_empty()).collect();
    if groups.is_empty() {
        return;
    }
    let hints: Vec<&KeyHint> = groups.iter().flat_map(|g| g.hints.iter()).collect();

    let panel_w = area.width.saturating_sub(2).min(MAX_WIDTH);
    let inner_w = usize::from(panel_w.saturating_sub(2)).max(1);
    let key_col = hints
        .iter()
        .map(|h| display_width(h.keys))
        .max()
        .unwrap_or(1)
        .max(1);
    let max_desc = hints
        .iter()
        .map(|h| display_width(h.short))
        .max()
        .unwrap_or(1)
        .max(1);
    // Size columns from the natural description width so wider terminals
    // never truncate descriptions that a narrower one showed in full.
    let min_col = key_col + KEY_DESC_GAP + max_desc;
    let cols = ((inner_w + COL_GAP) / (min_col + COL_GAP)).clamp(1, MAX_COLS);
    let col_w = inner_w.saturating_sub(COL_GAP * (cols - 1)) / cols;
    let desc_w = col_w.saturating_sub(key_col + KEY_DESC_GAP).max(1);

    // Content rows: each group's grid rows, plus a dim group heading
    // before every group after the first (the trailing Global group).
    let full_rows: usize = groups
        .iter()
        .enumerate()
        .map(|(gi, g)| g.hints.len().div_ceil(cols) + usize::from(gi > 0))
        .sum();
    // Borders (2) + footer (1) around the content rows.
    let desired_h = full_rows + 3;
    let panel_h = desired_h.min(usize::from(area.height)).max(4);
    let inner_h = panel_h.saturating_sub(2);
    let max_content_rows = inner_h.saturating_sub(1);

    let mut lines: Vec<Line<'static>> = Vec::new();
    let mut truncated = false;
    for (gi, group) in groups.iter().enumerate() {
        if gi > 0 {
            if lines.len() >= max_content_rows {
                truncated = true;
                break;
            }
            lines.push(Line::from(Span::styled(
                format!(" {}", group.title),
                theme.dim,
            )));
        }
        let remaining = max_content_rows.saturating_sub(lines.len());
        if remaining == 0 {
            truncated = true;
            break;
        }
        let group_rows = group.hints.len().div_ceil(cols);
        if group_rows <= remaining {
            push_grid(
                &mut lines,
                group.hints,
                group_rows,
                cols,
                key_col,
                desc_w,
                theme,
            );
        } else {
            let take = (remaining * cols).min(group.hints.len());
            push_grid(
                &mut lines,
                &group.hints[..take],
                remaining,
                cols,
                key_col,
                desc_w,
                theme,
            );
            truncated = true;
            break;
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

    const CONTEXTS: [HintContext; 22] = [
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

    fn dump(ctx: HintContext) -> String {
        let theme = Theme::default();
        let t = ts::render(100, 30, |f| {
            draw_which_key(f, Rect::new(0, 0, 100, 30), &theme, ctx);
        });
        ts::dump(&t)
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
    fn draws_context_hints_and_global_group() {
        let s = dump(HintContext::StatusTree);
        assert!(s.contains("Which-key"), "{s}");
        assert!(s.contains("Status · Files"), "{s}");
        assert!(s.contains("Stage / unstage"), "{s}");
        assert!(s.contains("Tab / Shift+Tab"), "{s}");
        assert!(s.contains("Ctrl+h close"), "{s}");
        assert!(s.contains("? help"), "{s}");
        // the Global group has its own heading and follows the context
        assert!(s.contains("Global"), "{s}");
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
        for ctx in CONTEXTS {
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
            assert!(!s.contains("Quit"), "context {ctx:?}\n{s}");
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
    fn narrow_and_degenerate_terminals_are_safe() {
        let theme = Theme::default();
        // below the minimum size: nothing drawn (no panic)
        let t = ts::render(20, 5, |f| {
            draw_which_key(f, Rect::new(0, 0, 20, 5), &theme, HintContext::StatusTree);
        });
        assert!(!ts::dump(&t).contains("Which-key"));

        // tiny but valid: fewer hints fit and the footer says so; the
        // close hint wins over the lower-priority `? help` on narrow panels
        let t = ts::render(30, 6, |f| {
            draw_which_key(f, Rect::new(0, 0, 30, 6), &theme, HintContext::StatusTree);
        });
        let s = ts::dump(&t);
        assert!(s.contains("Which-key"), "{s}");
        assert!(s.contains("… more"), "{s}");
        assert!(s.contains("Ctrl+h close"), "{s}");
        assert!(!s.contains("? help"), "{s}");

        // zero-area rect is ignored
        let t = ts::render(10, 10, |f| {
            draw_which_key(f, Rect::new(0, 0, 0, 0), &theme, HintContext::StatusTree);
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
        for ctx in CONTEXTS {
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
