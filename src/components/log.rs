//! Log tab: revision list + details (changed paths & message).

use super::{Context, DrawableComponent, EventState};
use crate::keys::{KeyAction, key_match};
use crate::queue::{ConfirmAction, InternalEvent};
use crate::strings::{MSG, TITLE};
use crate::svn::models::{LogEntry, LogPage};
use crate::ui::{self, style::Theme};
use crossterm::event::Event;
use ratatui::Frame;
use ratatui::layout::{Constraint, Direction, Layout, Rect};
use ratatui::style::Style;
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, Borders};
use std::cell::Cell;

/// Status-bar shortcut hints shown while the log tab is active.
pub const HINTS: &str =
    "enter/d diff  spc mark  v info  p paths  o update-to  / search  m mine  tab pane  F5";

/// Latest revisions scanned when `m` shows the current user's commits.
pub const MY_LOG_RECENT: usize = 200;
/// Older matching commits fetched per background/scroll batch.
pub const MY_LOG_PAGE: usize = 20;

/// Which log-tab pane has keyboard focus (Tab toggles).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LogPane {
    List,
    Detail,
}

pub struct LogComponent {
    ctx: Context,
    pub entries: Vec<LogEntry>,
    /// Index into the *filtered* view (see `visible_indices`)
    selection: usize,
    scroll: Cell<usize>,
    detail_scroll: Cell<usize>,
    pub pending: bool,
    /// Focused pane: `List` (default) or `Detail` (Tab toggles)
    pub focus: LogPane,
    /// Keyword filter over revision/author/message, set from the search
    /// popup (`/`)
    filter: String,
    /// When `Some`, the list shows full-history search results for this
    /// pattern (`svn log --search`) instead of the latest revisions
    search: Option<String>,
    /// Marked revisions for a combined diff (`space`)
    pub marks: std::collections::BTreeSet<u64>,
    /// A load-older-revisions request is in flight (pagination guard)
    loading_more: bool,
    /// The oldest loaded revision is the start of the path's history
    /// (svn E195012 on the last page): stop paginating until the next
    /// full reload (`update`)
    history_exhausted: bool,
    /// Active "my commits" view: the SVN author being shown
    mine: Option<String>,
    /// Exclusive cursor for older commits by `mine`; `None` = exhausted
    mine_cursor: Option<u64>,
    /// A background prefetch for older own commits is in flight
    mine_prefetching: bool,
    /// Prefetched next batch, held until the list reaches its bottom
    prefetched: Vec<LogEntry>,
}

impl LogComponent {
    pub fn new(ctx: &Context) -> Self {
        Self {
            ctx: ctx.clone(),
            entries: Vec::new(),
            selection: 0,
            scroll: Cell::new(0),
            detail_scroll: Cell::new(0),
            pending: true,
            focus: LogPane::List,
            filter: String::new(),
            search: None,
            marks: std::collections::BTreeSet::new(),
            loading_more: false,
            history_exhausted: false,
            mine: None,
            mine_cursor: None,
            mine_prefetching: false,
            prefetched: Vec::new(),
        }
    }

    pub fn update(&mut self, entries: Vec<LogEntry>) {
        self.pending = false;
        self.loading_more = false;
        // a full reload starts pagination from scratch
        self.history_exhausted = false;
        self.clear_mine();
        self.entries = entries;
        let len = self.visible_indices().len();
        self.selection = self.selection.min(len.saturating_sub(1));
    }

    /// Leave the Loading state without content (a failed first load).
    /// Without this the tab would render "Loading…" forever after a
    /// plain `svn log` failure (the error arm only showed the popup).
    pub fn fail_load(&mut self) {
        self.pending = false;
        self.loading_more = false;
        self.mine_prefetching = false;
    }

    /// The author currently shown in "my commits" mode, if active.
    pub fn my_author(&self) -> Option<&str> {
        self.mine.as_deref()
    }

    /// Switch the log list to a loading "my commits" view for `author`.
    pub fn begin_mine(&mut self, author: String) {
        self.mine = Some(author);
        self.search = None;
        self.pending = true;
        self.loading_more = false;
        self.history_exhausted = false;
        self.mine_cursor = None;
        self.mine_prefetching = false;
        self.prefetched.clear();
        self.entries.clear();
        self.filter.clear();
        self.selection = 0;
        self.scroll.set(0);
        self.detail_scroll.set(0);
    }

    /// Exit "my commits" mode (the entries stay until the next list arrives).
    pub fn clear_mine(&mut self) {
        self.mine = None;
        self.mine_cursor = None;
        self.mine_prefetching = false;
        self.prefetched.clear();
    }

    /// Initial filtered page arrived: show it and arm the older cursor.
    pub fn update_mine(&mut self, page: LogPage) {
        self.pending = false;
        self.loading_more = false;
        self.history_exhausted = false;
        self.mine_prefetching = false;
        self.mine_cursor = page.next_before;
        self.prefetched.clear();
        self.entries = page.entries;
        let len = self.visible_indices().len();
        self.selection = self.selection.min(len.saturating_sub(1));
    }

    /// A failed initial "my commits" load: stop the spinner; F5 retries
    /// the same filtered view.
    pub fn fail_mine_load(&mut self) {
        self.pending = false;
        self.mine_cursor = None;
        self.mine_prefetching = false;
        self.prefetched.clear();
    }

    /// Reserve the prefetch slot for the next older own-commit batch. Returns
    /// `(author, before_rev)` only when no batch is already buffered/in flight.
    pub fn begin_mine_prefetch(&mut self) -> Option<(String, u64)> {
        if self.mine.is_none()
            || self.pending
            || self.mine_prefetching
            || !self.prefetched.is_empty()
        {
            return None;
        }
        let cursor = self.mine_cursor?;
        let author = self.mine.clone()?;
        self.mine_prefetching = true;
        Some((author, cursor))
    }

    /// Older-own-commit batch arrived. Keep it hidden until the user reaches
    /// the bottom; if they are already there, reveal it immediately and let
    /// `reveal_prefetched` kick off the next background batch.
    pub fn update_mine_prefetch(&mut self, page: LogPage) {
        self.mine_prefetching = false;
        if self.mine.is_none() {
            return;
        }
        self.mine_cursor = page.next_before;
        self.prefetched = page.entries;
        if !self.prefetched.is_empty() {
            let len = self.visible_indices().len();
            if ui::near_list_end(self.selection, len) {
                self.reveal_prefetched();
            }
        }
    }

    /// Reveal the buffered batch and request the next background prefetch.
    fn reveal_prefetched(&mut self) {
        if self.prefetched.is_empty() {
            return;
        }
        self.entries.append(&mut self.prefetched);
        if self.mine_cursor.is_some() && !self.mine_prefetching {
            self.ctx.queue.push(InternalEvent::LogLoadMore);
        }
    }

    /// A prefetch failed; allow a retry when the user next reaches the bottom.
    pub fn fail_mine_prefetch(&mut self) {
        self.mine_prefetching = false;
    }

    /// The branch history ended (or svn E195012 on a subdirectory wc root).
    pub fn mark_mine_exhausted(&mut self) {
        self.mine_prefetching = false;
        self.mine_cursor = None;
    }

    /// Append older revisions (pagination result).
    pub fn append(&mut self, entries: Vec<LogEntry>) {
        self.loading_more = false;
        self.entries.extend(entries);
    }

    /// A pagination request failed; allow retrying on the next scroll.
    pub fn append_failed(&mut self) {
        self.loading_more = false;
    }

    /// The path's history starts at the oldest loaded revision (svn
    /// E195012): release the pagination guard and stop asking for older
    /// pages until the next full reload.
    pub fn mark_history_exhausted(&mut self) {
        self.loading_more = false;
        self.history_exhausted = true;
    }

    /// Back to the normal latest-revisions view (called when a plain
    /// `svn log` result arrives).
    pub fn clear_search(&mut self) {
        self.search = None;
    }

    /// The active full-history search pattern, if any.
    pub fn search_pattern(&self) -> Option<&str> {
        self.search.as_deref()
    }

    /// Indices into `entries` that match the current filter.
    fn visible_indices(&self) -> Vec<usize> {
        // full-history results are already filtered server-side; applying
        // the keyword locally on top would hide revisions that only
        // matched via changed paths (svn log --search also scans those)
        if self.filter.is_empty() || self.search.is_some() {
            return (0..self.entries.len()).collect();
        }
        let f = self.filter.to_lowercase();
        self.entries
            .iter()
            .enumerate()
            .filter(|(_, e)| {
                e.message.to_lowercase().contains(&f)
                    || e.author.to_lowercase().contains(&f)
                    || e.revision.to_string().contains(&f)
            })
            .map(|(i, _)| i)
            .collect()
    }

    pub fn selection_entry(&self) -> Option<&LogEntry> {
        let visible = self.visible_indices();
        let idx = visible.get(self.selection)?;
        self.entries.get(*idx)
    }

    /// Number of revisions visible after the local keyword filter.
    pub fn visible_len(&self) -> usize {
        self.visible_indices().len()
    }

    pub fn selection_revision(&self) -> Option<u64> {
        self.selection_entry().map(|e| e.revision)
    }

    fn move_selection(&mut self, delta: isize) {
        let len = self.visible_indices().len();
        if len == 0 {
            return;
        }
        self.selection = ui::clamp_index((self.selection as isize + delta).max(0) as usize, len);
        // the detail pane shows the newly selected revision from the top
        self.detail_scroll.set(0);
    }

    fn toggle_mark(&mut self) {
        if let Some(rev) = self.selection_revision()
            && !self.marks.remove(&rev)
        {
            self.marks.insert(rev);
        }
    }

    /// Request a diff: combined when ≥2 revisions are marked, otherwise
    /// the diff of the selected revision.
    fn request_diff(&mut self) {
        if self.marks.len() >= 2 {
            let revs: Vec<u64> = self.marks.iter().copied().collect();
            self.ctx.queue.push(InternalEvent::RequestRangeDiff(revs));
        } else if let Some(rev) = self.selection_revision() {
            self.ctx
                .queue
                .push(InternalEvent::RequestRevisionDiff(rev, None));
        }
    }

    /// Current filter text (used to pre-fill the search popup).
    pub fn filter(&self) -> &str {
        &self.filter
    }

    /// Set the keyword filter (from the search popup, live while typing).
    pub fn set_filter(&mut self, filter: String) {
        self.filter = filter;
        self.selection = 0;
    }

    /// Mark the list as showing full-history search results.
    pub fn set_search_active(&mut self, pattern: String) {
        self.search = Some(pattern);
    }

    /// Near the bottom of the list, request the next page of older
    /// revisions (once per in-flight request). Search results are not
    /// paged: `log_search` already scans and returns the full history.
    /// Nor is an exhausted history (svn E195012 at the path's start).
    fn maybe_load_more(&mut self) {
        if self.mine.is_some() {
            if self.pending {
                return;
            }
            let len = self.visible_indices().len();
            if !ui::near_list_end(self.selection, len) {
                return;
            }
            if !self.prefetched.is_empty() {
                self.reveal_prefetched();
            } else if self.mine_cursor.is_some() && !self.mine_prefetching {
                self.ctx.queue.push(InternalEvent::LogLoadMore);
            }
            return;
        }
        if self.loading_more || self.search.is_some() || self.history_exhausted {
            return;
        }
        let len = self.visible_indices().len();
        let oldest = self.entries.last().map(|e| e.revision).unwrap_or(1);
        if len > 0 && oldest > 1 && ui::near_list_end(self.selection, len) {
            self.loading_more = true;
            self.ctx.queue.push(InternalEvent::LogLoadMore);
        }
    }

    /// Scroll the detail pane (commit message / changed paths) by a
    /// half-page-ish step, clamped to the content length.
    fn scroll_detail(&mut self, delta: isize) {
        let len = self
            .selection_entry()
            .map(|e| log_entry_lines(e, &self.ctx.theme).len())
            .unwrap_or(0);
        let next =
            (self.detail_scroll.get() as isize + delta).clamp(0, len.saturating_sub(1) as isize);
        self.detail_scroll.set(next as usize);
    }

    fn event(&mut self, ev: &Event) -> Result<EventState, String> {
        let Event::Key(k) = ev else {
            return Ok(EventState::not_consumed());
        };

        // Tab / Shift+Tab toggle between the list and the detail pane
        if key_match(k, KeyAction::FocusNext) || key_match(k, KeyAction::FocusPrev) {
            self.focus = match self.focus {
                LogPane::List => LogPane::Detail,
                LogPane::Detail => LogPane::List,
            };
            return Ok(EventState::consumed());
        }
        // with the detail pane focused, the movement keys scroll it;
        // every other key (d / space / v / …) falls through to the
        // normal chain below
        if self.focus == LogPane::Detail {
            let scrolled = if key_match(k, KeyAction::MoveDown) {
                self.scroll_detail(1);
                true
            } else if key_match(k, KeyAction::MoveUp) {
                self.scroll_detail(-1);
                true
            } else if key_match(k, KeyAction::PageDown) {
                self.scroll_detail(20);
                true
            } else if key_match(k, KeyAction::PageUp) {
                self.scroll_detail(-20);
                true
            } else if key_match(k, KeyAction::Home) {
                self.detail_scroll.set(0);
                true
            } else if key_match(k, KeyAction::End) {
                // isize::MAX would overflow scroll_detail's addition
                let len = self
                    .selection_entry()
                    .map(|e| log_entry_lines(e, &self.ctx.theme).len())
                    .unwrap_or(0);
                self.detail_scroll.set(len.saturating_sub(1));
                true
            } else {
                false
            };
            if scrolled {
                return Ok(EventState::consumed());
            }
        }

        if key_match(k, KeyAction::MoveUp) {
            self.move_selection(-1);
            // pagination only follows movement keys — `v`, space, `o`, `/`
            // at the bottom of the list must not load older revisions
            self.maybe_load_more();
        } else if key_match(k, KeyAction::MoveDown) {
            self.move_selection(1);
            self.maybe_load_more();
        } else if key_match(k, KeyAction::PageUp) {
            self.move_selection(-20);
            self.maybe_load_more();
        } else if key_match(k, KeyAction::PageDown) {
            self.move_selection(20);
            self.maybe_load_more();
        } else if key_match(k, KeyAction::Home) {
            self.selection = 0;
            self.maybe_load_more();
        } else if key_match(k, KeyAction::End) {
            self.selection = self.visible_indices().len().saturating_sub(1);
            self.maybe_load_more();
        } else if key_match(k, KeyAction::ToggleMark) {
            self.toggle_mark();
        } else if key_match(k, KeyAction::ViewCommitInfo) {
            if let Some(e) = self.selection_entry() {
                let entry = e.clone();
                self.ctx.queue.push(InternalEvent::ShowCommitInfo(entry));
            }
        } else if key_match(k, KeyAction::OpenChangedPaths) {
            if let Some(e) = self.selection_entry()
                && !e.changed.is_empty()
            {
                self.ctx.queue.push(InternalEvent::OpenChangedPaths(
                    e.revision,
                    e.changed.clone(),
                ));
            }
        } else if key_match(k, KeyAction::OpenRevisionDiff) {
            self.request_diff();
        } else if key_match(k, KeyAction::Filter) {
            self.ctx.queue.push(InternalEvent::OpenLogSearch);
        } else if key_match(k, KeyAction::ToggleMyCommits) {
            self.ctx.queue.push(InternalEvent::ToggleMyCommits);
        } else if key_match(k, KeyAction::UpdateToRevision) {
            if let Some(rev) = self.selection_revision() {
                self.ctx
                    .queue
                    .push(InternalEvent::Confirm(ConfirmAction::UpdateToRevision(rev)));
            }
        } else if key_match(k, KeyAction::Refresh) {
            self.ctx
                .queue
                .push(InternalEvent::Update(crate::queue::NeedsUpdate::LOG));
        } else if key_match(k, KeyAction::Help) {
            self.ctx.queue.push(InternalEvent::OpenHelp);
        } else if key_match(k, KeyAction::Escape) {
            // Esc clears an active filter first, then exits mine/search,
            // and only then leaves the tab
            if !self.filter.is_empty() {
                self.filter.clear();
                self.selection = 0;
                // search results are replaced by the normal log view
                if self.search.take().is_some() {
                    self.ctx
                        .queue
                        .push(InternalEvent::Update(crate::queue::NeedsUpdate::LOG));
                }
            } else if self.mine.is_some() {
                self.clear_mine();
                self.ctx
                    .queue
                    .push(InternalEvent::Update(crate::queue::NeedsUpdate::LOG));
            } else if self.search.is_some() {
                self.clear_search();
                self.ctx
                    .queue
                    .push(InternalEvent::Update(crate::queue::NeedsUpdate::LOG));
            } else {
                self.ctx
                    .queue
                    .push(InternalEvent::SwitchTab(crate::queue::Tab::Status));
            }
        } else if key_match(k, KeyAction::SwitchTabStatus) {
            self.ctx
                .queue
                .push(InternalEvent::SwitchTab(crate::queue::Tab::Status));
        } else if key_match(k, KeyAction::SwitchTabLog) {
            self.ctx
                .queue
                .push(InternalEvent::SwitchTab(crate::queue::Tab::Log));
        } else {
            return Ok(EventState::not_consumed());
        }
        Ok(EventState::consumed())
    }
}

impl DrawableComponent for LogComponent {
    fn draw(&self, f: &mut Frame, area: Rect) -> Result<(), String> {
        let theme = &self.ctx.theme;
        let border_of = |pane: LogPane| {
            if self.focus == pane {
                theme.border_focused
            } else {
                theme.border_unfocused
            }
        };
        let chunks = Layout::default()
            .direction(Direction::Horizontal)
            .constraints([Constraint::Percentage(42), Constraint::Percentage(58)])
            .split(area);

        // ---- left: revision list ----
        let mut title = TITLE.log.to_string();
        if let Some(author) = &self.mine {
            title.push_str("  ");
            title.push_str(&crate::strings::my_log_title(author, MY_LOG_RECENT));
            if self.mine_prefetching {
                title.push_str(&format!(" ({})", MSG.loading_older));
            }
        }
        if !self.filter.is_empty() {
            // make the two search modes distinguishable at a glance:
            // typing in the popup only filtered what is loaded, Enter
            // searched the full history
            let label = if self.search.is_some() {
                "search (all history)"
            } else {
                "filter (loaded only)"
            };
            title.push_str(&format!("  {label}: \"{}\"", self.filter));
        }
        if !self.marks.is_empty() {
            title.push_str(&format!("  ({} marked)", self.marks.len()));
        }
        let block = Block::default()
            .borders(Borders::ALL)
            .border_style(Style::default().fg(border_of(LogPane::List)))
            .title(title);
        let inner = block.inner(chunks[0]);
        f.render_widget(block, chunks[0]);

        // ---- right: details frame ----
        // always drawn (even while loading/empty): ratatui only diffs
        // cells, so a missing border would leave stale content behind
        let block2 = Block::default()
            .borders(Borders::ALL)
            .border_style(Style::default().fg(border_of(LogPane::Detail)))
            .title(TITLE.log_detail);
        let inner2 = block2.inner(chunks[1]);
        f.render_widget(block2, chunks[1]);

        if self.pending {
            f.render_widget(
                ratatui::widgets::Paragraph::new(Line::from(Span::styled(
                    crate::strings::MSG.loading,
                    theme.dim,
                ))),
                inner,
            );
            return Ok(());
        }
        let visible = self.visible_indices();
        if visible.is_empty() {
            // a filter with no local matches is not "no revisions": say so
            // and point at the full-history search (even inside the mine view)
            let msg: String = if !self.filter.is_empty() && self.search.is_none() {
                MSG.empty_log_filtered.to_string()
            } else if self.mine.is_some() {
                crate::strings::empty_my_log(MY_LOG_RECENT)
            } else {
                MSG.empty_log.to_string()
            };
            f.render_widget(
                ratatui::widgets::Paragraph::new(Line::from(Span::styled(msg, theme.dim))),
                inner,
            );
            return Ok(());
        }

        let view_h = inner.height as usize;
        let total = visible.len();
        let scroll = ui::scroll_follow(self.selection, self.scroll.get(), total, view_h);
        self.scroll.set(scroll);

        // Virtualized rendering: only the visible window of lines is
        // built, so drawing a huge log costs O(screen height), not
        // O(loaded entries).
        let end = (scroll + view_h).min(total);
        let mut lines: Vec<Line> = Vec::with_capacity(end - scroll);
        for &i in &visible[scroll..end] {
            lines.push(log_list_line(
                &self.entries[i],
                self.marks.contains(&self.entries[i].revision),
                theme,
            ));
        }
        let highlights = if self.selection >= scroll && self.selection < end {
            vec![(
                self.selection - scroll,
                Style::default().bg(theme.selection_bg),
            )]
        } else {
            Vec::new()
        };
        ui::render_lines(f, inner, &lines, 0, &highlights);

        // ---- right: details content ----
        if let Some(e) = self.selection_entry() {
            let detail = log_entry_lines(e, theme);
            let mut dscroll = self.detail_scroll.get();
            dscroll = ui::clamp_scroll(dscroll, detail.len(), inner2.height as usize);
            self.detail_scroll.set(dscroll);
            ui::render_lines(f, inner2, &detail, dscroll, &[]);
        }
        Ok(())
    }

    fn event(&mut self, ev: &Event) -> Result<EventState, String> {
        self.event(ev)
    }
}

fn log_list_line(e: &LogEntry, marked: bool, theme: &Theme) -> Line<'static> {
    let mut spans = vec![
        Span::styled(if marked { "● " } else { "  " }, theme.status_added),
        Span::styled(format!("r{}", e.revision), theme.log_revision),
        Span::raw(" "),
        Span::styled(e.author.clone(), theme.log_author),
        Span::raw("  "),
    ];
    // summary: first line of message, capped
    let summary = e.summary();
    let summary = ui::truncate(&summary, 120);
    spans.push(Span::styled(summary, theme.log_message));
    Line::from(spans)
}

/// Full detail view of a log entry: `r<N> | author | date`, the changed
/// paths (action chars in their A/D/M colors) and the complete message.
/// Shared by the log tab's detail pane and the commit-info popup (`v`).
pub fn log_entry_lines(e: &LogEntry, theme: &Theme) -> Vec<Line<'static>> {
    let mut lines: Vec<Line> = Vec::new();
    lines.push(Line::from(vec![
        Span::styled(format!("r{}", e.revision), theme.log_revision),
        Span::styled(" | ", theme.dim),
        Span::styled(e.author.clone(), theme.log_author),
        Span::styled(" | ", theme.dim),
        Span::styled(e.date.clone(), theme.dim),
    ]));
    if !e.changed.is_empty() {
        lines.push(Line::default());
        lines.push(Line::from(Span::styled(
            "Changed paths:",
            theme.diff_header,
        )));
        for (action, path) in &e.changed {
            lines.push(Line::from(vec![
                Span::styled(format!("  {action}"), theme.log_action_style(*action)),
                Span::styled(format!("  {path}"), theme.text),
            ]));
        }
    }
    lines.push(Line::default());
    lines.push(Line::from(Span::styled("Message:", theme.diff_header)));
    for l in e.message.trim_end().lines() {
        lines.push(Line::from(Span::styled(l.to_string(), theme.text)));
    }
    lines
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::queue::{ConfirmAction, InternalEvent, NeedsUpdate, Tab};
    use crate::test_support as ts;
    use crate::ui::style::Theme;

    fn entry(rev: u64, author: &str, msg: &str) -> LogEntry {
        LogEntry {
            revision: rev,
            author: author.to_string(),
            date: "2026-01-01".to_string(),
            line_count: 1,
            changed: vec![('M', "src/main.rs".to_string())],
            message: msg.to_string(),
        }
    }

    fn comp() -> (LogComponent, crate::queue::Queue) {
        let q = crate::queue::Queue::new();
        let ctx = Context {
            queue: q.clone(),
            theme: Theme::default(),
        };
        let mut c = LogComponent::new(&ctx);
        c.update(vec![
            entry(3, "alice", "third"),
            entry(2, "bob", "second"),
            entry(1, "alice", "first"),
        ]);
        (c, q)
    }

    #[test]
    fn selection_and_movement() {
        let (mut c, _q) = comp();
        assert_eq!(c.selection_revision(), Some(3));
        c.move_selection(1);
        assert_eq!(c.selection_revision(), Some(2));
        c.event(&ts::key(crossterm::event::KeyCode::Char('j')))
            .unwrap();
        assert_eq!(c.selection_revision(), Some(1));
        c.event(&ts::key(crossterm::event::KeyCode::Char('j')))
            .unwrap(); // clamp
        assert_eq!(c.selection_revision(), Some(1));
        c.event(&ts::key(crossterm::event::KeyCode::Char('k')))
            .unwrap();
        assert_eq!(c.selection_revision(), Some(2));
        c.event(&ts::key(crossterm::event::KeyCode::End)).unwrap();
        assert_eq!(c.selection_revision(), Some(1));
        c.event(&ts::key(crossterm::event::KeyCode::Home)).unwrap();
        assert_eq!(c.selection_revision(), Some(3));
        // page keys
        c.event(&ts::key(crossterm::event::KeyCode::PageDown))
            .unwrap();
        assert_eq!(c.selection_revision(), Some(1));
        c.event(&ts::key(crossterm::event::KeyCode::PageUp))
            .unwrap();
        assert_eq!(c.selection_revision(), Some(3));
    }

    #[test]
    fn open_revision_diff_and_update_to() {
        let (mut c, q) = comp();
        c.event(&ts::key(crossterm::event::KeyCode::Enter)).unwrap();
        assert!(matches!(
            q.pop(),
            Some(InternalEvent::RequestRevisionDiff(3, None))
        ));
        c.event(&ts::key(crossterm::event::KeyCode::Char('d')))
            .unwrap();
        assert!(matches!(
            q.pop(),
            Some(InternalEvent::RequestRevisionDiff(3, None))
        ));
        c.event(&ts::key(crossterm::event::KeyCode::Char('o')))
            .unwrap();
        assert!(matches!(
            q.pop(),
            Some(InternalEvent::Confirm(ConfirmAction::UpdateToRevision(3)))
        ));
    }

    #[test]
    fn view_commit_info_pushes_event() {
        let (mut c, q) = comp();
        c.event(&ts::key(crossterm::event::KeyCode::Char('v')))
            .unwrap();
        match q.pop() {
            Some(InternalEvent::ShowCommitInfo(e)) => {
                assert_eq!(e.revision, 3);
                assert_eq!(e.author, "alice");
                assert_eq!(e.message, "third");
            }
            other => panic!("expected ShowCommitInfo, got {other:?}"),
        }
        // no selection (empty log) → no event
        let mut empty = LogComponent::new(&Context {
            queue: q.clone(),
            theme: Theme::default(),
        });
        empty.update(vec![]);
        empty
            .event(&ts::key(crossterm::event::KeyCode::Char('v')))
            .unwrap();
        assert!(q.pop().is_none());
    }

    #[test]
    fn changed_paths_key_pushes_selected_revision() {
        let (mut c, q) = comp();
        c.event(&ts::key(crossterm::event::KeyCode::Char('p')))
            .unwrap();
        assert!(matches!(
            q.pop(),
            Some(InternalEvent::OpenChangedPaths(3, paths))
                if paths == vec![('M', "src/main.rs".to_string())]
        ));
        // empty changed list: no popup
        let q2 = crate::queue::Queue::new();
        let ctx = Context {
            queue: q2.clone(),
            theme: Theme::default(),
        };
        let mut empty = LogComponent::new(&ctx);
        let mut e = entry(1, "a", "msg");
        e.changed.clear();
        empty.update(vec![e]);
        empty
            .event(&ts::key(crossterm::event::KeyCode::Char('p')))
            .unwrap();
        assert!(q2.pop().is_none());
    }

    #[test]
    fn mark_and_request_combined_diff() {
        let (mut c, q) = comp();
        // mark r3 and r1 with space
        c.event(&ts::key(crossterm::event::KeyCode::Char(' ')))
            .unwrap();
        assert!(c.marks.contains(&3));
        c.event(&ts::key(crossterm::event::KeyCode::End)).unwrap();
        c.event(&ts::key(crossterm::event::KeyCode::Char(' ')))
            .unwrap();
        assert!(c.marks.contains(&1));
        // Enter with two marks → combined range diff
        c.event(&ts::key(crossterm::event::KeyCode::Enter)).unwrap();
        assert!(matches!(
            q.pop(),
            Some(InternalEvent::RequestRangeDiff(revs)) if revs == vec![1, 3]
        ));
        // unmark again → single-revision diff
        c.event(&ts::key(crossterm::event::KeyCode::Char(' ')))
            .unwrap(); // unmark r1
        c.event(&ts::key(crossterm::event::KeyCode::Home)).unwrap();
        c.event(&ts::key(crossterm::event::KeyCode::Char(' ')))
            .unwrap(); // unmark r3
        assert!(c.marks.is_empty());
        c.event(&ts::key(crossterm::event::KeyCode::Enter)).unwrap();
        assert!(matches!(
            q.pop(),
            Some(InternalEvent::RequestRevisionDiff(3, None))
        ));
    }

    #[test]
    fn search_filters_by_keyword() {
        let (mut c, q) = comp();
        // '/' opens the search popup (the app handles the popup itself)
        c.event(&ts::key(crossterm::event::KeyCode::Char('/')))
            .unwrap();
        assert!(matches!(q.pop(), Some(InternalEvent::OpenLogSearch)));

        // live filter set from the popup while typing
        c.set_filter("second".into());
        assert_eq!(c.filter(), "second");
        assert_eq!(c.selection_revision(), Some(2));
        // Esc clears a plain filter without reloading
        c.event(&ts::key(crossterm::event::KeyCode::Esc)).unwrap();
        assert_eq!(c.selection_revision(), Some(3));
        assert!(q.pop().is_none());

        // author / revision keywords work too
        c.set_filter("b".into());
        assert_eq!(c.selection_revision(), Some(2)); // bob
        c.set_filter("3".into());
        assert_eq!(c.selection_revision(), Some(3)); // r3

        // with full-history search results shown, Esc also reloads the log
        c.set_search_active("3".into());
        c.event(&ts::key(crossterm::event::KeyCode::Esc)).unwrap();
        assert_eq!(c.filter(), "");
        assert!(c.search_pattern().is_none());
        assert!(matches!(
            q.pop(),
            Some(InternalEvent::Update(NeedsUpdate::LOG))
        ));
    }

    #[test]
    fn scrolling_to_bottom_loads_more() {
        let q = crate::queue::Queue::new();
        let ctx = Context {
            queue: q.clone(),
            theme: Theme::default(),
        };
        let mut c = LogComponent::new(&ctx);
        // r60 down to r2: oldest is 2, so more pages exist
        let entries: Vec<LogEntry> = (2..=60)
            .rev()
            .map(|r| entry(r, "a", &format!("commit {r}")))
            .collect();
        c.update(entries);
        assert_eq!(c.entries.len(), 59);

        // scrolling near the bottom requests the next page exactly once
        c.event(&ts::key(crossterm::event::KeyCode::End)).unwrap();
        assert!(matches!(q.pop(), Some(InternalEvent::LogLoadMore)));
        c.event(&ts::key(crossterm::event::KeyCode::Char('j')))
            .unwrap();
        assert!(q.pop().is_none(), "duplicate request while in flight");

        // the page arrives and is appended; scrolling continues paging
        let older: Vec<LogEntry> = vec![entry(1, "a", "commit 1")];
        c.append(older);
        assert_eq!(c.entries.len(), 60);
        // oldest is now r1: no more pages
        c.event(&ts::key(crossterm::event::KeyCode::End)).unwrap();
        assert!(q.pop().is_none());
    }

    #[test]
    fn my_commits_toggle_key_title_and_escape() {
        let (mut c, q) = comp();
        c.event(&ts::key(crossterm::event::KeyCode::Char('m')))
            .unwrap();
        assert!(matches!(q.pop(), Some(InternalEvent::ToggleMyCommits)));

        c.begin_mine("alice".into());
        assert!(c.pending);
        assert!(c.entries.is_empty());
        c.update_mine(LogPage {
            entries: vec![entry(3, "alice", "third"), entry(1, "alice", "first")],
            next_before: Some(1),
        });
        assert_eq!(c.my_author(), Some("alice"));
        let t = ts::render(120, 12, |f| {
            c.draw(f, Rect::new(0, 0, 120, 12)).unwrap();
        });
        let s = ts::dump(&t);
        assert!(s.contains("my commits: alice (latest 200)"), "{s}");

        // Esc clears a local filter first and keeps the mine view
        c.set_filter("third".into());
        c.event(&ts::key(crossterm::event::KeyCode::Esc)).unwrap();
        assert!(c.filter().is_empty());
        assert_eq!(c.my_author(), Some("alice"));
        assert!(q.pop().is_none());
        // a second Esc exits mine mode and asks App to reload the plain log
        c.event(&ts::key(crossterm::event::KeyCode::Esc)).unwrap();
        assert_eq!(c.my_author(), None);
        assert!(matches!(
            q.pop(),
            Some(InternalEvent::Update(NeedsUpdate::LOG))
        ));
    }

    #[test]
    fn my_commits_prefetch_buffers_until_bottom_then_requests_next() {
        let (mut c, q) = comp();
        c.begin_mine("alice".into());
        let initial: Vec<LogEntry> = (31..=60)
            .rev()
            .map(|r| entry(r, "alice", &format!("mine {r}")))
            .collect();
        c.update_mine(LogPage {
            entries: initial,
            next_before: Some(31),
        });
        assert_eq!(c.entries.len(), 30);

        // App reserves the background prefetch slot right after initial load.
        assert_eq!(c.begin_mine_prefetch(), Some(("alice".to_string(), 31)));
        // A prefetch arriving while the user is still near the top is held back.
        let prefetched: Vec<LogEntry> = (11..=30)
            .rev()
            .map(|r| entry(r, "alice", &format!("mine {r}")))
            .collect();
        c.update_mine_prefetch(LogPage {
            entries: prefetched,
            next_before: Some(11),
        });
        assert_eq!(c.entries.len(), 30, "prefetch stays hidden until bottom");
        assert!(
            c.begin_mine_prefetch().is_none(),
            "buffer blocks next fetch"
        );

        // Reaching the bottom reveals the batch and immediately asks for the next.
        c.event(&ts::key(crossterm::event::KeyCode::End)).unwrap();
        assert_eq!(c.entries.len(), 50);
        assert!(matches!(q.pop(), Some(InternalEvent::LogLoadMore)));
        assert_eq!(c.begin_mine_prefetch(), Some(("alice".to_string(), 11)));
    }

    #[test]
    fn my_commits_prefetch_arriving_at_bottom_is_revealed_and_continues() {
        let (mut c, q) = comp();
        c.begin_mine("alice".into());
        c.update_mine(LogPage {
            entries: vec![entry(3, "alice", "third"), entry(2, "alice", "second")],
            next_before: Some(2),
        });
        assert!(c.begin_mine_prefetch().is_some());
        // selection 0 is near the bottom of a 2-entry list: reveal immediately
        c.update_mine_prefetch(LogPage {
            entries: vec![entry(1, "alice", "first")],
            next_before: Some(1),
        });
        assert_eq!(c.entries.len(), 3);
        assert_eq!(c.selection_revision(), Some(3));
        assert!(matches!(q.pop(), Some(InternalEvent::LogLoadMore)));
    }

    #[test]
    fn my_commits_filter_and_empty_message() {
        let (mut c, _q) = comp();
        c.begin_mine("alice".into());
        c.update_mine(LogPage {
            entries: vec![entry(3, "alice", "fix parser"), entry(2, "alice", "docs")],
            next_before: None,
        });
        c.set_filter("fix".into());
        assert_eq!(c.visible_indices().len(), 1);
        assert_eq!(c.selection_revision(), Some(3));
        c.update_mine(LogPage {
            entries: vec![],
            next_before: None,
        });
        // An active filter hiding an empty list must not claim the author
        // has no commits in the latest 200.
        let t = ts::render(160, 10, |f| {
            c.draw(f, Rect::new(0, 0, 160, 10)).unwrap();
        });
        let filtered = ts::dump(&t);
        assert!(
            filtered.contains("No match in loaded commits"),
            "{filtered}"
        );
        assert!(!filtered.contains("No own commits"), "{filtered}");
        c.set_filter(String::new());
        let t = ts::render(160, 10, |f| {
            c.draw(f, Rect::new(0, 0, 160, 10)).unwrap();
        });
        assert!(ts::dump(&t).contains("No own commits in the latest 200"));
    }

    #[test]
    fn append_failure_allows_retry() {
        let q = crate::queue::Queue::new();
        let ctx = Context {
            queue: q.clone(),
            theme: Theme::default(),
        };
        let mut c = LogComponent::new(&ctx);
        let entries: Vec<LogEntry> = (2..=60)
            .rev()
            .map(|r| entry(r, "a", &format!("commit {r}")))
            .collect();
        c.update(entries);
        c.event(&ts::key(crossterm::event::KeyCode::End)).unwrap();
        assert!(matches!(q.pop(), Some(InternalEvent::LogLoadMore)));
        c.append_failed();
        c.event(&ts::key(crossterm::event::KeyCode::End)).unwrap();
        assert!(matches!(q.pop(), Some(InternalEvent::LogLoadMore)));
    }

    #[test]
    fn filter_title_and_empty_hint_distinguish_modes() {
        let (mut c, _q) = comp();
        // plain filter (typing only): title says "loaded only", and a
        // non-matching filter points at the full-history search
        c.set_filter("zzz-no-match".into());
        let t = ts::render(100, 12, |f| {
            c.draw(f, Rect::new(0, 0, 100, 12)).unwrap();
        });
        let s = ts::dump(&t);
        assert!(s.contains("filter (loaded only)"), "{s}");
        assert!(s.contains("No match in loaded commits"), "{s}");

        // after a full-history search: title says "all history"
        c.set_search_active("zzz-no-match".into());
        let t2 = ts::render(100, 12, |f| {
            c.draw(f, Rect::new(0, 0, 100, 12)).unwrap();
        });
        assert!(ts::dump(&t2).contains("search (all history)"));
    }

    #[test]
    fn search_results_do_not_paginate() {
        // full-history search already returned all matches: scrolling to
        // the bottom must not request more pages
        let q = crate::queue::Queue::new();
        let ctx = Context {
            queue: q.clone(),
            theme: Theme::default(),
        };
        let mut c = LogComponent::new(&ctx);
        let entries: Vec<LogEntry> = (2..=60)
            .rev()
            .map(|r| entry(r, "a", &format!("commit {r}")))
            .collect();
        c.update(entries);
        c.set_filter("commit".into());
        c.set_search_active("commit".into());
        c.event(&ts::key(crossterm::event::KeyCode::End)).unwrap();
        assert!(q.pop().is_none());
    }

    #[test]
    fn refresh_help_and_tab_switches() {
        let (mut c, q) = comp();
        c.event(&ts::key(crossterm::event::KeyCode::F(5))).unwrap();
        assert!(matches!(
            q.pop(),
            Some(InternalEvent::Update(NeedsUpdate::LOG))
        ));
        c.event(&ts::key(crossterm::event::KeyCode::Char('?')))
            .unwrap();
        assert!(matches!(q.pop(), Some(InternalEvent::OpenHelp)));
        c.event(&ts::key(crossterm::event::KeyCode::Esc)).unwrap();
        assert!(matches!(
            q.pop(),
            Some(InternalEvent::SwitchTab(Tab::Status))
        ));
        c.event(&ts::key(crossterm::event::KeyCode::Char('1')))
            .unwrap();
        assert!(matches!(
            q.pop(),
            Some(InternalEvent::SwitchTab(Tab::Status))
        ));
        c.event(&ts::key(crossterm::event::KeyCode::Char('2')))
            .unwrap();
        assert!(matches!(q.pop(), Some(InternalEvent::SwitchTab(Tab::Log))));
        // q is not consumed so the app can quit
        assert!(
            !c.event(&ts::key(crossterm::event::KeyCode::Char('q')))
                .unwrap()
                .consumed
        );
    }

    #[test]
    fn draw_list_and_details() {
        let (c, _q) = comp();
        let t = ts::render(120, 20, |f| {
            c.draw(f, Rect::new(0, 0, 120, 20)).unwrap();
        });
        let s = ts::dump(&t);
        assert!(s.contains("r3"), "{s}");
        assert!(s.contains("alice"), "{s}");
        assert!(s.contains("third"), "{s}");
        assert!(s.contains("Changed paths:"), "{s}");
        assert!(s.contains("src/main.rs"), "{s}");
        assert!(s.contains("Message:"), "{s}");
        assert!(s.contains("Log (svn log)"), "{s}");
    }

    #[test]
    fn draw_loading_and_empty() {
        let q = crate::queue::Queue::new();
        let ctx = Context {
            queue: q.clone(),
            theme: Theme::default(),
        };
        let mut c = LogComponent::new(&ctx);
        let t1 = ts::render(80, 10, |f| {
            c.draw(f, Rect::new(0, 0, 80, 10)).unwrap();
        });
        let s1 = ts::dump(&t1);
        assert!(s1.contains("Loading"), "{s1}");
        // the detail frame is drawn even while loading (no stale content)
        assert!(s1.contains("Revision details"), "{s1}");
        c.update(vec![]);
        let t2 = ts::render(80, 10, |f| {
            c.draw(f, Rect::new(0, 0, 80, 10)).unwrap();
        });
        let s2 = ts::dump(&t2);
        assert!(s2.contains("No revisions"), "{s2}");
        assert!(s2.contains("Revision details"), "{s2}");
    }

    #[test]
    fn move_selection_resets_detail_scroll() {
        let (mut c, _q) = comp();
        c.detail_scroll.set(5);
        c.move_selection(1);
        assert_eq!(c.detail_scroll.get(), 0);
    }

    #[test]
    fn update_clamps_selection() {
        let (mut c, _q) = comp();
        c.event(&ts::key(crossterm::event::KeyCode::End)).unwrap();
        c.update(vec![entry(9, "x", "only")]);
        assert_eq!(c.selection_revision(), Some(9));
    }

    fn ctrl(code: crossterm::event::KeyCode) -> crossterm::event::Event {
        crossterm::event::Event::Key(crossterm::event::KeyEvent::new(
            code,
            crossterm::event::KeyModifiers::CONTROL,
        ))
    }

    #[test]
    fn tab_toggles_pane_focus_and_movement_scrolls_detail() {
        let (mut c, _q) = comp();
        assert_eq!(c.focus, LogPane::List);
        c.event(&ts::key(crossterm::event::KeyCode::Tab)).unwrap();
        assert_eq!(c.focus, LogPane::Detail);
        // j/k scroll the detail pane; the list selection does not move
        let sel = c.selection;
        c.event(&ts::key(crossterm::event::KeyCode::Char('j')))
            .unwrap();
        assert_eq!(c.detail_scroll.get(), 1);
        assert_eq!(c.selection, sel);
        // G/g jump to the detail's end/start (7 lines → clamped to 6)
        c.event(&ts::key(crossterm::event::KeyCode::Char('G')))
            .unwrap();
        assert_eq!(c.detail_scroll.get(), 6);
        c.event(&ts::key(crossterm::event::KeyCode::Char('g')))
            .unwrap();
        assert_eq!(c.detail_scroll.get(), 0);
        // Tab back to the list; j moves the selection again
        c.event(&ts::key(crossterm::event::KeyCode::Tab)).unwrap();
        assert_eq!(c.focus, LogPane::List);
        c.event(&ts::key(crossterm::event::KeyCode::Char('j')))
            .unwrap();
        assert_eq!(c.selection, sel + 1);
    }

    #[test]
    fn ctrl_d_u_are_inert_in_the_log_tab() {
        let (mut c, _q) = comp();
        // the detail pane scrolls via Tab focus + movement keys now;
        // Ctrl+d/u stay reserved for the file-history popup
        c.event(&ctrl(crossterm::event::KeyCode::Char('d')))
            .unwrap();
        c.event(&ctrl(crossterm::event::KeyCode::Char('u')))
            .unwrap();
        assert_eq!(c.detail_scroll.get(), 0);
        // selection resets the detail scroll regardless
        c.event(&ts::key(crossterm::event::KeyCode::Tab)).unwrap();
        c.event(&ts::key(crossterm::event::KeyCode::Char('G')))
            .unwrap();
        assert_eq!(c.detail_scroll.get(), 6);
        c.move_selection(1);
        assert_eq!(c.detail_scroll.get(), 0);
    }

    #[test]
    fn history_exhausted_stops_pagination_until_reload() {
        let q = crate::queue::Queue::new();
        let ctx = Context {
            queue: q.clone(),
            theme: Theme::default(),
        };
        let mut c = LogComponent::new(&ctx);
        let entries: Vec<LogEntry> = (2..=60)
            .rev()
            .map(|r| entry(r, "a", &format!("commit {r}")))
            .collect();
        c.update(entries.clone());
        c.event(&ts::key(crossterm::event::KeyCode::End)).unwrap();
        assert!(matches!(q.pop(), Some(InternalEvent::LogLoadMore)));
        // E195012 at the path's history start: no retry on later scrolls
        c.mark_history_exhausted();
        c.event(&ts::key(crossterm::event::KeyCode::End)).unwrap();
        assert!(q.pop().is_none(), "exhausted history must not paginate");
        // a full reload re-arms pagination
        c.update(entries);
        c.event(&ts::key(crossterm::event::KeyCode::End)).unwrap();
        assert!(matches!(q.pop(), Some(InternalEvent::LogLoadMore)));
    }

    #[test]
    fn only_movement_keys_trigger_pagination() {
        let q = crate::queue::Queue::new();
        let ctx = Context {
            queue: q.clone(),
            theme: Theme::default(),
        };
        let mut c = LogComponent::new(&ctx);
        let entries: Vec<LogEntry> = (2..=60)
            .rev()
            .map(|r| entry(r, "a", &format!("commit {r}")))
            .collect();
        c.update(entries);
        // park the selection at the bottom without a movement key
        c.selection = c.entries.len() - 1;
        // non-movement keys must not load older revisions (they do push
        // their own events; only LogLoadMore is forbidden here)
        for code in [
            crossterm::event::KeyCode::Char('v'),
            crossterm::event::KeyCode::Char(' '),
            crossterm::event::KeyCode::Char('o'),
            crossterm::event::KeyCode::Char('/'),
        ] {
            c.event(&ts::key(code)).unwrap();
        }
        assert!(
            q.drain()
                .iter()
                .all(|ev| !matches!(ev, InternalEvent::LogLoadMore)),
            "non-movement keys must not paginate"
        );
        // a movement key does
        c.event(&ts::key(crossterm::event::KeyCode::Char('j')))
            .unwrap();
        assert!(matches!(q.pop(), Some(InternalEvent::LogLoadMore)));
    }
}

#[cfg(test)]
mod perf_tests {
    use super::*;
    use crate::test_support as ts;
    use crate::ui::style::Theme;
    use std::time::{Duration, Instant};

    /// Regression guard: drawing must only build the visible window of
    /// list lines (the old code built a `Line` per loaded entry — author
    /// clone included — on every frame).
    #[test]
    fn perf_draw_large_log_is_windowed() {
        let q = crate::queue::Queue::new();
        let ctx = Context {
            queue: q,
            theme: Theme::default(),
        };
        let mut c = LogComponent::new(&ctx);
        let entries: Vec<LogEntry> = (1..=50_000u64)
            .rev()
            .map(|r| LogEntry {
                revision: r,
                author: "alice".into(),
                date: "2026-01-01".into(),
                line_count: 1,
                changed: vec![('M', "src/main.rs".into())],
                message: format!("commit {r}"),
            })
            .collect();
        c.update(entries);
        let t = Instant::now();
        for _ in 0..10 {
            let _ = ts::render(120, 40, |f| {
                c.draw(f, Rect::new(0, 0, 120, 40)).unwrap();
            });
        }
        let el = t.elapsed();
        assert!(
            el < Duration::from_secs(5),
            "10 draws of a 50k-entry log took {el:?}; not windowed?"
        );
    }
}
