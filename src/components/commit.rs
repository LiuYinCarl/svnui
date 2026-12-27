//! Bottom commit bar. Text editing is delegated to the `tui-textarea`
//! crate (the same approach gitui uses), which handles wide characters
//! (CJK), grapheme-aware deletion and horizontal scrolling — so the cursor
//! stays aligned with mixed Chinese/ASCII input. Enter commits; a
//! bracketed paste may still contain newlines, so the view reserves a row
//! for the hint instead of overpainting the second text line.

use super::{Context, DrawableComponent, EventState};
use crate::keys::{KeyAction, key_match};
use crate::queue::{ConfirmAction, InternalEvent};
use crossterm::event::{Event, KeyCode, KeyModifiers};
use ratatui::Frame;
use ratatui::layout::{Constraint, Direction, Layout, Rect};
use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, Borders, Clear, Paragraph};
use tui_textarea::{CursorMove, CursorRenderMode, TextArea};
use unicode_width::{UnicodeWidthChar, UnicodeWidthStr};

/// How many recent commit messages the Tab picker lists.
pub const HISTORY_PICKER_LEN: usize = 10;

/// How many revisions the picker scans for the user's own commits before
/// filling the remaining slots with the newest messages. The app requests
/// exactly this many revisions for the initial `svn log` page, so the
/// picker and the log tab always cover the same window.
pub const HISTORY_SCAN_LEN: usize = 100;

/// Fixed width of the author column (display columns). A fixed column
/// keeps the messages aligned without letting one very long account name
/// eat the row; longer names are truncated with `…`.
const AUTHOR_COL: usize = 10;

/// One candidate for the Tab picker: a commit summary and its author.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HistoryEntry {
    pub message: String,
    pub author: String,
}

/// One row of the Tab picker.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HistoryRow {
    pub message: String,
    pub author: String,
    /// The commit was authored by the current user (see [`set_me`])
    pub own: bool,
}

pub struct CommitComponent {
    pub ctx: Context,
    /// Text editor (unicode-width aware cursor & grapheme-aware editing)
    pub textarea: TextArea<'static>,
    pub focused: bool,
    /// Status hint, e.g. "3 staged · commit all".
    pub hint: String,
    /// Scan window: the newest commit summaries with their authors
    /// (newest first, at most [`HISTORY_SCAN_LEN`] entries)
    history_raw: Vec<HistoryEntry>,
    /// The author this client commits as, when it could be determined
    me: Option<String>,
    /// The rows the picker shows: own commits first, then the newest
    /// messages filling up to [`HISTORY_PICKER_LEN`]
    history: Vec<HistoryRow>,
    /// Whether the history picker is open
    history_open: bool,
    /// Selected row in the history picker
    history_sel: usize,
}

impl CommitComponent {
    pub fn new(ctx: &Context) -> Self {
        let mut textarea = TextArea::new(vec![String::new()]);
        textarea.set_style(ctx.theme.text);
        textarea.set_cursor_style(Style::default().bg(ctx.theme.selection_bg));
        textarea.set_cursor_render_mode(CursorRenderMode::Hidden);
        Self {
            ctx: ctx.clone(),
            textarea,
            focused: false,
            hint: String::new(),
            history_raw: Vec::new(),
            me: None,
            history: Vec::new(),
            history_open: false,
            history_sel: 0,
        }
    }

    pub fn focus(&mut self) {
        self.focused = true;
        self.textarea.set_cursor_render_mode(CursorRenderMode::Cell);
    }

    pub fn unfocus(&mut self) {
        self.focused = false;
        self.history_open = false;
        self.textarea
            .set_cursor_render_mode(CursorRenderMode::Hidden);
    }

    /// Current commit message (single line).
    pub fn text(&self) -> String {
        self.textarea.lines().join("\n")
    }

    /// Clear the input (after a successful commit).
    pub fn clear(&mut self) {
        self.textarea.set_lines(vec![String::new()], (0, 0));
    }

    /// Replace the scan window from the latest `svn log` page (newest
    /// first). The picker then recomputes its own-first rows.
    pub fn set_history(&mut self, entries: Vec<HistoryEntry>) {
        self.history_raw = entries.into_iter().take(HISTORY_SCAN_LEN).collect();
        self.rebuild_history();
    }

    /// Whether the recent-messages picker is currently open (it is a
    /// modal sub-state of the commit input).
    pub fn history_picker_open(&self) -> bool {
        self.history_open
    }

    /// Whether there are any recent commit messages to pick from.
    pub fn has_history(&self) -> bool {
        !self.history.is_empty()
    }

    /// Tell the picker which author is the current user. `None` (the
    /// author could not be determined) leaves every row unmarked, i.e.
    /// the picker degrades to the plain newest-messages list.
    pub fn set_me(&mut self, me: Option<String>) {
        self.me = me.map(|m| m.trim().to_string()).filter(|m| !m.is_empty());
        self.rebuild_history();
    }

    /// The rows the picker currently shows (own first).
    pub fn history(&self) -> &[HistoryRow] {
        &self.history
    }

    /// Recompute the displayed rows from the scan window and `me`, and
    /// clamp a selection that no longer exists.
    fn rebuild_history(&mut self) {
        self.history = pick_history(&self.history_raw, self.me.as_deref(), HISTORY_PICKER_LEN);
        if self.history_sel >= self.history.len() {
            self.history_sel = self.history.len().saturating_sub(1);
        }
    }

    fn open_history_picker(&mut self) {
        if !self.history.is_empty() {
            self.history_open = true;
            self.history_sel = 0;
        }
    }

    /// Fill the input with the selected history message and close the
    /// picker. Only the message is inserted — never the author label.
    fn apply_history_selection(&mut self) {
        if let Some(row) = self.history.get(self.history_sel) {
            self.textarea.set_lines(vec![row.message.clone()], (0, 0));
            self.textarea.move_cursor(CursorMove::End);
        }
        self.history_open = false;
    }

    /// Handle a key while the history picker is open. Returns false when
    /// the picker is closed and normal editing should proceed.
    fn handle_picker_key(&mut self, k: &crossterm::event::KeyEvent) -> bool {
        if !self.history_open {
            return false;
        }
        let len = self.history.len();
        match k.code {
            KeyCode::Up => {
                self.history_sel = self.history_sel.saturating_sub(1);
            }
            // Tab without SHIFT moves the selection down; Shift+Tab
            // (reported as Tab+SHIFT by some terminals, as BackTab by
            // others) is swallowed like any other key — the picker is
            // modal — but must not move the selection
            KeyCode::Tab if !k.modifiers.contains(KeyModifiers::SHIFT) => {
                self.history_sel = (self.history_sel + 1).min(len.saturating_sub(1));
            }
            KeyCode::Down => {
                self.history_sel = (self.history_sel + 1).min(len.saturating_sub(1));
            }
            KeyCode::Enter => {
                self.apply_history_selection();
            }
            KeyCode::Esc => {
                self.history_open = false;
            }
            _ => {}
        }
        true
    }

    /// Draw the recent-messages picker floating above the commit bar.
    fn draw_history_picker(&self, f: &mut Frame, area: Rect, theme: &crate::ui::style::Theme) {
        let rows = self.history.len().min(HISTORY_PICKER_LEN) as u16;
        let height = (rows + 2).min(area.y); // keep it above the bar
        if height < 3 {
            return;
        }
        let rect = Rect::new(area.x, area.y - height, area.width, height);
        f.render_widget(Clear, rect);
        let block = Block::default()
            .borders(Borders::ALL)
            .border_style(Style::default().fg(theme.popup_border))
            .title("Recent commit messages (yours first)");
        let inner = block.inner(rect);
        f.render_widget(block, rect);
        let visible = (height - 2) as usize;
        // keep the selection inside the visible window on short terminals
        let offset = if self.history_sel >= visible {
            self.history_sel - visible + 1
        } else {
            0
        };
        // one fixed author column for every row, so messages line up
        let lines: Vec<Line> = self
            .history
            .iter()
            .skip(offset)
            .take(visible)
            .map(|row| {
                // own commits are the primary content (bright + bold),
                // other people's rows are secondary (dim)
                let style = if row.own {
                    theme.history_own
                } else {
                    theme.history_other
                };
                Line::from(vec![
                    Span::styled(author_prefix(&row.author, AUTHOR_COL), style),
                    Span::styled(row.message.clone(), style),
                ])
            })
            .collect();
        let highlights = vec![(
            self.history_sel - offset,
            Style::default()
                .bg(theme.selection_bg)
                .add_modifier(Modifier::BOLD),
        )];
        crate::ui::render_lines(f, inner, &lines, 0, &highlights);
    }
}

/// Pick the rows the Tab picker shows: the user's own commits first
/// (newest first), then the newest remaining messages, up to `cap`.
///
/// `raw` is the scan window from the latest `svn log` page (newest first),
/// so "recent" always means the same window the log tab loaded. When `me`
/// is `None` — or no commit in the window matches it — the result is the
/// plain newest-messages list the picker always showed.
fn pick_history(raw: &[HistoryEntry], me: Option<&str>, cap: usize) -> Vec<HistoryRow> {
    let is_own = |e: &HistoryEntry| matches!(me, Some(m) if e.author.trim() == m);
    let mut rows: Vec<HistoryRow> = raw
        .iter()
        .filter(|e| is_own(e))
        .take(cap)
        .map(|e| HistoryRow {
            message: e.message.clone(),
            author: e.author.clone(),
            own: true,
        })
        .collect();
    for e in raw {
        if rows.len() >= cap {
            break;
        }
        if is_own(e) {
            continue;
        }
        rows.push(HistoryRow {
            message: e.message.clone(),
            author: e.author.clone(),
            own: false,
        });
    }
    rows
}

/// Author prefix of a picker row: the name padded to `col` display
/// columns, then two separator spaces, so the messages line up.
fn author_prefix(author: &str, col: usize) -> String {
    let name = truncate_to_width(author.trim(), col);
    let pad = col.saturating_sub(UnicodeWidthStr::width(name.as_str()));
    format!("{name}{}  ", " ".repeat(pad))
}

/// Truncate `s` to at most `max` display columns, ending in `…` when
/// something was dropped (wide CJK characters count as two columns).
fn truncate_to_width(s: &str, max: usize) -> String {
    if UnicodeWidthStr::width(s) <= max {
        return s.to_string();
    }
    let mut out = String::new();
    let mut used = 0;
    for ch in s.chars() {
        let w = UnicodeWidthChar::width(ch).unwrap_or(0);
        if used + w > max.saturating_sub(1) {
            break;
        }
        out.push(ch);
        used += w;
    }
    out.push('…');
    out
}

impl DrawableComponent for CommitComponent {
    fn draw(&self, f: &mut Frame, area: Rect) -> Result<(), String> {
        let theme = &self.ctx.theme;
        let border = if self.focused {
            theme.border_focused
        } else {
            theme.border_unfocused
        };
        let block = Block::default()
            .borders(Borders::ALL)
            .border_style(Style::default().fg(border))
            .title("Commit message");
        let inner = block.inner(area);
        f.render_widget(block, area);

        // Keep the hint on its own row: drawing it over the textarea's last
        // row hid the second line of a pasted multi-line message.
        let (text_area, hint_area) = if inner.height >= 2 {
            let rows = Layout::default()
                .direction(Direction::Vertical)
                .constraints([Constraint::Min(1), Constraint::Length(1)])
                .split(inner);
            (rows[0], Some(rows[1]))
        } else {
            (inner, None)
        };

        // The textarea draws its own (unicode-width aware) cursor cell.
        f.render_widget(&self.textarea, text_area);

        if let Some(hint_area) = hint_area {
            f.render_widget(
                Paragraph::new(Line::from(Span::styled(
                    format!(
                        "[Enter] commit · [Tab] history · [Esc] cancel   {}",
                        self.hint
                    ),
                    theme.dim,
                ))),
                hint_area,
            );
        }

        // history picker: a floating list right above the commit bar
        if self.history_open && !self.history.is_empty() {
            self.draw_history_picker(f, area, theme);
        }
        Ok(())
    }

    fn event(&mut self, ev: &Event) -> Result<EventState, String> {
        if !self.focused {
            return Ok(EventState::not_consumed());
        }
        // bracketed paste: insert the pasted text verbatim (never triggers
        // commit, even when the text contains newlines)
        if let Event::Paste(text) = ev {
            self.textarea.insert_str(text);
            return Ok(EventState::consumed());
        }
        let Event::Key(k) = ev else {
            return Ok(EventState::not_consumed());
        };
        // the history picker is modal while open
        if self.handle_picker_key(k) {
            return Ok(EventState::consumed());
        }
        // Tab opens the recent-messages picker (Shift+Tab still cycles focus)
        if k.code == KeyCode::Tab && !k.modifiers.contains(KeyModifiers::SHIFT) {
            self.open_history_picker();
            return Ok(EventState::consumed());
        }
        match k.code {
            KeyCode::Char(c) => {
                if key_match(k, KeyAction::CommitConfirm) {
                    // Ctrl+s commits
                    self.ctx
                        .queue
                        .push(InternalEvent::Confirm(ConfirmAction::Commit {
                            message: self.text(),
                            paths: Vec::new(),
                        }));
                    return Ok(EventState::consumed());
                }
                // ignore control/alt combos (Ctrl+C must not insert 'c')
                if k.modifiers
                    .intersects(KeyModifiers::CONTROL | KeyModifiers::ALT)
                {
                    return Ok(EventState::not_consumed());
                }
                self.textarea.insert_char(c);
            }
            KeyCode::Enter => {
                // same check as the Char branch: Shift+Enter must not commit
                if key_match(k, KeyAction::CommitConfirm) {
                    self.ctx
                        .queue
                        .push(InternalEvent::Confirm(ConfirmAction::Commit {
                            message: self.text(),
                            paths: Vec::new(),
                        }));
                }
            }
            KeyCode::Backspace => {
                self.textarea.delete_char();
            }
            KeyCode::Left => self.textarea.move_cursor(CursorMove::Back),
            KeyCode::Right => self.textarea.move_cursor(CursorMove::Forward),
            KeyCode::Home => self.textarea.move_cursor(CursorMove::Head),
            KeyCode::End => self.textarea.move_cursor(CursorMove::End),
            KeyCode::Esc => {
                self.unfocus();
            }
            _ => return Ok(EventState::not_consumed()),
        }
        Ok(EventState::consumed())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::queue::{ConfirmAction, InternalEvent};
    use crate::test_support as ts;
    use crate::ui::style::Theme;

    fn ev(code: KeyCode) -> Event {
        Event::Key(crossterm::event::KeyEvent::new(
            code,
            crossterm::event::KeyModifiers::NONE,
        ))
    }

    fn comp() -> (CommitComponent, crate::queue::Queue) {
        let q = crate::queue::Queue::new();
        let ctx = Context {
            queue: q.clone(),
            theme: Theme::default(),
        };
        (CommitComponent::new(&ctx), q)
    }

    fn type_text(c: &mut CommitComponent, s: &str) {
        for ch in s.chars() {
            c.event(&ev(KeyCode::Char(ch))).unwrap();
        }
    }

    /// One picker candidate.
    fn entry(message: &str, author: &str) -> HistoryEntry {
        HistoryEntry {
            message: message.to_string(),
            author: author.to_string(),
        }
    }

    /// History entries, e.g. `hist(&[("msg", "alice")])`.
    fn hist(items: &[(&str, &str)]) -> Vec<HistoryEntry> {
        items.iter().map(|(m, a)| entry(m, a)).collect()
    }

    /// Render the component and locate the cursor cell (the cell carrying the
    /// selection-bg cursor style drawn by tui-textarea).
    fn cursor_cell_x(c: &CommitComponent, w: u16, h: u16) -> u16 {
        let theme = &c.ctx.theme;
        let t = ts::render(w, h, |f| {
            c.draw(f, Rect::new(0, 0, w, h)).unwrap();
        });
        let buf = t.backend().buffer();
        for y in 0..h {
            for x in 0..w {
                if buf[(x, y)].bg == theme.selection_bg {
                    return x;
                }
            }
        }
        panic!("cursor cell not found in buffer");
    }

    #[test]
    fn typing_and_editing() {
        let (mut c, _q) = comp();
        c.focus();
        type_text(&mut c, "fix: bug");
        assert_eq!(c.text(), "fix: bug");
        // move left 3 and insert
        for _ in 0..3 {
            c.event(&ev(KeyCode::Left)).unwrap();
        }
        c.event(&ev(KeyCode::Char('X'))).unwrap();
        assert_eq!(c.text(), "fix: Xbug");
        // backspace removes the X
        c.event(&ev(KeyCode::Backspace)).unwrap();
        assert_eq!(c.text(), "fix: bug");
        // home/end move the cursor
        c.event(&ev(KeyCode::Home)).unwrap();
        c.event(&ev(KeyCode::Char('!'))).unwrap();
        assert_eq!(c.text(), "!fix: bug");
        c.event(&ev(KeyCode::End)).unwrap();
        c.event(&ev(KeyCode::Char('!'))).unwrap();
        assert_eq!(c.text(), "!fix: bug!");
    }

    /// Regression test for the reported bug: with Chinese (double-width)
    /// input the terminal cursor must land on the correct *cell*, not on the
    /// character index.
    #[test]
    fn cjk_cursor_aligns_to_cells() {
        let (mut c, _q) = comp();
        c.focus();
        type_text(&mut c, "中文ab");
        // move cursor 2 left → after "中文"
        c.event(&ev(KeyCode::Left)).unwrap();
        c.event(&ev(KeyCode::Left)).unwrap();
        // screen x = border(1) + cells of "中文"(4) = 5
        assert_eq!(
            cursor_cell_x(&c, 30, 3),
            5,
            "cursor after '中文' must be at cell 5"
        );
        // type another char: it lands between 中文 and ab
        c.event(&ev(KeyCode::Char('c'))).unwrap();
        assert_eq!(c.text(), "中文cab");
        // cursor now after "中文c": cells = 4 + 1 → x = 6
        assert_eq!(cursor_cell_x(&c, 30, 3), 6);
        // end of line: cells = width("中文cab") = 2+2+1+1+1 = 7 → x = 8
        c.event(&ev(KeyCode::End)).unwrap();
        assert_eq!(cursor_cell_x(&c, 30, 3), 8);
    }

    /// Mixed ascii + CJK: cursor after "ab" (ascii) vs after "中文".
    #[test]
    fn cjk_cursor_mixed_width() {
        let (mut c, _q) = comp();
        c.focus();
        type_text(&mut c, "ab中文");
        // cursor at end: cells = 1+1+2+2 = 6 → x = 7
        assert_eq!(cursor_cell_x(&c, 30, 3), 7);
        // backspace removes "文" → "ab中"; cursor after 中:
        // x = border(1) + cells("ab中" = 4) = 5
        c.event(&ev(KeyCode::Backspace)).unwrap();
        assert_eq!(c.text(), "ab中");
        assert_eq!(cursor_cell_x(&c, 30, 3), 5);
    }

    /// A single CJK char is one scalar: one backspace removes it entirely
    /// (this is what matters for Chinese commit messages).
    #[test]
    fn backspace_deletes_whole_cjk_char() {
        let (mut c, _q) = comp();
        c.focus();
        type_text(&mut c, "中a");
        c.event(&ev(KeyCode::Backspace)).unwrap();
        assert_eq!(c.text(), "中");
        c.event(&ev(KeyCode::Backspace)).unwrap();
        assert_eq!(c.text(), "");
    }

    /// Multi-scalar emoji clusters delete scalar-by-scalar in this version
    /// of tui-textarea; ensure repeated backspaces never panic or corrupt.
    #[test]
    fn backspace_handles_multi_scalar_emoji() {
        let (mut c, _q) = comp();
        c.focus();
        type_text(&mut c, "👨‍👩‍👧");
        assert_eq!(c.text().chars().count(), 5); // 3 emoji scalars + 2 ZWJ
        for _ in 0..5 {
            c.event(&ev(KeyCode::Backspace)).unwrap();
        }
        assert_eq!(c.text(), "");
    }

    #[test]
    fn enter_pushes_commit_confirm() {
        let (mut c, q) = comp();
        c.focus();
        type_text(&mut c, "修复 bug");
        c.event(&ev(KeyCode::Enter)).unwrap();
        match q.pop() {
            Some(InternalEvent::Confirm(ConfirmAction::Commit { message, paths })) => {
                assert_eq!(message, "修复 bug");
                assert!(paths.is_empty());
            }
            other => panic!("unexpected {other:?}"),
        }
    }

    #[test]
    fn modifier_keys_do_not_insert_or_commit() {
        let (mut c, q) = comp();
        c.focus();
        // Ctrl+C is not text input
        let ctrl_c = Event::Key(crossterm::event::KeyEvent::new(
            KeyCode::Char('c'),
            crossterm::event::KeyModifiers::CONTROL,
        ));
        let state = c.event(&ctrl_c).unwrap();
        assert!(!state.consumed);
        assert_eq!(c.text(), "");
        // Shift+Enter does not commit
        let shift_enter = Event::Key(crossterm::event::KeyEvent::new(
            KeyCode::Enter,
            crossterm::event::KeyModifiers::SHIFT,
        ));
        let state = c.event(&shift_enter).unwrap();
        assert!(state.consumed);
        assert!(q.pop().is_none(), "Shift+Enter must not commit");
        // plain Enter still commits
        c.event(&ev(KeyCode::Enter)).unwrap();
        assert!(matches!(
            q.pop(),
            Some(InternalEvent::Confirm(ConfirmAction::Commit { .. }))
        ));
    }

    #[test]
    fn ctrl_s_pushes_commit_confirm() {
        let (mut c, q) = comp();
        c.focus();
        type_text(&mut c, "fix something");
        let ctrl_s = Event::Key(crossterm::event::KeyEvent::new(
            KeyCode::Char('s'),
            crossterm::event::KeyModifiers::CONTROL,
        ));
        let state = c.event(&ctrl_s).unwrap();
        assert!(state.consumed);
        match q.pop() {
            Some(InternalEvent::Confirm(ConfirmAction::Commit { message, paths })) => {
                assert_eq!(message, "fix something");
                assert!(paths.is_empty());
            }
            other => panic!("unexpected {other:?}"),
        }
        // the 's' was not inserted as text
        assert_eq!(c.text(), "fix something");
    }

    #[test]
    fn history_picker_swallows_char_keys() {
        let (mut c, q) = comp();
        c.focus();
        c.set_history(hist(&[("one", "alice"), ("two", "bob")]));
        c.event(&ev(KeyCode::Tab)).unwrap();
        // while the picker is open, plain chars neither insert text nor
        // reach the commit shortcuts — the picker is modal
        let state = c.event(&ev(KeyCode::Char('x'))).unwrap();
        assert!(state.consumed);
        assert_eq!(c.text(), "");
        let ctrl_s = Event::Key(crossterm::event::KeyEvent::new(
            KeyCode::Char('s'),
            crossterm::event::KeyModifiers::CONTROL,
        ));
        let state = c.event(&ctrl_s).unwrap();
        assert!(state.consumed);
        assert!(q.pop().is_none(), "picker must not leak a commit event");
        // after Esc closes the picker, typing works again
        c.event(&ev(KeyCode::Esc)).unwrap();
        c.event(&ev(KeyCode::Char('x'))).unwrap();
        assert_eq!(c.text(), "x");
    }

    #[test]
    fn picker_shift_tab_does_not_move_selection() {
        let (mut c, _q) = comp();
        c.focus();
        c.set_history(hist(&[
            ("one", "alice"),
            ("two", "alice"),
            ("three", "alice"),
        ]));
        c.event(&ev(KeyCode::Tab)).unwrap();
        // plain Tab moves the selection down
        c.event(&ev(KeyCode::Tab)).unwrap();
        assert_eq!(c.history_sel, 1);
        // Shift+Tab reported as Tab+SHIFT must not move the selection
        let shift_tab = Event::Key(crossterm::event::KeyEvent::new(
            KeyCode::Tab,
            crossterm::event::KeyModifiers::SHIFT,
        ));
        let state = c.event(&shift_tab).unwrap();
        assert!(state.consumed, "the picker is modal");
        assert_eq!(c.history_sel, 1);
        // the BackTab encoding is swallowed without moving too
        let state = c.event(&ev(KeyCode::BackTab)).unwrap();
        assert!(state.consumed);
        assert_eq!(c.history_sel, 1);
        // Shift+Tab when the picker is closed still cycles focus (the
        // open branch rejects it, so it is not consumed here)
        c.event(&ev(KeyCode::Esc)).unwrap();
        let state = c.event(&shift_tab).unwrap();
        assert!(!state.consumed);
    }

    #[test]
    fn set_history_keeps_the_scan_window_but_lists_picker_len() {
        let (mut c, _q) = comp();
        c.set_history((0..250).map(|i| entry(&format!("m{i}"), "alice")).collect());
        // the scan window is capped at 100, the visible list at 10
        assert_eq!(c.history_raw.len(), HISTORY_SCAN_LEN);
        assert_eq!(c.history.len(), HISTORY_PICKER_LEN);
        assert_eq!(c.history.last().unwrap().message, "m9");
        // a stale selection beyond the new (shorter) history is clamped
        c.focus();
        c.event(&ev(KeyCode::Tab)).unwrap();
        for _ in 0..9 {
            c.event(&ev(KeyCode::Down)).unwrap();
        }
        assert_eq!(c.history_sel, 9);
        c.set_history(hist(&[("a", "alice"), ("b", "alice"), ("c", "alice")]));
        assert_eq!(c.history_sel, 2);
        // Enter now fills the clamped selection, not an out-of-range one
        c.event(&ev(KeyCode::Enter)).unwrap();
        assert_eq!(c.text(), "c");
    }

    #[test]
    fn own_commits_come_first_then_the_newest_others() {
        let (mut c, _q) = comp();
        // newest first, as `svn log` returns them
        c.set_history(hist(&[
            ("bob: newest", "bob"),
            ("mine: one", "alice"),
            ("bob: older", "bob"),
            ("mine: two", "alice"),
        ]));
        c.set_me(Some("alice".into()));
        let rows = c.history();
        assert_eq!(
            rows.iter().map(|r| r.message.as_str()).collect::<Vec<_>>(),
            vec!["mine: one", "mine: two", "bob: newest", "bob: older"]
        );
        assert_eq!(
            rows.iter().map(|r| r.own).collect::<Vec<_>>(),
            vec![true, true, false, false]
        );
    }

    #[test]
    fn fewer_own_commits_are_filled_with_the_newest_others() {
        let (mut c, _q) = comp();
        // 100-revision window, only two commits are alice's
        let raw: Vec<HistoryEntry> = (0..HISTORY_SCAN_LEN)
            .map(|i| {
                let author = if i == 40 || i == 90 { "alice" } else { "bob" };
                entry(&format!("c{i}"), author)
            })
            .collect();
        c.set_history(raw);
        c.set_me(Some("alice".into()));
        let rows = c.history();
        assert_eq!(rows.len(), HISTORY_PICKER_LEN);
        assert_eq!(rows[0].message, "c40");
        assert_eq!(rows[1].message, "c90");
        // filled with the newest others, in log order
        assert_eq!(rows[2].message, "c0");
        assert_eq!(rows[9].message, "c7");
        assert!(rows[2..].iter().all(|r| !r.own));
    }

    #[test]
    fn ten_own_commits_leave_no_room_for_others() {
        let (mut c, _q) = comp();
        let raw: Vec<HistoryEntry> = (0..30)
            .map(|i| {
                let author = if i % 3 == 0 { "alice" } else { "bob" };
                entry(&format!("c{i}"), author)
            })
            .collect();
        c.set_history(raw);
        c.set_me(Some("alice".into()));
        let rows = c.history();
        assert_eq!(rows.len(), HISTORY_PICKER_LEN);
        assert!(rows.iter().all(|r| r.own), "{rows:?}");
        assert_eq!(rows[9].message, "c27");
    }

    #[test]
    fn unknown_author_keeps_the_plain_newest_list() {
        let (mut c, _q) = comp();
        c.set_history(hist(&[("newest", "bob"), ("older", "carol")]));
        // no author known: nothing is marked as own
        c.set_me(None);
        assert_eq!(
            c.history()
                .iter()
                .map(|r| (r.message.as_str(), r.own))
                .collect::<Vec<_>>(),
            vec![("newest", false), ("older", false)]
        );
        // an author that never committed in the window behaves the same
        c.set_me(Some("dave".into()));
        assert!(c.history().iter().all(|r| !r.own));
        // a blank author is treated as unknown, not as a match
        c.set_me(Some("   ".into()));
        assert!(c.history().iter().all(|r| !r.own));
    }

    #[test]
    fn authors_are_compared_after_trimming() {
        let (mut c, _q) = comp();
        c.set_history(hist(&[("mine", " alice ")]));
        c.set_me(Some("alice".into()));
        assert!(c.history()[0].own);
        c.set_history(hist(&[("mine", "alice")]));
        c.set_me(Some(" alice ".into()));
        assert!(c.history()[0].own);
    }

    #[test]
    fn selecting_a_row_fills_the_message_only() {
        let (mut c, _q) = comp();
        c.focus();
        c.set_history(hist(&[("fix: the bug", "alice")]));
        c.set_me(Some("alice".into()));
        c.event(&ev(KeyCode::Tab)).unwrap();
        c.event(&ev(KeyCode::Enter)).unwrap();
        // the author label is a display-only column
        assert_eq!(c.text(), "fix: the bug");
        assert!(!c.text().contains("alice"));
    }

    #[test]
    fn picker_draws_own_and_other_rows_in_their_own_colors() {
        let (mut c, _q) = comp();
        c.focus();
        c.set_history(hist(&[("mine msg", "alice"), ("their msg", "bob")]));
        c.set_me(Some("alice".into()));
        c.event(&ev(KeyCode::Tab)).unwrap();
        // bar at y=6 with 3 rows of picker above it
        let t = ts::render(40, 10, |f| {
            c.draw(f, Rect::new(0, 6, 40, 3)).unwrap();
        });
        let buf = t.backend().buffer();
        let theme = Theme::default();
        // rows start under the picker's top border, author first
        assert_eq!(buf[(1, 3)].symbol(), "a");
        assert_eq!(buf[(1, 3)].fg, theme.history_own.fg.unwrap());
        assert_eq!(buf[(1, 4)].symbol(), "b");
        assert_eq!(buf[(1, 4)].fg, theme.history_other.fg.unwrap());
        // the author column is fixed at AUTHOR_COL (10) display columns,
        // so both messages start at the same x (1 + 10 + 2)
        assert_eq!(buf[(13, 3)].symbol(), "m");
        assert_eq!(buf[(13, 4)].symbol(), "t");
        let s = ts::dump(&t);
        assert!(s.contains("alice       mine msg"), "{s}");
        assert!(s.contains("bob         their msg"), "{s}");
    }

    #[test]
    fn long_author_names_are_truncated_to_the_column_width() {
        let (mut c, _q) = comp();
        c.focus();
        c.set_history(hist(&[("msg", "a-very-long-account-name")]));
        c.set_me(Some("a-very-long-account-name".into()));
        c.event(&ev(KeyCode::Tab)).unwrap();
        let t = ts::render(40, 10, |f| {
            c.draw(f, Rect::new(0, 6, 40, 3)).unwrap();
        });
        let s = ts::dump(&t);
        // capped at AUTHOR_COL (10) columns with an ellipsis, so the
        // message stays on screen
        assert!(s.contains("a-very-lo…  msg"), "{s}");
    }

    #[test]
    fn picker_survives_a_narrow_bar_and_wide_text() {
        let (mut c, _q) = comp();
        c.focus();
        c.set_history(hist(&[("很长的提交信息很长", "alice")]));
        c.set_me(Some("alice".into()));
        c.event(&ev(KeyCode::Tab)).unwrap();
        // 18 columns: the fixed author column plus the first message chars
        // fit; the rest is clipped at the right edge, never wrapped onto
        // the commit bar or pressed into the border
        let t = ts::render(18, 9, |f| {
            c.draw(f, Rect::new(0, 4, 18, 4)).unwrap();
        });
        let s = ts::dump(&t);
        assert!(s.contains("alice"), "{s}");
        assert!(s.contains("很"), "{s}");
        assert!(s.contains("[Enter]"), "{s}");
    }

    #[test]
    fn esc_unfocuses_and_unfocused_ignores() {
        let (mut c, _q) = comp();
        assert!(!c.focused);
        // unfocused: 'q' is not consumed (so the app can quit)
        let state = c.event(&ev(KeyCode::Char('q'))).unwrap();
        assert!(!state.consumed);
        c.focus();
        // focused: 'q' is typed as text
        c.event(&ev(KeyCode::Char('q'))).unwrap();
        assert_eq!(c.text(), "q");
        c.event(&ev(KeyCode::Esc)).unwrap();
        assert!(!c.focused);
        // unfocus hides the cursor render mode again
        assert!(matches!(
            c.textarea.cursor_render_mode(),
            CursorRenderMode::Hidden
        ));
    }

    #[test]
    fn clear_resets_text_and_cursor() {
        let (mut c, _q) = comp();
        c.focus();
        type_text(&mut c, "some message");
        assert_eq!(c.text(), "some message");
        c.clear();
        assert_eq!(c.text(), "");
        assert_eq!(c.textarea.cursor(), (0, 0));
    }

    #[test]
    fn draw_shows_text_and_hint() {
        let (mut c, _q) = comp();
        c.focus();
        type_text(&mut c, "hello");
        c.hint = "2 staged".to_string();
        // height 4 matches the production bar (StatusTab gives it
        // Constraint::Length(4)): the hint line must actually render
        let terminal = ts::render(60, 4, |f| {
            c.draw(f, Rect::new(0, 0, 60, 4)).unwrap();
        });
        let s = ts::dump(&terminal);
        assert!(s.contains("hello"), "{s}");
        assert!(s.contains("Commit message"), "{s}");
        assert!(s.contains("[Tab] history"), "{s}");
        assert!(s.contains("2 staged"), "{s}");
    }

    #[test]
    fn history_picker_keeps_selection_visible() {
        let (mut c, _q) = comp();
        c.focus();
        c.set_history(
            (0..10)
                .map(|i| entry(&format!("msg{i}"), "alice"))
                .collect(),
        );
        c.event(&ev(KeyCode::Tab)).unwrap();
        // select msg5; with only 3 visible rows the picker must scroll
        for _ in 0..5 {
            c.event(&ev(KeyCode::Down)).unwrap();
        }
        let terminal = ts::render(40, 8, |f| {
            c.draw(f, Rect::new(0, 5, 40, 3)).unwrap();
        });
        let s = ts::dump(&terminal);
        assert!(s.contains("msg5"), "selection must stay visible: {s}");
        assert!(s.contains("msg3"), "{s}");
        assert!(!s.contains("msg0"), "scrolled-out rows must not draw: {s}");
        assert!(!s.contains("msg2"), "scrolled-out rows must not draw: {s}");
    }

    #[test]
    fn tab_opens_history_picker_and_enter_fills() {
        let (mut c, _q) = comp();
        c.focus();
        c.set_history(hist(&[("fix: first", "alice"), ("feat: second", "alice")]));
        // Tab opens the picker
        c.event(&ev(KeyCode::Tab)).unwrap();
        // navigate down and fill with the second message
        c.event(&ev(KeyCode::Down)).unwrap();
        c.event(&ev(KeyCode::Enter)).unwrap();
        assert_eq!(c.text(), "feat: second");
        // picker is closed: typing appends normally
        c.event(&ev(KeyCode::Char('!'))).unwrap();
        assert_eq!(c.text(), "feat: second!");
    }

    #[test]
    fn history_picker_esc_and_empty_history() {
        let (mut c, _q) = comp();
        c.focus();
        // empty history: Tab is still consumed (focus must not jump away)
        c.event(&ev(KeyCode::Tab)).unwrap();
        assert!(c.focused);
        c.set_history(hist(&[("only", "alice")]));
        c.event(&ev(KeyCode::Tab)).unwrap();
        // Esc closes without filling
        c.event(&ev(KeyCode::Esc)).unwrap();
        assert_eq!(c.text(), "");
        // next Esc unfocuses the input
        c.event(&ev(KeyCode::Esc)).unwrap();
        assert!(!c.focused);
    }

    #[test]
    fn history_picker_draws_above_commit_bar() {
        let (mut c, _q) = comp();
        c.focus();
        c.set_history(hist(&[("历史消息一", "张三"), ("history two", "bob")]));
        c.set_me(Some("张三".into()));
        c.event(&ev(KeyCode::Tab)).unwrap();
        let terminal = ts::render(60, 20, |f| {
            c.draw(f, Rect::new(0, 17, 60, 3)).unwrap();
        });
        let s = ts::dump(&terminal);
        assert!(s.contains("Recent commit messages"), "{s}");
        // CJK text spans two cells per char in the buffer dump, so assert
        // on the individual glyphs rather than the contiguous string
        assert!(s.contains("历"), "{s}");
        assert!(s.contains("history two"), "{s}");
    }

    #[test]
    fn paste_inserts_text_verbatim() {
        let (mut c, q) = comp();
        c.focus();
        // a pasted multi-line CJK message must be inserted as text, never
        // trigger commit (which a raw Enter key event would)
        c.event(&Event::Paste("修复：第一行\n第二行".to_string()))
            .unwrap();
        assert_eq!(c.text(), "修复：第一行\n第二行");
        assert!(q.pop().is_none(), "paste must not commit");
    }

    #[test]
    fn cjk_text_renders_wide_in_buffer() {
        let (mut c, _q) = comp();
        c.focus();
        type_text(&mut c, "中文");
        let t = ts::render(30, 3, |f| {
            c.draw(f, Rect::new(0, 0, 30, 3)).unwrap();
        });
        let buf = t.backend().buffer();
        // 中 starts at cell (1,1) and spans 2 cells; 文 at (3,1)
        assert_eq!(buf[(1, 1)].symbol(), "中");
        assert_eq!(buf[(2, 1)].symbol(), " ");
        assert_eq!(buf[(3, 1)].symbol(), "文");
        assert_eq!(buf[(4, 1)].symbol(), " ");
        // cursor cell (after 中文) carries the selection bg at x = 1 + 4
        assert_eq!(buf[(5, 1)].bg, Theme::default().selection_bg);
    }
}
