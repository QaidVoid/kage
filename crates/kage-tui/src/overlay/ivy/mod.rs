//! Inline completion band with a query line, a scored candidate
//! list, a preview pane, and an action menu.
//!
//! The panel is a [`crate::overlay::widget::OverlayWidget`] so the App
//! can paint it into its reserved layout row. Filtering uses the
//! scored matcher in [`r#match`], the rows come from the candidate
//! model in [`model`], previews load through [`preview`], and the
//! per-kind actions live in [`actions`].

pub mod actions;
pub mod r#match;
pub mod model;
pub mod preview;

use std::collections::HashSet;
use std::sync::Arc;
use std::time::Instant;

use ratatui::buffer::Buffer;
use ratatui::crossterm::event::{KeyCode, KeyEvent, KeyEventKind, KeyModifiers};
use ratatui::layout::Rect;
use ratatui::style::{Modifier, Style};
use unicode_segmentation::UnicodeSegmentation;

use crate::overlay::widget::{OverlayAction, OverlayCtx, OverlayWidget};
use crate::view::{UnicodeWidthStr, truncate_to_width};

pub use actions::{Action, ActionMenu, actions_for, actions_for_candidate, default_action};
pub use r#match::{Match, Scheme, highlight_ranges, score, sort_candidates, sort_grouped};
pub use model::{
    ActionId, ActionSpec, Candidate, CandidateId, CandidateKind, CandidatePayload, PreviewSpec,
    from_autocomplete_items, from_pick_items,
};
pub use preview::{
    FsPreviewSource, PREVIEW_DELAY, Preview, PreviewError, PreviewLimit, PreviewLoader,
    PreviewSource, PreviewState,
};

/// Prompt shown before the query.
const PROMPT: &str = "> ";

/// Rows reserved for the query line, the separator, and the status
/// line.
const CHROME_ROWS: u16 = 3;

/// Fewest candidate rows the band keeps before it drops the separator.
const MIN_LIST_ROWS: u16 = 3;

/// Narrowest band that draws the separator rule.
const SEPARATOR_MIN_WIDTH: u16 = 80;

/// Narrowest frame that shows a preview pane.
const PREVIEW_MIN_WIDTH: u16 = 100;

/// Shortest frame that shows a preview pane.
const PREVIEW_MIN_HEIGHT: u16 = 24;

/// Narrowest candidate column beside a preview.
const PREVIEW_MIN_LIST_WIDTH: u16 = 40;

/// Narrowest preview column.
const PREVIEW_MIN_WIDTH_PANE: u16 = 35;

/// Columns between the candidate list and the preview: a space, the
/// divider and a space.
const PREVIEW_GAP: u16 = 3;

/// Columns the selection or mark prefix takes before every candidate.
const PREFIX_WIDTH: usize = 2;

/// Columns between a candidate's label, detail and right-hand text.
const COLUMN_GAP: usize = 2;

/// Where typed keys go.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Typing {
    /// Every key goes to the filter.
    Filter,
    /// Plain keys act on the selected row; `/` starts a filter.
    Keys,
    /// A keyed list whose `/` started a filter; `esc` ends it.
    KeyedFilter,
}

/// How one page of candidates shares the list's width, so every row's
/// detail starts in the same column.
struct Columns {
    /// Columns for the badge and the label, up to the detail.
    lead: usize,
    /// Columns for the detail.
    detail: usize,
}

/// One painted row in the candidate list.
#[derive(Clone, Debug, Eq, PartialEq)]
enum ListRow {
    /// A non-selectable section label.
    Header(String),
    /// The visible candidate at this index.
    Candidate(usize),
}

/// What one key did to the panel.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum IvyOutcome {
    /// The key was consumed and the panel stays as it was.
    Stay,
    /// Close the panel without accepting a candidate.
    Close,
    /// Accept these candidates in list order.
    Accept(Vec<Candidate>),
    /// Run a secondary action for one candidate.
    Action {
        /// The action to run.
        action: Action,
        /// The candidate the action belongs to.
        candidate: Box<Candidate>,
    },
}

/// An inline panel over a scored candidate list.
pub struct IvyPanel {
    source: String,
    all: Vec<Candidate>,
    visible: Vec<Candidate>,
    query: String,
    cursor: usize,
    selected: usize,
    scroll: usize,
    page_rows: usize,
    open: bool,
    multi_select: bool,
    preserve_order: bool,
    result_cap: Option<usize>,
    marked: HashSet<CandidateId>,
    menu: Option<ActionMenu>,
    preview_choice: Option<bool>,
    preview: PreviewLoader,
    preview_key: Option<(CandidateId, PreviewSpec)>,
    preview_due: Option<Instant>,
    hint: Option<String>,
    typing: Typing,
}

impl IvyPanel {
    /// Build an open panel over `candidates`.
    #[must_use]
    pub fn new(source: impl Into<String>, candidates: Vec<Candidate>) -> Self {
        let mut panel = Self {
            source: source.into(),
            all: candidates,
            visible: Vec::new(),
            query: String::new(),
            cursor: 0,
            selected: 0,
            scroll: 0,
            page_rows: 5,
            open: true,
            multi_select: false,
            preserve_order: false,
            result_cap: None,
            marked: HashSet::new(),
            menu: None,
            preview_choice: None,
            preview: PreviewLoader::new(Arc::new(FsPreviewSource), PreviewLimit::default()),
            preview_key: None,
            preview_due: None,
            hint: None,
            typing: Typing::Filter,
        };
        panel.refresh();
        panel
    }

    /// Makes the list keyed: plain keys act instead of filtering. `j`
    /// and `k` move, and an action's [`Action::key`] runs it on the
    /// selected row. `/` starts filtering, and `esc` then clears the
    /// filter and returns to the keys. A filter already running stays.
    pub fn set_keyed(&mut self) {
        if self.typing == Typing::Filter {
            self.typing = Typing::Keys;
        }
    }

    /// Whether typed keys go to the filter: always, unless the list is
    /// keyed and no `/` started a filter.
    fn takes_text(&self) -> bool {
        self.typing != Typing::Keys
    }

    /// Enable or disable multi-select for this panel.
    ///
    /// Only file candidates support marking; every other surface
    /// keeps single-select behavior.
    #[must_use]
    pub fn with_multi_select(mut self, multi_select: bool) -> Self {
        self.set_multi_select(multi_select);
        self
    }

    /// Enable or disable multi-select in place.
    pub fn set_multi_select(&mut self, multi_select: bool) {
        self.multi_select = multi_select && self.multi_select_supported();
        if !self.multi_select {
            self.marked.clear();
        }
    }

    /// Keep the caller's row order for equal scores.
    ///
    /// Surfaces whose order carries meaning (newest first, branch
    /// order) use this so equal matches keep their original order.
    #[must_use]
    pub fn with_preserve_order(mut self, preserve: bool) -> Self {
        self.set_preserve_order(preserve);
        self
    }

    /// Set whether equal scores keep the caller's row order.
    pub fn set_preserve_order(&mut self, preserve: bool) {
        if self.preserve_order != preserve {
            self.preserve_order = preserve;
            self.refresh();
        }
    }

    /// Limit the number of visible rows after filtering.
    ///
    /// `None` keeps every match. The file surface caps its results so a
    /// large tree cannot build an unbounded list; the other surfaces
    /// keep the full candidate list.
    #[must_use]
    pub fn with_result_cap(mut self, cap: Option<usize>) -> Self {
        self.set_result_cap(cap);
        self
    }

    /// Set the visible-row cap, re-filtering the current candidates.
    pub fn set_result_cap(&mut self, cap: Option<usize>) {
        if self.result_cap != cap {
            self.result_cap = cap;
            self.refresh();
        }
    }

    /// Replace the preview source, keeping the panel state.
    #[must_use]
    pub fn with_preview_source(mut self, source: Arc<dyn PreviewSource>) -> Self {
        self.preview = PreviewLoader::new(source, PreviewLimit::default());
        self
    }

    /// Open the panel again. A panel that was closed reopens with its
    /// query, selection and scroll cleared, so a fresh open shows the
    /// full list.
    pub fn open(&mut self) {
        if !self.open {
            self.clear_query();
        }
        self.open = true;
        self.hint = None;
        self.schedule_preview();
    }

    /// Close the panel. The next open starts fresh.
    pub fn close(&mut self) {
        self.open = false;
        self.menu = None;
        self.hint = None;
        self.preview.cancel();
        self.preview_key = None;
        self.preview_due = None;
    }

    /// Whether the panel currently owns keys and paints.
    #[must_use]
    pub fn is_open(&self) -> bool {
        self.open
    }

    /// Replace the source label shown in the band chrome.
    pub fn set_source(&mut self, source: impl Into<String>) {
        self.source = source.into();
    }

    /// The current query text.
    #[must_use]
    pub fn query(&self) -> &str {
        &self.query
    }

    /// The byte offset of the query cursor.
    #[must_use]
    pub fn cursor(&self) -> usize {
        self.cursor
    }

    /// The index of the selected row among the visible rows.
    #[must_use]
    pub fn selected_index(&self) -> usize {
        self.selected
    }

    /// The selected visible candidate, if any.
    #[must_use]
    pub fn selected_candidate(&self) -> Option<&Candidate> {
        self.visible.get(self.selected)
    }

    /// Move the selection to a visible row.
    pub fn select_index(&mut self, index: usize) {
        self.select(index);
    }

    /// Move the selection to the first visible row satisfying `matches`.
    /// Returns whether a row was found.
    pub fn select_matching(&mut self, matches: impl Fn(&Candidate) -> bool) -> bool {
        match self.visible.iter().position(matches) {
            Some(index) => {
                self.select(index);
                true
            }
            None => false,
        }
    }

    /// The rows the query currently matches, in display order.
    #[must_use]
    pub fn visible(&self) -> &[Candidate] {
        &self.visible
    }

    /// Whether multi-select is enabled.
    #[must_use]
    pub fn multi_select(&self) -> bool {
        self.multi_select
    }

    /// The candidates marked with Tab, in no particular order.
    #[must_use]
    pub fn marked_ids(&self) -> Vec<CandidateId> {
        self.marked.iter().copied().collect()
    }

    /// The open action menu, if any.
    #[must_use]
    pub fn menu(&self) -> Option<&ActionMenu> {
        self.menu.as_ref()
    }

    /// The state of the preview for the selected row.
    #[must_use]
    pub fn preview_state(&self) -> &PreviewState {
        self.preview.state()
    }

    /// The instant the next preview should start, if one waits.
    #[must_use]
    pub fn preview_deadline(&self) -> Option<Instant> {
        self.preview_due.filter(|_| self.preview_active())
    }

    /// Replace the rows, keeping the query. The selection and the marks
    /// follow each row's payload, since a rebuilt list may number and
    /// order its rows differently.
    pub fn set_candidates(&mut self, candidates: Vec<Candidate>) {
        let selected = self
            .visible
            .get(self.selected)
            .map(|candidate| candidate.payload.clone());
        let marked: HashSet<CandidatePayload> = self
            .all
            .iter()
            .filter(|candidate| self.marked.contains(&candidate.id))
            .map(|candidate| candidate.payload.clone())
            .collect();
        self.all = candidates;
        self.marked = self
            .all
            .iter()
            .filter(|candidate| marked.contains(&candidate.payload))
            .map(|candidate| candidate.id)
            .collect();
        if self.multi_select && !self.multi_select_supported() {
            self.multi_select = false;
            self.marked.clear();
        }
        self.refresh_keeping(selected);
    }

    /// Advance preview loading by `now`. Returns whether the visible
    /// state changed.
    pub fn preview_tick(&mut self, now: Instant) -> bool {
        let mut changed = self.preview.poll();
        if !self.preview_active() {
            return changed;
        }
        if self.preview_due.is_some_and(|due| now >= due) {
            self.preview_due = None;
            if let Some((_, spec)) = self.selected_key() {
                self.preview.request(spec);
                changed = true;
            }
        }
        changed
    }

    fn refresh(&mut self) {
        self.refresh_keeping(None);
    }

    /// Rebuild the shown rows from the query, then select the row
    /// carrying `payload` when it is still shown.
    fn refresh_keeping(&mut self, payload: Option<CandidatePayload>) {
        let mut scored: Vec<(Candidate, i32)> = self
            .all
            .iter()
            .filter_map(|candidate| {
                score(&self.query, &candidate.label, Scheme::Path)
                    .map(|matched| (candidate.clone(), matched.score))
            })
            .collect();
        if self.all.iter().any(|candidate| candidate.group.is_some()) {
            sort_grouped(&mut scored);
        } else if self.preserve_order {
            scored.sort_by_key(|entry| std::cmp::Reverse(entry.1));
        } else {
            sort_candidates(&mut scored);
        }
        if let Some(cap) = self.result_cap {
            scored.truncate(cap);
        }
        self.visible = scored.into_iter().map(|(candidate, _)| candidate).collect();
        if let Some(index) = payload.and_then(|payload| {
            self.visible
                .iter()
                .position(|candidate| candidate.payload == payload)
        }) {
            self.selected = index;
        }
        if self.selected >= self.visible.len() {
            self.selected = self.visible.len().saturating_sub(1);
        }
        self.menu = None;
        self.clamp_scroll();
        self.schedule_preview();
    }

    fn selected_key(&self) -> Option<(CandidateId, PreviewSpec)> {
        let candidate = self.visible.get(self.selected)?;
        candidate.preview.clone().map(|spec| (candidate.id, spec))
    }

    fn preview_active(&self) -> bool {
        self.preview_enabled() && self.menu.is_none() && self.selected_key().is_some()
    }

    fn preview_enabled(&self) -> bool {
        self.preview_choice
            .unwrap_or_else(|| Self::preview_default(&self.all))
    }

    fn preview_default(candidates: &[Candidate]) -> bool {
        candidates.iter().any(|candidate| {
            matches!(
                candidate.kind,
                CandidateKind::ExactFile
                    | CandidateKind::File
                    | CandidateKind::Agent
                    | CandidateKind::Usage
            ) && candidate.preview.is_some()
        })
    }

    fn multi_select_supported(&self) -> bool {
        self.all.iter().all(|candidate| {
            matches!(
                candidate.kind,
                CandidateKind::ExactFile | CandidateKind::File
            )
        })
    }

    /// Start the delay before the selected row's preview loads. A row
    /// whose own text preview changed, as a live row's does, shows the
    /// new text at once instead.
    fn schedule_preview(&mut self) {
        let key = self.selected_key();
        if key == self.preview_key {
            return;
        }
        if let (Some((id, PreviewSpec::Text(text))), Some((shown, _))) = (&key, &self.preview_key)
            && id == shown
            && self.preview_active()
        {
            self.preview.show_text(text);
            self.preview_due = None;
            self.preview_key = key;
            return;
        }
        self.preview.cancel();
        self.preview_key = key;
        self.preview_due = if self.preview_active() {
            Some(Instant::now() + PREVIEW_DELAY)
        } else {
            None
        };
    }

    fn toggle_preview(&mut self) {
        if !self.preview_capable() {
            return;
        }
        self.preview_choice = Some(!self.preview_enabled());
        self.preview_key = None;
        self.schedule_preview();
    }

    fn preview_capable(&self) -> bool {
        self.visible
            .iter()
            .any(|candidate| candidate.preview.is_some())
    }

    fn open_menu(&mut self) {
        let Some(candidate) = self.visible.get(self.selected).cloned() else {
            return;
        };
        self.menu = ActionMenu::new(&candidate);
        if self.menu.is_some() {
            self.preview.cancel();
            self.preview_key = None;
            self.preview_due = None;
        }
    }

    fn close_menu(&mut self) {
        self.menu = None;
        self.schedule_preview();
    }

    fn group_header_count(&self) -> usize {
        let mut count = 0;
        let mut previous: Option<&str> = None;
        for candidate in &self.visible {
            match candidate.group.as_deref() {
                Some(group) if previous != Some(group) => {
                    count += 1;
                    previous = Some(group);
                }
                Some(group) => previous = Some(group),
                None => previous = None,
            }
        }
        count
    }

    /// Whether the list draws group headers. A band no taller than
    /// [`MIN_LIST_ROWS`] keeps every row for candidates.
    fn show_group_headers(&self, list_rows: usize) -> bool {
        list_rows > usize::from(MIN_LIST_ROWS) && self.group_header_count() > 0
    }

    fn display_rows(&self, list_rows: usize) -> Vec<ListRow> {
        let headers = self.show_group_headers(list_rows);
        let mut rows = Vec::with_capacity(self.visible.len() + self.group_header_count());
        let mut previous: Option<&str> = None;
        for (index, candidate) in self.visible.iter().enumerate() {
            match candidate.group.as_deref() {
                Some(group) if headers && previous != Some(group) => {
                    rows.push(ListRow::Header(group.to_owned()));
                    previous = Some(group);
                }
                Some(group) => previous = Some(group),
                None => previous = None,
            }
            rows.push(ListRow::Candidate(index));
        }
        rows
    }

    fn clamp_scroll(&mut self) {
        let page = self.page_rows.max(1);
        let rows = self.display_rows(self.page_rows);
        if rows.is_empty() {
            self.scroll = 0;
            return;
        }
        let selected_row = rows
            .iter()
            .position(|row| matches!(row, ListRow::Candidate(index) if *index == self.selected))
            .unwrap_or(0);
        if selected_row < self.scroll {
            self.scroll = selected_row;
        }
        if selected_row >= self.scroll + page {
            self.scroll = selected_row + 1 - page;
        }
        let last = rows.len().saturating_sub(page);
        self.scroll = self.scroll.min(last);
        if self.scroll == selected_row && self.sticky_header(&rows, self.scroll).is_some() {
            self.scroll -= 1;
        }
    }

    /// The header pinned over the top row of a window starting at
    /// `scroll`, when headers are drawn and that row is a grouped
    /// candidate whose own header scrolled above the window.
    fn sticky_header(&self, rows: &[ListRow], scroll: usize) -> Option<String> {
        if scroll == 0 || rows.len() == self.visible.len() {
            return None;
        }
        let ListRow::Candidate(index) = rows.get(scroll)? else {
            return None;
        };
        self.visible[*index].group.clone()
    }

    /// The rows painted in a window of `list_rows` lines from the
    /// current scroll offset. When the window opens inside a group, its
    /// header replaces the top row so every visible candidate shows
    /// which group it belongs to.
    fn page(&self, list_rows: usize) -> Vec<ListRow> {
        let rows = self.display_rows(list_rows);
        let mut page: Vec<ListRow> = rows
            .iter()
            .skip(self.scroll)
            .take(list_rows)
            .cloned()
            .collect();
        if let (Some(header), Some(top)) =
            (self.sticky_header(&rows, self.scroll), page.first_mut())
        {
            *top = ListRow::Header(header);
        }
        page
    }

    fn select(&mut self, index: usize) {
        self.hint = None;
        if self.visible.is_empty() {
            self.selected = 0;
        } else {
            self.selected = index.min(self.visible.len() - 1);
        }
        self.clamp_scroll();
        self.schedule_preview();
    }

    fn move_next(&mut self) {
        self.select(self.selected.saturating_add(1));
    }

    fn move_previous(&mut self) {
        self.select(self.selected.saturating_sub(1));
    }

    fn page_forward(&mut self) {
        self.select(self.selected.saturating_add(self.page_rows.max(1)));
    }

    fn page_back(&mut self) {
        self.select(self.selected.saturating_sub(self.page_rows.max(1)));
    }

    fn insert(&mut self, text: &str) {
        self.hint = None;
        self.query.insert_str(self.cursor, text);
        self.cursor += text.len();
        self.selected = 0;
        self.scroll = 0;
        self.refresh();
    }

    fn delete_before_cursor(&mut self) {
        if self.cursor == 0 {
            return;
        }
        let start = self.query[..self.cursor]
            .grapheme_indices(true)
            .next_back()
            .map_or(0, |(index, _)| index);
        self.query.drain(start..self.cursor);
        self.cursor = start;
        self.selected = 0;
        self.scroll = 0;
        self.refresh();
    }

    fn delete_word_before_cursor(&mut self) {
        let head = &self.query[..self.cursor];
        let trimmed = head.trim_end();
        let start = trimmed.rfind(char::is_whitespace).map_or(0, |index| {
            index + trimmed[index..].chars().next().map_or(0, char::len_utf8)
        });
        self.query.drain(start..self.cursor);
        self.cursor = start;
        self.selected = 0;
        self.scroll = 0;
        self.refresh();
    }

    fn delete_to_start(&mut self) {
        self.query.drain(..self.cursor);
        self.cursor = 0;
        self.selected = 0;
        self.scroll = 0;
        self.refresh();
    }

    fn clear_query(&mut self) {
        self.query.clear();
        self.cursor = 0;
        self.selected = 0;
        self.scroll = 0;
        self.refresh();
    }

    fn accepted_candidates(&self) -> Vec<Candidate> {
        if self.multi_select && !self.marked.is_empty() {
            self.visible
                .iter()
                .filter(|candidate| {
                    self.marked.contains(&candidate.id) && candidate.disabled.is_none()
                })
                .cloned()
                .collect()
        } else {
            self.visible
                .get(self.selected)
                .filter(|candidate| candidate.disabled.is_none())
                .cloned()
                .into_iter()
                .collect()
        }
    }

    fn accept_current(&self) -> IvyOutcome {
        let accepted = self.accepted_candidates();
        if accepted.is_empty() {
            IvyOutcome::Stay
        } else {
            IvyOutcome::Accept(accepted)
        }
    }

    fn accept_default(&mut self) -> IvyOutcome {
        let Some(candidate) = self.visible.get(self.selected).cloned() else {
            return IvyOutcome::Stay;
        };
        if candidate.disabled.is_some() {
            return IvyOutcome::Stay;
        }
        let Some(spec) = actions_for_candidate(&candidate).into_iter().next() else {
            return IvyOutcome::Stay;
        };
        if !spec.enabled {
            return IvyOutcome::Stay;
        }
        let Some(action) = Action::from_id(spec.id.0) else {
            return IvyOutcome::Stay;
        };
        if action == Action::Accept {
            self.accept_current()
        } else {
            IvyOutcome::Action {
                action,
                candidate: Box::new(candidate),
            }
        }
    }

    fn toggle_mark_and_advance(&mut self) {
        if let Some(candidate) = self.visible.get(self.selected) {
            let id = candidate.id;
            if !self.marked.remove(&id) {
                self.marked.insert(id);
            }
        }
        self.move_next();
    }

    fn mark_all(&mut self) {
        if !self.multi_select {
            return;
        }
        for candidate in &self.visible {
            self.marked.insert(candidate.id);
        }
    }

    fn has_secondary(&self) -> bool {
        self.visible
            .get(self.selected)
            .is_some_and(|candidate| actions_for_candidate(candidate).len() > 1)
    }

    /// The outcome of running `spec` on `candidate`: accepting it for
    /// the default action, else handing the action to the host.
    fn run_spec(&mut self, spec: &ActionSpec, candidate: Candidate) -> IvyOutcome {
        match Action::from_id(spec.id.0) {
            Some(Action::Accept) => self.accept_current(),
            Some(action) => IvyOutcome::Action {
                action,
                candidate: Box::new(candidate),
            },
            None => IvyOutcome::Stay,
        }
    }

    /// A plain key on a keyed list that is not filtering: `/` starts a
    /// filter, `j` and `k` move, and an action key runs that action on
    /// the selected row. `None` leaves the key to the usual handling.
    fn handle_list_key(&mut self, key: KeyEvent) -> Option<IvyOutcome> {
        let KeyCode::Char(character) = key.code else {
            return None;
        };
        if key
            .modifiers
            .intersects(KeyModifiers::CONTROL | KeyModifiers::ALT)
        {
            return None;
        }
        match character {
            '/' => self.typing = Typing::KeyedFilter,
            'j' => self.move_next(),
            'k' => self.move_previous(),
            _ => {
                let candidate = self.visible.get(self.selected)?.clone();
                let spec = actions_for_candidate(&candidate)
                    .into_iter()
                    .find(|spec| spec.key == Some(character))?;
                if !spec.enabled {
                    self.hint = Some(format!("{} is not available here", spec.label));
                    return Some(IvyOutcome::Stay);
                }
                return Some(self.run_spec(&spec, candidate));
            }
        }
        Some(IvyOutcome::Stay)
    }

    fn handle_menu_key(&mut self, key: KeyEvent) -> IvyOutcome {
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        if ctrl && matches!(key.code, KeyCode::Char('c')) {
            return IvyOutcome::Close;
        }
        if ctrl && matches!(key.code, KeyCode::Char('g')) {
            self.clear_query();
            self.marked.clear();
            return IvyOutcome::Close;
        }
        match key.code {
            KeyCode::Esc => {
                self.close_menu();
                IvyOutcome::Stay
            }
            KeyCode::Enter => {
                let Some(menu) = self.menu.as_ref() else {
                    return IvyOutcome::Stay;
                };
                let Some(spec) = menu.selected_spec().cloned() else {
                    return IvyOutcome::Stay;
                };
                if !spec.enabled {
                    return IvyOutcome::Stay;
                }
                let candidate = menu.candidate().clone();
                self.close_menu();
                self.run_spec(&spec, candidate)
            }
            KeyCode::Up => {
                if let Some(menu) = self.menu.as_mut() {
                    menu.previous();
                }
                IvyOutcome::Stay
            }
            KeyCode::Down => {
                if let Some(menu) = self.menu.as_mut() {
                    menu.next();
                }
                IvyOutcome::Stay
            }
            KeyCode::Home => {
                if let Some(menu) = self.menu.as_mut() {
                    menu.first();
                }
                IvyOutcome::Stay
            }
            KeyCode::End => {
                if let Some(menu) = self.menu.as_mut() {
                    menu.last();
                }
                IvyOutcome::Stay
            }
            KeyCode::Char('p' | 'k') if ctrl => {
                if let Some(menu) = self.menu.as_mut() {
                    menu.previous();
                }
                IvyOutcome::Stay
            }
            KeyCode::Char('n' | 'j') if ctrl => {
                if let Some(menu) = self.menu.as_mut() {
                    menu.next();
                }
                IvyOutcome::Stay
            }
            _ => IvyOutcome::Stay,
        }
    }

    /// Drive the panel by one key event.
    #[expect(clippy::too_many_lines, reason = "the panel key map")]
    pub fn handle_key(&mut self, key: KeyEvent) -> IvyOutcome {
        if key.kind != KeyEventKind::Press {
            return IvyOutcome::Stay;
        }
        if self.menu.is_some() {
            return self.handle_menu_key(key);
        }
        self.hint = None;
        if !self.takes_text()
            && let Some(outcome) = self.handle_list_key(key)
        {
            return outcome;
        }
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        let alt = key.modifiers.contains(KeyModifiers::ALT);
        match key.code {
            KeyCode::Esc if self.typing == Typing::KeyedFilter => {
                self.typing = Typing::Keys;
                self.clear_query();
                IvyOutcome::Stay
            }
            KeyCode::Esc => IvyOutcome::Close,
            KeyCode::Char('c') if ctrl => IvyOutcome::Close,
            KeyCode::Char('g') if ctrl => {
                self.clear_query();
                self.marked.clear();
                IvyOutcome::Close
            }
            KeyCode::Char('o') if alt => {
                self.open_menu();
                IvyOutcome::Stay
            }
            KeyCode::Char('s') if ctrl => {
                self.toggle_preview();
                IvyOutcome::Stay
            }
            KeyCode::Char('a') if alt => {
                self.mark_all();
                IvyOutcome::Stay
            }
            KeyCode::Enter => self.accept_default(),
            KeyCode::Tab => {
                if self.multi_select {
                    self.toggle_mark_and_advance();
                } else {
                    self.hint = Some("TAB has nothing to insert here".to_owned());
                }
                IvyOutcome::Stay
            }
            KeyCode::Down => {
                self.move_next();
                IvyOutcome::Stay
            }
            KeyCode::Up => {
                self.move_previous();
                IvyOutcome::Stay
            }
            KeyCode::Char('n' | 'j') if ctrl => {
                self.move_next();
                IvyOutcome::Stay
            }
            KeyCode::Char('p' | 'k') if ctrl => {
                self.move_previous();
                IvyOutcome::Stay
            }
            KeyCode::Home => {
                self.select(0);
                IvyOutcome::Stay
            }
            KeyCode::End => {
                self.select(self.visible.len().saturating_sub(1));
                IvyOutcome::Stay
            }
            KeyCode::Char('<') if alt => {
                self.select(0);
                IvyOutcome::Stay
            }
            KeyCode::Char('>') if alt => {
                self.select(self.visible.len().saturating_sub(1));
                IvyOutcome::Stay
            }
            KeyCode::PageDown => {
                self.page_forward();
                IvyOutcome::Stay
            }
            KeyCode::PageUp => {
                self.page_back();
                IvyOutcome::Stay
            }
            KeyCode::Char('v') if ctrl => {
                self.page_forward();
                IvyOutcome::Stay
            }
            KeyCode::Char('v') if alt => {
                self.page_back();
                IvyOutcome::Stay
            }
            KeyCode::Char('a') if ctrl => {
                self.cursor = 0;
                IvyOutcome::Stay
            }
            KeyCode::Char('e') if ctrl => {
                self.cursor = self.query.len();
                IvyOutcome::Stay
            }
            KeyCode::Char('l') if ctrl => {
                self.clear_query();
                IvyOutcome::Stay
            }
            KeyCode::Char('w') if ctrl => {
                self.delete_word_before_cursor();
                IvyOutcome::Stay
            }
            KeyCode::Char('u') if ctrl => {
                self.delete_to_start();
                IvyOutcome::Stay
            }
            KeyCode::Char('y') if ctrl => IvyOutcome::Stay,
            KeyCode::Backspace => {
                self.delete_before_cursor();
                IvyOutcome::Stay
            }
            KeyCode::Char(_) if !self.takes_text() => IvyOutcome::Stay,
            KeyCode::Char(character) if !ctrl && !alt => {
                let mut text = String::new();
                text.push(character);
                self.insert(&text);
                IvyOutcome::Stay
            }
            _ => IvyOutcome::Stay,
        }
    }

    fn preview_visible(&self, viewport: Rect) -> bool {
        self.preview_active()
            && viewport.width >= PREVIEW_MIN_WIDTH
            && viewport.height >= PREVIEW_MIN_HEIGHT
    }

    fn preview_area(&self, area: Rect, viewport: Rect) -> Option<Rect> {
        if !self.preview_visible(viewport) {
            return None;
        }
        let wanted = if area.width >= 160 {
            area.width / 2
        } else {
            area.width * 45 / 100
        };
        let preview_width = wanted.max(PREVIEW_MIN_WIDTH_PANE).min(
            area.width
                .saturating_sub(PREVIEW_MIN_LIST_WIDTH + PREVIEW_GAP),
        );
        if preview_width < PREVIEW_MIN_WIDTH_PANE {
            return None;
        }
        let list_width = area.width.saturating_sub(preview_width + PREVIEW_GAP);
        if list_width < PREVIEW_MIN_LIST_WIDTH {
            return None;
        }
        Some(Rect::new(
            area.x + list_width + PREVIEW_GAP,
            area.y + 2,
            preview_width,
            area.height.saturating_sub(2),
        ))
    }

    fn status_text(&self) -> String {
        if self.menu.is_some() {
            let count = self.menu.as_ref().map_or(0, |menu| menu.actions().len());
            return format!("{count} actions \u{b7} enter to run \u{b7} esc to go back");
        }
        let mut status = if self.visible.is_empty() {
            "no matches".to_owned()
        } else {
            format!("{}/{}", self.selected + 1, self.visible.len())
        };
        if self.multi_select {
            status.push_str(" \u{b7} TAB select");
        }
        if let Some(hint) = &self.hint {
            status.push_str(" \u{b7} ");
            status.push_str(hint);
        }
        if self.has_secondary() && self.typing == Typing::Filter {
            status.push_str(" \u{b7} M-o actions");
        }
        if !self.source.is_empty() {
            status.push_str(" \u{b7} ");
            status.push_str(&self.source);
        }
        status
    }

    /// The columns `page` lays out with in `list_width`: the detail
    /// column starts after the widest badge and label on the page and
    /// is as wide as its widest detail, capped at a third of the list,
    /// and the right-hand texts keep the width of the widest one.
    fn columns(&self, page: &[ListRow], list_width: usize) -> Columns {
        let candidates = page.iter().filter_map(|entry| match entry {
            ListRow::Candidate(offset) => Some(&self.visible[*offset]),
            ListRow::Header(_) => None,
        });
        let (mut lead, mut detail, mut right) = (0, 0, 0);
        for candidate in candidates {
            let badge = candidate.badge.map_or(0, |_| 2);
            lead = lead.max(badge + candidate.label.width());
            detail = detail.max(
                candidate
                    .detail
                    .as_deref()
                    .map_or(0, UnicodeWidthStr::width),
            );
            right = right.max(candidate.right.as_deref().map_or(0, UnicodeWidthStr::width));
        }
        let detail = detail.min(list_width / 3);
        let reserved = |width: usize| if width > 0 { width + COLUMN_GAP } else { 0 };
        let room = list_width.saturating_sub(PREFIX_WIDTH + reserved(detail) + reserved(right));
        Columns {
            lead: lead.min(room).max(1),
            detail,
        }
    }

    #[expect(clippy::too_many_arguments, reason = "the pane geometry and the theme")]
    fn render_list(
        &self,
        area: Rect,
        list_width: usize,
        list_start: u16,
        list_rows: usize,
        status_row: u16,
        buf: &mut Buffer,
        theme: &crate::theme::Theme,
    ) {
        let selected_style = Style::default()
            .fg(theme.overlay_selected_fg)
            .bg(theme.overlay_selected_bg)
            .add_modifier(Modifier::BOLD);
        let plain_style = Style::default().fg(theme.overlay_fg);
        let muted_style = Style::default().fg(theme.muted_fg);
        let page = self.page(list_rows);
        let columns = self.columns(&page, list_width);
        let column = |offset: usize| area.x.saturating_add(u16::try_from(offset).unwrap_or(0));
        for (position, entry) in page.iter().enumerate() {
            let row = list_start.saturating_add(u16::try_from(position).unwrap_or(0));
            if row >= status_row {
                break;
            }
            let offset = match entry {
                ListRow::Header(group) => {
                    Self::render_group_header(area, row, group, list_width, buf, theme);
                    continue;
                }
                ListRow::Candidate(offset) => *offset,
            };
            let candidate = &self.visible[offset];
            let selected = offset == self.selected;
            let marked = self.marked.contains(&candidate.id);
            let prefix = if selected {
                "> "
            } else if marked {
                "* "
            } else {
                "  "
            };
            let style = if selected {
                selected_style
            } else if candidate.disabled.is_some() {
                muted_style
            } else {
                plain_style
            };
            let quiet = if selected {
                muted_style.bg(theme.overlay_selected_bg)
            } else {
                muted_style
            };
            if selected {
                buf.set_string(area.x, row, " ".repeat(list_width), selected_style);
            }
            buf.set_string(area.x, row, prefix, style);
            let mut x = column(PREFIX_WIDTH);
            let mut label_width = columns.lead;
            if let Some(badge) = candidate.badge {
                let badge_style = match badge {
                    '*' => quiet.fg(theme.success_fg),
                    '!' => quiet.fg(theme.warning_fg),
                    '\u{2717}' => quiet.fg(theme.tool_error_fg),
                    _ => quiet,
                };
                buf.set_string(x, row, format!("{badge} "), badge_style);
                x = x.saturating_add(2);
                label_width = label_width.saturating_sub(2);
            }
            let matched = score(&self.query, &candidate.label, Scheme::Path);
            let ranges = matched
                .as_ref()
                .map(|matched| highlight_ranges(&candidate.label, &matched.indices))
                .unwrap_or_default();
            let mut used = 0_usize;
            for (start, grapheme) in candidate.label.grapheme_indices(true) {
                let grapheme_width = grapheme.width();
                if used + grapheme_width > label_width {
                    break;
                }
                let mut cell_style = style;
                if ranges.iter().any(|range| range.contains(&start)) {
                    cell_style = cell_style.add_modifier(Modifier::BOLD);
                    if selected {
                        cell_style = cell_style.add_modifier(Modifier::UNDERLINED);
                    }
                }
                buf.set_string(x, row, grapheme, cell_style);
                x = x.saturating_add(u16::try_from(grapheme_width).unwrap_or(1));
                used += grapheme_width;
            }
            let detail_start = PREFIX_WIDTH + columns.lead + COLUMN_GAP;
            if let Some(detail) = candidate.detail.as_deref().filter(|text| !text.is_empty()) {
                let detail = truncate_to_width(detail, columns.detail, "");
                buf.set_string(column(detail_start), row, &detail, quiet);
                x = column(detail_start + detail.width());
            }
            if let Some(right) = candidate.right.as_deref().filter(|text| !text.is_empty()) {
                let right_start = column(list_width.saturating_sub(right.width()));
                if right_start >= x {
                    buf.set_string(right_start, row, right, quiet);
                }
            }
        }
    }

    /// Paints the divider between the list and `preview`, joining the
    /// rule on `separator_row` when the band draws one.
    fn render_divider(
        preview: Rect,
        separator_row: Option<u16>,
        buf: &mut Buffer,
        theme: &crate::theme::Theme,
    ) {
        let x = preview.x.saturating_sub(PREVIEW_GAP - 1);
        let style = Style::default().fg(theme.muted_fg);
        for row in preview.y..preview.bottom() {
            buf.set_string(x, row, "\u{2502}", style);
        }
        if let Some(row) = separator_row {
            buf.set_string(x, row, "\u{252c}", style);
        }
    }

    fn render_group_header(
        area: Rect,
        row: u16,
        group: &str,
        list_width: usize,
        buf: &mut Buffer,
        theme: &crate::theme::Theme,
    ) {
        let header = truncate_to_width(group, list_width, "");
        let style = Style::default()
            .fg(theme.muted_fg)
            .add_modifier(Modifier::BOLD);
        buf.set_string(area.x, row, &header, style);
    }

    fn render_menu(
        &self,
        area: Rect,
        list_start: u16,
        status_row: u16,
        buf: &mut Buffer,
        theme: &crate::theme::Theme,
    ) {
        let Some(menu) = &self.menu else {
            return;
        };
        let width = usize::from(area.width);
        let header = truncate_to_width(menu.candidate().label.as_str(), width, "");
        buf.set_string(
            area.x,
            list_start,
            &header,
            Style::default()
                .fg(theme.overlay_fg)
                .add_modifier(Modifier::BOLD),
        );
        let actions_start = list_start.saturating_add(1);
        let rows = usize::from(status_row.saturating_sub(actions_start));
        let selected_style = Style::default()
            .fg(theme.overlay_selected_fg)
            .bg(theme.overlay_selected_bg)
            .add_modifier(Modifier::BOLD);
        let plain_style = Style::default().fg(theme.overlay_fg);
        let muted_style = Style::default().fg(theme.muted_fg);
        let first = menu.selected().saturating_sub(rows.saturating_sub(1));
        for (index, action) in menu.actions().iter().enumerate().skip(first).take(rows) {
            let row = actions_start.saturating_add(u16::try_from(index - first).unwrap_or(0));
            let selected = index == menu.selected();
            let marker = if selected { "> " } else { "  " };
            let style = if selected {
                selected_style
            } else if action.enabled {
                plain_style
            } else {
                muted_style
            };
            buf.set_string(area.x, row, marker, style);
            let label = truncate_to_width(&action.label, width.saturating_sub(2), "");
            buf.set_string(area.x.saturating_add(2), row, &label, style);
        }
    }

    fn render_preview(&self, area: Rect, buf: &mut Buffer, theme: &crate::theme::Theme) {
        let width = usize::from(area.width);
        let style = Style::default().fg(theme.muted_fg);
        let lines: Vec<String> = match self.preview.state() {
            PreviewState::Ready(preview) => preview.lines.clone(),
            PreviewState::Failed(error) => vec![error.clone()],
            PreviewState::Loading => vec!["loading".to_owned()],
            PreviewState::Idle if self.preview_due.is_some() => vec!["loading".to_owned()],
            PreviewState::Idle => Vec::new(),
        };
        for (offset, line) in lines.iter().take(usize::from(area.height)).enumerate() {
            let row = area.y.saturating_add(u16::try_from(offset).unwrap_or(0));
            let text = truncate_to_width(line, width, "");
            buf.set_string(area.x, row, &text, style);
        }
    }

    fn render_status(
        &self,
        area: Rect,
        status_row: u16,
        width: usize,
        buf: &mut Buffer,
        theme: &crate::theme::Theme,
    ) {
        let status = truncate_to_width(&self.status_text(), width, "");
        buf.set_string(
            area.x,
            status_row,
            &status,
            Style::default().fg(theme.muted_fg),
        );
    }

    /// Rows the inline band reserves for a frame of `area`.
    ///
    /// The tiers follow the frame table: a wide frame gets a taller
    /// band, and a narrow or short frame keeps three candidate rows.
    #[must_use]
    pub fn band_height(area: Rect) -> u16 {
        let (width, height) = (area.width, area.height);
        if width >= 160 && height >= 40 {
            16
        } else if width >= 120 && height >= 40 {
            14
        } else if width >= 100 && height >= 30 {
            10
        } else if width >= 80 && height >= 24 {
            8
        } else {
            CHROME_ROWS + MIN_LIST_ROWS
        }
    }

    /// Select the visible candidate on screen row `row` of `area`.
    ///
    /// Returns whether `row` belongs to the band. A click on the query,
    /// separator, group header, blank chrome or status rows is consumed
    /// without changing the selection.
    pub fn click(&mut self, area: Rect, row: u16) -> bool {
        if !self.open {
            return false;
        }
        let separator =
            area.height >= CHROME_ROWS + MIN_LIST_ROWS && area.width >= SEPARATOR_MIN_WIDTH;
        let list_start = area.y.saturating_add(if separator { 2 } else { 1 });
        let status_row = area.y.saturating_add(area.height.saturating_sub(1));
        if row < list_start || row >= status_row {
            return true;
        }
        let offset = usize::from(row - list_start);
        if self.menu.is_none()
            && offset < self.page_rows
            && let Some(ListRow::Candidate(index)) = self.page(self.page_rows).get(offset)
        {
            self.select(*index);
        }
        true
    }

    /// Candidate rows for the available area at each size tier.
    fn list_rows(available: Rect) -> u16 {
        let (width, height) = (available.width, available.height);
        if width >= 160 && height >= 40 {
            12
        } else if width >= 120 && height >= 40 {
            10
        } else if width >= 100 && height >= 30 {
            6
        } else if width >= 80 && height >= 24 {
            5
        } else {
            MIN_LIST_ROWS
        }
    }
}

impl OverlayWidget for IvyPanel {
    fn measure(&self, available: Rect) -> Rect {
        let rows = Self::list_rows(available);
        let height = rows.saturating_add(CHROME_ROWS).min(available.height);
        let y = available.y + available.height.saturating_sub(height);
        Rect::new(available.x, y, available.width, height)
    }

    fn render(&mut self, area: Rect, buf: &mut Buffer, ctx: &OverlayCtx<'_>) {
        if area.height == 0 || area.width == 0 {
            return;
        }
        let _ = self.preview_tick(Instant::now());
        let theme = ctx.theme;
        let width = usize::from(area.width);
        let separator =
            area.height >= CHROME_ROWS + MIN_LIST_ROWS && area.width >= SEPARATOR_MIN_WIDTH;
        let list_rows = usize::from(
            area.height
                .saturating_sub(if separator { CHROME_ROWS } else { 2 })
                .max(1),
        )
        .min(usize::from(Self::list_rows(ctx.viewport)));
        self.page_rows = list_rows.max(1);
        self.clamp_scroll();

        let query_row = area.y;
        let prompt_style = Style::default().fg(theme.overlay_fg);
        buf.set_string(area.x, query_row, PROMPT, prompt_style);
        let query_width = width.saturating_sub(PROMPT.width());
        let query_start = usize::from(area.x) + PROMPT.width();
        let (shown, shown_style) = if self.takes_text() {
            (self.query.as_str(), prompt_style)
        } else {
            ("/ to filter", Style::default().fg(theme.muted_fg))
        };
        buf.set_string(
            u16::try_from(query_start).unwrap_or(u16::MAX),
            query_row,
            truncate_to_width(shown, query_width, ""),
            shown_style,
        );
        let cursor_width = self.query[..self.cursor].width().min(query_width);
        let cursor_x = query_start.saturating_add(cursor_width);
        if self.takes_text() && cursor_x < usize::from(area.x) + width {
            let cursor_x = u16::try_from(cursor_x).unwrap_or(u16::MAX);
            buf[(cursor_x, query_row)]
                .set_symbol(" ")
                .set_style(Style::default().add_modifier(Modifier::REVERSED));
        }

        let list_start = area.y.saturating_add(if separator { 2 } else { 1 });
        let status_row = area.y + area.height.saturating_sub(1);
        if separator {
            let separator_row = area.y.saturating_add(1);
            let rule = "\u{2500}".repeat(width);
            buf.set_string(
                area.x,
                separator_row,
                &rule,
                Style::default().fg(theme.muted_fg),
            );
        }
        if self.menu.is_some() {
            self.render_menu(area, list_start, status_row, buf, theme);
            self.render_status(area, status_row, width, buf, theme);
            return;
        }
        let preview_area = self.preview_area(area, ctx.viewport);
        let list_width = preview_area.map_or(area.width, |preview| {
            preview.x.saturating_sub(area.x).saturating_sub(PREVIEW_GAP)
        });
        self.render_list(
            area,
            usize::from(list_width),
            list_start,
            list_rows,
            status_row,
            buf,
            theme,
        );
        if let Some(preview) = preview_area {
            let separator_row = separator.then(|| area.y.saturating_add(1));
            Self::render_divider(preview, separator_row, buf, theme);
            self.render_preview(preview, buf, theme);
        }
        if area.height >= 2 {
            self.render_status(area, status_row, usize::from(list_width), buf, theme);
        }
    }

    fn handle_key(&mut self, key: KeyEvent) -> OverlayAction {
        match IvyPanel::handle_key(self, key) {
            IvyOutcome::Stay => OverlayAction::Stay,
            IvyOutcome::Close => OverlayAction::Close,
            IvyOutcome::Accept(candidates) => {
                let values: Vec<serde_json::Value> = candidates
                    .iter()
                    .map(|candidate| serde_json::Value::String(candidate_value(candidate)))
                    .collect();
                if values.len() == 1 {
                    OverlayAction::Resolve(values[0].clone())
                } else {
                    OverlayAction::Resolve(serde_json::Value::Array(values))
                }
            }
            IvyOutcome::Action { action, candidate } => OverlayAction::Resolve(serde_json::json!({
                "action": action.id().0,
                "candidate": candidate_value(&candidate),
            })),
        }
    }

    fn handle_paste(&mut self, text: &str) {
        let filtered: String = text
            .chars()
            .filter(|character| !character.is_control())
            .collect();
        if !filtered.is_empty() {
            self.insert(&filtered);
        }
    }

    fn footer_hint(&self) -> &'static str {
        if self.menu.is_some() {
            return "enter to run \u{b7} esc to go back";
        }
        match self
            .visible
            .get(self.selected)
            .or_else(|| self.all.first())
            .map(|candidate| candidate.kind)
        {
            Some(CandidateKind::Session) => {
                "type to filter \u{b7} enter to resume \u{b7} esc to dismiss"
            }
            Some(CandidateKind::Model) => {
                "type to filter \u{b7} enter to switch \u{b7} esc to dismiss"
            }
            Some(CandidateKind::Jump) => {
                "type to filter \u{b7} enter to focus \u{b7} esc to dismiss"
            }
            Some(CandidateKind::Mcp) => {
                "type to filter \u{b7} enter to restart or log in \u{b7} esc to dismiss"
            }
            Some(CandidateKind::Rewind) => {
                "type to filter \u{b7} enter to rewind \u{b7} esc to dismiss"
            }
            Some(CandidateKind::Mode | CandidateKind::Permission) => {
                "type to filter \u{b7} enter to set \u{b7} esc to dismiss"
            }
            Some(CandidateKind::Command) => {
                "type to filter \u{b7} enter to run \u{b7} esc to dismiss"
            }
            Some(CandidateKind::Agent) if !self.takes_text() => {
                "x stop \u{b7} X stop all \u{b7} y copy id \u{b7} / filter \u{b7} enter to open \u{b7} esc to dismiss"
            }
            Some(CandidateKind::Agent) if self.typing == Typing::KeyedFilter => {
                "type to filter \u{b7} enter to open \u{b7} esc to stop filtering"
            }
            Some(CandidateKind::Agent) => {
                "type to filter \u{b7} enter to open \u{b7} esc to dismiss"
            }
            Some(CandidateKind::Usage) if !self.takes_text() => {
                "j/k to move \u{b7} / filter \u{b7} esc to dismiss"
            }
            Some(CandidateKind::Usage) => "type to filter \u{b7} esc to stop filtering",
            _ => "type to filter \u{b7} enter to insert \u{b7} esc to dismiss",
        }
    }
}

fn candidate_value(candidate: &Candidate) -> String {
    match &candidate.payload {
        CandidatePayload::Path(path) | CandidatePayload::Session(path) => {
            path.to_string_lossy().into_owned()
        }
        CandidatePayload::Text(text) | CandidatePayload::Action(text) => text.clone(),
        CandidatePayload::Index(index) => index.to_string(),
    }
}

#[cfg(test)]
mod tests {
    use crossbeam_channel::{Receiver, Sender, unbounded};

    use ratatui::crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
    use ratatui::layout::Rect;

    use super::*;
    use crate::overlay::widget::OverlayCtx;
    use crate::theme::Theme;

    fn candidate(index: u64, label: &str) -> Candidate {
        Candidate {
            id: CandidateId(index),
            kind: CandidateKind::File,
            label: label.to_owned(),
            detail: None,
            right: None,
            group: None,
            badge: None,
            preview: None,
            actions: Vec::new(),
            disabled: None,
            payload: CandidatePayload::Path(label.into()),
            range: None,
        }
    }

    fn preview_candidate(index: u64, label: &str, text: &str) -> Candidate {
        let mut row = candidate(index, label);
        row.preview = Some(PreviewSpec::Text(text.to_owned()));
        row
    }

    fn grouped_candidate(index: u64, label: &str, group: &str) -> Candidate {
        let mut row = candidate(index, label);
        row.group = Some(group.to_owned());
        row
    }

    fn panel() -> IvyPanel {
        IvyPanel::new(
            "files",
            vec![
                candidate(0, "alpha"),
                candidate(1, "beta"),
                candidate(2, "gamma"),
            ],
        )
    }

    fn key(code: KeyCode) -> KeyEvent {
        KeyEvent::new(code, KeyModifiers::NONE)
    }

    fn ctrl(character: char) -> KeyEvent {
        KeyEvent::new(KeyCode::Char(character), KeyModifiers::CONTROL)
    }

    fn alt(character: char) -> KeyEvent {
        KeyEvent::new(KeyCode::Char(character), KeyModifiers::ALT)
    }

    fn render(panel: &mut IvyPanel, width: u16, height: u16) -> Buffer {
        let area = Rect::new(0, 0, width, height);
        let mut buffer = Buffer::empty(area);
        let theme = Theme::default();
        let ctx = OverlayCtx {
            theme: &theme,
            viewport: area,
        };
        let modal = panel.measure(area);
        panel.render(modal, &mut buffer, &ctx);
        buffer
    }

    fn render_in(panel: &mut IvyPanel, area: Rect, viewport: Rect) -> Buffer {
        let mut buffer = Buffer::empty(area);
        let theme = Theme::default();
        let ctx = OverlayCtx {
            theme: &theme,
            viewport,
        };
        panel.render(area, &mut buffer, &ctx);
        buffer
    }

    fn row(buffer: &Buffer, y: u16, width: u16) -> String {
        (0..width)
            .map(|x| buffer[(x, y)].symbol())
            .collect::<String>()
            .trim_end()
            .to_owned()
    }

    fn accepted(outcome: IvyOutcome) -> Vec<String> {
        match outcome {
            IvyOutcome::Accept(candidates) => candidates
                .iter()
                .map(|candidate| candidate.label.clone())
                .collect(),
            other => panic!("expected accept, got {other:?}"),
        }
    }

    fn wait_for_preview(panel: &mut IvyPanel) {
        let deadline = Instant::now() + std::time::Duration::from_secs(2);
        loop {
            panel.preview_tick(Instant::now());
            if matches!(panel.preview_state(), PreviewState::Ready(_)) {
                return;
            }
            assert!(
                Instant::now() < deadline,
                "preview did not finish: {:?}",
                panel.preview_state()
            );
            std::thread::sleep(std::time::Duration::from_millis(1));
        }
    }

    #[test]
    fn render_shows_the_query_rows_and_status() {
        let mut panel = panel();
        let buffer = render(&mut panel, 80, 24);
        assert_eq!(row(&buffer, 16, 80), ">");
        assert!(row(&buffer, 17, 80).starts_with('\u{2500}'));
        assert!(row(&buffer, 18, 80).starts_with("> beta"));
        assert!(row(&buffer, 19, 80).starts_with("  alpha"));
        assert_eq!(row(&buffer, 23, 80), "1/3 \u{b7} M-o actions \u{b7} files");
    }

    #[test]
    fn render_uses_five_rows_at_80x24_and_ten_at_120x40() {
        let candidates: Vec<Candidate> = (0..12)
            .map(|index| candidate(index, &format!("file{index:02}")))
            .collect();
        let mut small = IvyPanel::new("files", candidates.clone());
        let small_buffer = render(&mut small, 80, 24);
        assert!(row(&small_buffer, 18, 80).starts_with("> file00"));
        assert!(row(&small_buffer, 22, 80).starts_with("  file04"));
        assert!(row(&small_buffer, 23, 80).starts_with("1/12"));

        let mut large = IvyPanel::new("files", candidates);
        let large_buffer = render(&mut large, 120, 40);
        assert!(row(&large_buffer, 29, 120).starts_with("> file00"));
        assert!(row(&large_buffer, 38, 120).starts_with("  file09"));
        assert!(row(&large_buffer, 39, 120).starts_with("1/12"));
    }

    #[test]
    fn grouped_rows_show_headers_and_clicking_one_keeps_the_selection() {
        let candidates = vec![
            grouped_candidate(0, "alpha", "Today"),
            grouped_candidate(1, "beta", "Today"),
            grouped_candidate(2, "gamma", "Yesterday"),
        ];
        let mut panel = IvyPanel::new("sessions", candidates).with_preserve_order(true);
        let area = Rect::new(0, 0, 120, 14);
        let viewport = Rect::new(0, 0, 120, 40);
        let buffer = render_in(&mut panel, area, viewport);
        assert_eq!(row(&buffer, 2, 120), "Today");
        assert!(row(&buffer, 3, 120).starts_with("> alpha"));
        assert!(row(&buffer, 4, 120).starts_with("  beta"));
        assert_eq!(row(&buffer, 5, 120), "Yesterday");
        assert!(row(&buffer, 6, 120).starts_with("  gamma"));

        panel.select_index(2);
        assert!(panel.click(area, 2));
        assert_eq!(panel.selected_index(), 2);
    }

    #[test]
    fn group_headers_are_skipped_when_they_would_leave_too_few_candidates() {
        let candidates = vec![
            grouped_candidate(0, "alpha", "Today"),
            grouped_candidate(1, "beta", "Yesterday"),
            grouped_candidate(2, "gamma", "Tomorrow"),
        ];
        let mut panel = IvyPanel::new("sessions", candidates).with_preserve_order(true);
        let area = Rect::new(0, 0, 60, 6);
        let viewport = Rect::new(0, 0, 60, 20);
        let buffer = render_in(&mut panel, area, viewport);
        assert!(row(&buffer, 1, 60).starts_with("> alpha"));
        assert!(row(&buffer, 2, 60).starts_with("  beta"));
        assert!(row(&buffer, 3, 60).starts_with("  gamma"));
    }

    #[test]
    fn group_headers_keep_the_selected_row_visible_when_scrolled() {
        let mut candidates = Vec::new();
        for group in 0..7 {
            for index in 0..2 {
                let id = group * 2 + index;
                candidates.push(grouped_candidate(
                    id,
                    &format!("item{id:02}"),
                    &format!("group{group}"),
                ));
            }
        }
        let mut panel = IvyPanel::new("sessions", candidates).with_preserve_order(true);
        panel.select_index(13);
        let area = Rect::new(0, 0, 120, 14);
        let viewport = Rect::new(0, 0, 120, 40);
        let buffer = render_in(&mut panel, area, viewport);
        assert!(row(&buffer, 11, 120).starts_with("> item13"));
    }

    fn providers(groups: u64, per_group: u64) -> Vec<Candidate> {
        let mut candidates = Vec::new();
        for group in 0..groups {
            for index in 0..per_group {
                let id = group * per_group + index;
                candidates.push(grouped_candidate(
                    id,
                    &format!("model{id:02}"),
                    &format!("provider{group}"),
                ));
            }
        }
        candidates
    }

    #[test]
    fn group_headers_show_when_groups_outnumber_the_page() {
        let mut panel = IvyPanel::new("models", providers(8, 3)).with_preserve_order(true);
        let area = Rect::new(0, 0, 80, 8);
        let viewport = Rect::new(0, 0, 80, 24);
        let buffer = render_in(&mut panel, area, viewport);
        assert_eq!(row(&buffer, 2, 80), "provider0");
        assert!(row(&buffer, 3, 80).starts_with("> model00"));
    }

    #[test]
    fn a_query_keeps_each_group_one_header() {
        // "ab" matches every row; the middle row scores between the two
        // rows of group A, so a plain score sort splits A in two and its
        // header repeats. Groups must move as blocks instead.
        let candidates = vec![
            grouped_candidate(0, "ab", "A"),
            grouped_candidate(1, "axxb", "A"),
            grouped_candidate(2, "axb", "B"),
        ];
        let mut panel = IvyPanel::new("models", candidates).with_preserve_order(true);
        for character in "ab".chars() {
            assert_eq!(
                panel.handle_key(key(KeyCode::Char(character))),
                IvyOutcome::Stay
            );
        }
        let groups: Vec<&str> = panel
            .visible()
            .iter()
            .map(|candidate| candidate.group.as_deref().expect("grouped"))
            .collect();
        assert_eq!(groups, ["A", "A", "B"]);
    }

    #[test]
    fn reopening_a_closed_panel_clears_the_query() {
        let mut panel = panel();
        for character in "gam".chars() {
            panel.handle_key(key(KeyCode::Char(character)));
        }
        assert_eq!(panel.visible().len(), 1);
        panel.close();
        panel.open();
        assert_eq!(panel.query(), "");
        assert_eq!(panel.visible().len(), 3);
    }

    #[test]
    fn scrolling_into_a_group_pins_its_header_on_top() {
        let mut panel = IvyPanel::new("models", providers(2, 8)).with_preserve_order(true);
        let area = Rect::new(0, 0, 80, 8);
        let viewport = Rect::new(0, 0, 80, 24);
        panel.select_index(6);
        let buffer = render_in(&mut panel, area, viewport);
        assert_eq!(row(&buffer, 2, 80), "provider0");
        assert!(row(&buffer, 6, 80).starts_with("> model06"));

        panel.select_index(15);
        panel.select_index(10);
        let buffer = render_in(&mut panel, area, viewport);
        assert_eq!(row(&buffer, 2, 80), "provider1");
        assert!(row(&buffer, 3, 80).starts_with("> model10"));
        assert!(panel.click(area, 2));
        assert_eq!(panel.selected_index(), 10);
    }

    #[test]
    fn a_single_row_area_shows_only_the_query() {
        let mut panel = panel();
        let buffer = render(&mut panel, 80, 1);
        assert_eq!(row(&buffer, 0, 80), ">");
    }

    #[test]
    fn typing_filters_and_enter_resolves_the_path() {
        let mut panel = panel();
        for character in "gam".chars() {
            assert_eq!(
                panel.handle_key(key(KeyCode::Char(character))),
                IvyOutcome::Stay
            );
        }
        assert_eq!(panel.visible().len(), 1);
        assert_eq!(panel.visible()[0].label, "gamma");
        assert_eq!(accepted(panel.handle_key(key(KeyCode::Enter))), ["gamma"]);
    }

    #[test]
    fn navigation_moves_the_selection_without_changing_the_query() {
        let mut panel = panel();
        assert_eq!(panel.handle_key(ctrl('n')), IvyOutcome::Stay);
        assert_eq!(panel.selected_index(), 1);
        assert_eq!(panel.handle_key(key(KeyCode::Down)), IvyOutcome::Stay);
        assert_eq!(panel.selected_index(), 2);
        assert_eq!(panel.handle_key(key(KeyCode::Down)), IvyOutcome::Stay);
        assert_eq!(panel.selected_index(), 2);
        assert_eq!(panel.handle_key(ctrl('p')), IvyOutcome::Stay);
        assert_eq!(panel.selected_index(), 1);
        assert_eq!(panel.handle_key(key(KeyCode::Home)), IvyOutcome::Stay);
        assert_eq!(panel.selected_index(), 0);
        assert_eq!(panel.handle_key(key(KeyCode::End)), IvyOutcome::Stay);
        assert_eq!(panel.selected_index(), 2);
        assert_eq!(panel.query(), "");
    }

    #[test]
    fn query_editing_follows_the_key_contract() {
        let mut panel = panel();
        for character in "abc def".chars() {
            panel.handle_key(key(KeyCode::Char(character)));
        }
        assert_eq!(panel.query(), "abc def");
        assert_eq!(panel.cursor(), 7);
        panel.handle_key(ctrl('w'));
        assert_eq!(panel.query(), "abc ");
        panel.handle_key(key(KeyCode::Char('x')));
        assert_eq!(panel.query(), "abc x");
        panel.handle_key(ctrl('a'));
        assert_eq!(panel.cursor(), 0);
        panel.handle_key(key(KeyCode::Backspace));
        assert_eq!(panel.query(), "abc x");
        panel.handle_key(ctrl('e'));
        assert_eq!(panel.cursor(), 5);
        panel.handle_key(ctrl('u'));
        assert_eq!(panel.query(), "");
        assert_eq!(panel.cursor(), 0);
        for character in "xyz".chars() {
            panel.handle_key(key(KeyCode::Char(character)));
        }
        panel.handle_key(ctrl('l'));
        assert_eq!(panel.query(), "");
    }

    #[test]
    fn esc_keeps_the_query_and_ctrl_g_clears_it() {
        let mut panel = panel();
        for character in "al".chars() {
            panel.handle_key(key(KeyCode::Char(character)));
        }
        assert_eq!(panel.handle_key(key(KeyCode::Esc)), IvyOutcome::Close);
        assert_eq!(panel.query(), "al");

        panel.open();
        assert_eq!(panel.handle_key(ctrl('g')), IvyOutcome::Close);
        assert_eq!(panel.query(), "");
    }

    #[test]
    fn esc_keeps_the_marked_set_and_ctrl_g_clears_it() {
        let mut panel = panel().with_multi_select(true);
        panel.handle_key(key(KeyCode::Tab));
        assert_eq!(panel.marked_ids().len(), 1);
        assert_eq!(panel.handle_key(key(KeyCode::Esc)), IvyOutcome::Close);
        assert_eq!(panel.marked_ids().len(), 1);

        panel.open();
        assert_eq!(panel.handle_key(ctrl('g')), IvyOutcome::Close);
        assert!(panel.marked_ids().is_empty());
    }

    #[test]
    fn a_disabled_candidate_cannot_be_resolved() {
        let mut disabled = candidate(0, "alpha");
        disabled.disabled = Some("in use".into());
        let mut panel = IvyPanel::new("files", vec![disabled]);
        assert_eq!(panel.handle_key(key(KeyCode::Enter)), IvyOutcome::Stay);
    }

    #[test]
    fn tab_on_a_single_select_surface_is_a_no_op_with_a_hint() {
        let mut panel = panel();
        assert_eq!(panel.selected_index(), 0);
        assert_eq!(panel.handle_key(key(KeyCode::Tab)), IvyOutcome::Stay);
        assert_eq!(panel.selected_index(), 0);
        assert!(panel.marked_ids().is_empty());
        assert!(
            panel
                .status_text()
                .contains("TAB has nothing to insert here")
        );

        panel.handle_key(key(KeyCode::Down));
        assert!(
            !panel
                .status_text()
                .contains("TAB has nothing to insert here")
        );
    }

    #[test]
    fn multi_select_is_refused_on_non_file_surfaces() {
        let mut session = candidate(0, "session");
        session.kind = CandidateKind::Session;
        let panel = IvyPanel::new("sessions", vec![session]).with_multi_select(true);
        assert!(!panel.multi_select());

        let file = candidate(1, "file");
        let panel = IvyPanel::new("files", vec![file]).with_multi_select(true);
        assert!(panel.multi_select());

        let mut model = candidate(0, "model");
        model.kind = CandidateKind::Model;
        let panel = IvyPanel::new("models", vec![model]).with_multi_select(true);
        assert!(!panel.multi_select());
    }

    #[test]
    fn a_mark_stays_on_its_file_when_a_refresh_renumbers_the_rows() {
        let mut panel = IvyPanel::new("files", vec![candidate(0, "a.rs"), candidate(1, "b.rs")])
            .with_multi_select(true);
        assert_eq!(panel.handle_key(key(KeyCode::Tab)), IvyOutcome::Stay);

        panel.set_candidates(vec![
            candidate(0, "new.rs"),
            candidate(1, "a.rs"),
            candidate(2, "b.rs"),
        ]);
        assert_eq!(panel.marked_ids(), vec![CandidateId(1)]);
    }

    #[test]
    fn tab_marks_candidates_and_enter_accepts_them_in_list_order() {
        let mut panel = panel().with_multi_select(true);
        assert_eq!(panel.handle_key(key(KeyCode::Tab)), IvyOutcome::Stay);
        assert_eq!(panel.selected_index(), 1);
        assert_eq!(panel.handle_key(key(KeyCode::Tab)), IvyOutcome::Stay);
        assert_eq!(panel.selected_index(), 2);
        assert_eq!(panel.marked_ids().len(), 2);
        let visible: Vec<String> = panel
            .visible()
            .iter()
            .map(|candidate| candidate.label.clone())
            .collect();
        assert_eq!(
            accepted(panel.handle_key(key(KeyCode::Enter))),
            visible[..2]
        );
    }

    #[test]
    fn alt_a_marks_every_visible_candidate() {
        let mut panel = panel().with_multi_select(true);
        assert_eq!(panel.handle_key(alt('a')), IvyOutcome::Stay);
        assert_eq!(panel.marked_ids().len(), 3);
        let visible: Vec<String> = panel
            .visible()
            .iter()
            .map(|candidate| candidate.label.clone())
            .collect();
        assert_eq!(accepted(panel.handle_key(key(KeyCode::Enter))), visible);
    }

    #[test]
    fn marked_rows_render_with_their_own_marker() {
        let mut panel = panel().with_multi_select(true);
        panel.handle_key(key(KeyCode::Tab));
        panel.handle_key(key(KeyCode::Tab));
        panel.handle_key(key(KeyCode::Home));
        let buffer = render(&mut panel, 80, 24);
        let labels: Vec<String> = panel
            .visible()
            .iter()
            .map(|candidate| candidate.label.clone())
            .collect();
        assert!(row(&buffer, 18, 80).starts_with(&format!("> {}", labels[0])));
        assert!(
            row(&buffer, 19, 80).starts_with(&format!("* {}", labels[1])),
            "row: {:?} labels: {:?}",
            row(&buffer, 19, 80),
            labels
        );
    }

    #[test]
    fn paging_moves_by_the_visible_list_height() {
        let candidates: Vec<Candidate> = (0..12)
            .map(|index| candidate(index, &format!("file{index:02}")))
            .collect();
        let mut panel = IvyPanel::new("files", candidates);
        render(&mut panel, 80, 24);
        assert_eq!(panel.page_rows, 5);
        panel.handle_key(key(KeyCode::PageDown));
        assert_eq!(panel.selected_index(), 5);
        panel.handle_key(key(KeyCode::PageDown));
        assert_eq!(panel.selected_index(), 10);
        panel.handle_key(key(KeyCode::PageUp));
        assert_eq!(panel.selected_index(), 5);
    }

    #[test]
    fn paste_inserts_at_the_cursor_without_control_characters() {
        let mut panel = panel();
        panel.handle_key(key(KeyCode::Char('a')));
        panel.handle_paste("l\tp");
        assert_eq!(panel.query(), "alp");
        assert_eq!(panel.cursor(), 3);
    }

    #[test]
    fn alt_o_opens_the_action_menu_and_esc_returns_to_the_list() {
        let mut panel = panel();
        assert_eq!(panel.handle_key(alt('o')), IvyOutcome::Stay);
        assert!(panel.menu().is_some());
        assert_eq!(panel.handle_key(key(KeyCode::Esc)), IvyOutcome::Stay);
        assert!(panel.menu().is_none());
        assert_eq!(panel.selected_index(), 0);
    }

    #[test]
    fn ctrl_g_from_the_menu_closes_and_clears_the_query() {
        let mut panel = panel();
        panel.handle_key(key(KeyCode::Char('a')));
        panel.handle_key(alt('o'));
        assert!(panel.menu().is_some());
        assert_eq!(panel.handle_key(ctrl('g')), IvyOutcome::Close);
        assert!(panel.menu().is_none());
        assert_eq!(panel.query(), "");
    }

    #[test]
    fn the_action_menu_runs_the_highlighted_action() {
        let mut panel = panel();
        let selected = panel.visible()[0].label.clone();
        panel.handle_key(alt('o'));
        assert_eq!(panel.handle_key(key(KeyCode::Down)), IvyOutcome::Stay);
        match panel.handle_key(key(KeyCode::Enter)) {
            IvyOutcome::Action { action, candidate } => {
                assert_eq!(action, Action::OpenFile);
                assert_eq!(candidate.label, selected);
            }
            other => panic!("expected an action, got {other:?}"),
        }
    }

    #[test]
    fn the_action_menu_keeps_the_highlight_visible() {
        let mut panel = panel();
        panel.handle_key(alt('o'));
        panel.handle_key(key(KeyCode::End));
        let buffer = render(&mut panel, 80, 24);
        assert!(
            row(&buffer, 22, 80).contains("Reveal in file manager"),
            "{:?}",
            row(&buffer, 22, 80)
        );
    }

    #[test]
    fn a_disabled_action_is_visible_and_refuses_to_run() {
        let mut disabled = candidate(0, "alpha");
        disabled.disabled = Some("in use".into());
        let mut panel = IvyPanel::new("files", vec![disabled]);
        panel.handle_key(alt('o'));
        assert!(panel.menu().is_some());
        assert_eq!(panel.handle_key(key(KeyCode::Enter)), IvyOutcome::Stay);
        assert!(panel.menu().is_some());
    }

    #[test]
    fn the_default_action_for_a_session_is_resume() {
        let mut row = candidate(0, "session");
        row.kind = CandidateKind::Session;
        row.payload = CandidatePayload::Session("/tmp/session".into());
        let mut panel = IvyPanel::new("sessions", vec![row]);
        match panel.handle_key(key(KeyCode::Enter)) {
            IvyOutcome::Action { action, .. } => assert_eq!(action, Action::ResumeSession),
            other => panic!("expected an action, got {other:?}"),
        }
    }

    #[test]
    fn a_refresh_keeps_the_selection_on_its_row_when_rows_move() {
        let mut panel = IvyPanel::new("agents", vec![candidate(0, "alpha"), candidate(1, "bravo")])
            .with_preserve_order(true);
        panel.select_index(1);
        panel.set_candidates(vec![
            candidate(0, "new"),
            candidate(1, "alpha"),
            candidate(2, "bravo"),
        ]);
        assert_eq!(
            panel.selected_candidate().map(|c| c.label.as_str()),
            Some("bravo")
        );
    }

    #[test]
    fn a_rows_new_preview_text_shows_at_once() {
        let mut panel = IvyPanel::new("files", vec![preview_candidate(0, "alpha", "first")]);
        panel.preview_tick(Instant::now() + PREVIEW_DELAY);
        wait_for_preview(&mut panel);
        panel.set_candidates(vec![preview_candidate(0, "alpha", "second")]);
        match panel.preview_state() {
            PreviewState::Ready(preview) => assert_eq!(preview.lines, ["second"]),
            other => panic!("expected the new text at once, got {other:?}"),
        }
        assert_eq!(panel.preview_deadline(), None);
    }

    #[test]
    fn a_wide_frame_paints_the_selected_preview() {
        let candidates = vec![preview_candidate(0, "alpha", "preview-body")];
        let mut panel = IvyPanel::new("files", candidates);
        panel.preview_tick(Instant::now() + PREVIEW_DELAY);
        wait_for_preview(&mut panel);
        let buffer = render(&mut panel, 120, 40);
        assert!(
            (0..40).any(|y| row(&buffer, y, 120).contains("preview-body")),
            "preview not painted"
        );
    }

    #[test]
    fn a_divider_parts_the_list_from_the_preview() {
        let candidates = vec![preview_candidate(0, "alpha", "preview-body")];
        let mut panel = IvyPanel::new("files", candidates);
        panel.preview_tick(Instant::now() + PREVIEW_DELAY);
        wait_for_preview(&mut panel);
        let buffer = render(&mut panel, 120, 40);
        let body = (0..40)
            .find(|&y| row(&buffer, y, 120).contains("preview-body"))
            .expect("preview painted");
        let cells: Vec<&str> = (0..120).map(|x| buffer[(x, body)].symbol()).collect();
        let at = (0..cells.len())
            .find(|&x| cells[x..].concat().starts_with("preview-body"))
            .unwrap();
        assert_eq!(cells[at - 3..at], [" ", "\u{2502}", " "]);
    }

    #[test]
    fn details_line_up_in_one_column() {
        let mut short = candidate(0, "a");
        short.detail = Some("first".to_owned());
        short.right = Some("1s".to_owned());
        let mut long = candidate(1, "a much longer label");
        long.detail = Some("second".to_owned());
        long.right = Some("10m 4s".to_owned());
        let mut panel = IvyPanel::new("files", vec![short, long]);
        let buffer = render(&mut panel, 80, 24);
        let column = |text: &str| {
            (0..24)
                .find_map(|y| row(&buffer, y, 80).find(text))
                .expect("detail painted")
        };
        assert!(column("first") > "> a".len());
        assert_eq!(column("first"), column("second"));
    }

    #[test]
    fn the_selection_fills_its_whole_row() {
        let mut first = candidate(0, "alpha");
        first.right = Some("4s".to_owned());
        let mut second = candidate(1, "beta");
        second.right = Some("12s".to_owned());
        let mut panel = IvyPanel::new("files", vec![first, second]);
        let buffer = render(&mut panel, 80, 24);
        let theme = Theme::default();
        let selected = (0..24)
            .find(|&y| row(&buffer, y, 80).starts_with("> "))
            .expect("selected row painted");
        assert!(
            (0..80).all(|x| buffer[(x, selected)].bg == theme.overlay_selected_bg),
            "{:?}",
            row(&buffer, selected, 80)
        );
    }

    #[test]
    fn a_small_frame_keeps_the_preview_hidden_even_when_enabled() {
        let candidates = vec![preview_candidate(0, "alpha", "preview-body")];
        let mut panel = IvyPanel::new("files", candidates);
        panel.preview_tick(Instant::now() + PREVIEW_DELAY);
        wait_for_preview(&mut panel);
        let buffer = render(&mut panel, 80, 24);
        assert!(
            (0..24).all(|y| !row(&buffer, y, 80).contains("preview-body")),
            "preview painted at 80x24"
        );
    }

    #[test]
    fn ctrl_s_toggles_the_preview() {
        let candidates = vec![preview_candidate(0, "alpha", "preview-body")];
        let mut panel = IvyPanel::new("files", candidates);
        panel.preview_tick(Instant::now() + PREVIEW_DELAY);
        wait_for_preview(&mut panel);
        panel.handle_key(ctrl('s'));
        let buffer = render(&mut panel, 120, 40);
        assert!(
            (0..40).all(|y| !row(&buffer, y, 120).contains("preview-body")),
            "preview painted after toggle off"
        );
    }

    #[test]
    fn every_kind_runs_its_default_action() {
        let kinds = [
            CandidateKind::ExactFile,
            CandidateKind::File,
            CandidateKind::Session,
            CandidateKind::Jump,
            CandidateKind::Mcp,
            CandidateKind::Model,
            CandidateKind::Mode,
            CandidateKind::Permission,
            CandidateKind::Command,
            CandidateKind::Agent,
            CandidateKind::Rewind,
        ];
        for kind in kinds {
            let mut row = candidate(0, "row");
            row.kind = kind;
            let mut panel = IvyPanel::new("test", vec![row]);
            let expected = default_action(kind);
            match panel.handle_key(key(KeyCode::Enter)) {
                IvyOutcome::Accept(_) if expected == Action::Accept => {}
                IvyOutcome::Action { action, .. } if action == expected => {}
                other => panic!("{kind:?} ran {other:?}, wanted {expected:?}"),
            }
        }
    }

    #[test]
    fn a_session_preview_starts_off_and_toggles_on() {
        let mut session_row = preview_candidate(0, "session", "session-body");
        session_row.kind = CandidateKind::Session;
        session_row.payload = CandidatePayload::Session("/tmp/session".into());
        let mut panel = IvyPanel::new("sessions", vec![session_row]);
        panel.preview_tick(Instant::now() + PREVIEW_DELAY);
        assert_eq!(panel.preview_state(), &PreviewState::Idle);

        panel.handle_key(ctrl('s'));
        panel.preview_tick(Instant::now() + PREVIEW_DELAY);
        wait_for_preview(&mut panel);
        let buffer = render(&mut panel, 120, 40);
        assert!(
            (0..40).any(|y| row(&buffer, y, 120).contains("session-body")),
            "preview not painted after toggle on"
        );
    }

    #[test]
    fn a_small_frame_keeps_a_toggled_preview_hidden() {
        let mut session_row = preview_candidate(0, "session", "session-body");
        session_row.kind = CandidateKind::Session;
        session_row.payload = CandidatePayload::Session("/tmp/session".into());
        let mut panel = IvyPanel::new("sessions", vec![session_row]);
        panel.handle_key(ctrl('s'));
        panel.preview_tick(Instant::now() + PREVIEW_DELAY);
        wait_for_preview(&mut panel);
        let buffer = render(&mut panel, 80, 24);
        assert!(
            (0..24).all(|y| !row(&buffer, y, 80).contains("session-body")),
            "toggled preview painted at 80x24"
        );
    }

    #[test]
    fn reopening_reloads_the_preview() {
        let candidates = vec![preview_candidate(0, "alpha", "preview-body")];
        let mut panel = IvyPanel::new("files", candidates);
        panel.preview_tick(Instant::now() + PREVIEW_DELAY);
        wait_for_preview(&mut panel);
        panel.close();
        assert_eq!(panel.preview_state(), &PreviewState::Idle);
        panel.open();
        panel.preview_tick(Instant::now() + PREVIEW_DELAY);
        wait_for_preview(&mut panel);
    }

    #[test]
    fn a_loading_preview_paints_loading() {
        let (started_tx, started_rx) = unbounded();
        let (release_tx, release_rx) = unbounded();
        let source = Arc::new(GatedPreview {
            started: started_tx,
            release: release_rx,
        });
        let candidates = vec![preview_candidate(0, "alpha", "preview-body")];
        let mut panel = IvyPanel::new("files", candidates).with_preview_source(source);
        panel.preview_tick(Instant::now() + PREVIEW_DELAY);
        started_rx
            .recv_timeout(std::time::Duration::from_secs(2))
            .expect("load started");
        let buffer = render(&mut panel, 120, 40);
        assert!(
            (0..40).any(|y| row(&buffer, y, 120).contains("loading")),
            "loading not painted"
        );
        let _ = release_tx.send(());
    }

    #[test]
    fn a_failed_preview_reports_one_line_and_keeps_the_list() {
        let mut panel = IvyPanel::new("files", vec![preview_candidate(0, "alpha", "preview-body")])
            .with_preview_source(Arc::new(FailingPreview));
        panel.preview_tick(Instant::now() + PREVIEW_DELAY);
        let deadline = Instant::now() + std::time::Duration::from_secs(2);
        loop {
            panel.preview_tick(Instant::now());
            if matches!(panel.preview_state(), PreviewState::Failed(_)) {
                break;
            }
            assert!(Instant::now() < deadline, "preview did not fail");
            std::thread::sleep(std::time::Duration::from_millis(1));
        }
        let buffer = render(&mut panel, 120, 40);
        assert!((0..40).any(|y| row(&buffer, y, 120).contains("cannot preview")));
        assert!(row(&buffer, 29, 120).starts_with("> alpha"));
    }

    struct FailingPreview;

    impl PreviewSource for FailingPreview {
        fn load(&self, _spec: &PreviewSpec, _limit: PreviewLimit) -> Result<Preview, PreviewError> {
            Err(PreviewError::Read("cannot preview".to_owned()))
        }
    }

    #[test]
    fn adding_file_candidates_enables_their_preview() {
        let mut panel = IvyPanel::new("files", Vec::new());
        panel.set_candidates(vec![preview_candidate(0, "alpha", "preview-body")]);
        panel.preview_tick(Instant::now() + PREVIEW_DELAY);
        wait_for_preview(&mut panel);
        let buffer = render(&mut panel, 120, 40);
        assert!((0..40).any(|y| row(&buffer, y, 120).contains("preview-body")));
    }

    #[test]
    fn an_explicit_preview_toggle_survives_new_candidates() {
        let mut panel = IvyPanel::new("files", vec![preview_candidate(0, "alpha", "preview-body")]);
        panel.handle_key(ctrl('s'));
        panel.set_candidates(vec![preview_candidate(1, "beta", "other-body")]);
        panel.preview_tick(Instant::now() + PREVIEW_DELAY);
        assert_eq!(panel.preview_state(), &PreviewState::Idle);
    }

    #[test]
    fn a_stale_preview_is_dropped_when_the_selection_moves() {
        let (started_tx, started_rx) = unbounded();
        let (release_tx, release_rx) = unbounded();
        let source = Arc::new(GatedPreview {
            started: started_tx,
            release: release_rx,
        });
        let candidates = vec![
            preview_candidate(0, "alpha", "alpha-body"),
            preview_candidate(1, "bravo", "bravo-body"),
        ];
        let mut panel = IvyPanel::new("files", candidates).with_preview_source(source);
        panel.preview_tick(Instant::now() + PREVIEW_DELAY);
        started_rx
            .recv_timeout(std::time::Duration::from_secs(2))
            .expect("first load started");
        panel.handle_key(key(KeyCode::Down));
        let _ = release_tx.send(());
        std::thread::sleep(std::time::Duration::from_millis(20));
        panel.preview_tick(Instant::now());
        assert!(!matches!(
            panel.preview_state(),
            PreviewState::Ready(preview) if preview.lines == ["alpha-body"]
        ));
    }

    #[test]
    fn band_height_matches_the_frame_tiers() {
        for (width, height, expected) in [
            (160, 40, 16),
            (120, 40, 14),
            (100, 30, 10),
            (80, 24, 8),
            (60, 20, 6),
        ] {
            let area = Rect::new(0, 0, width, height);
            assert_eq!(IvyPanel::band_height(area), expected, "{width}x{height}");
        }
    }

    #[test]
    fn a_panel_without_a_result_cap_keeps_every_match() {
        let rows = (0..60)
            .map(|index| candidate(index, &format!("row {index}")))
            .collect();
        let panel = IvyPanel::new("sessions", rows);
        assert_eq!(panel.visible().len(), 60);
    }

    #[test]
    fn a_result_cap_limits_the_visible_rows() {
        let rows = (0..60)
            .map(|index| candidate(index, &format!("row {index}")))
            .collect();
        let panel = IvyPanel::new("files", rows)
            .with_result_cap(Some(crate::overlay::completion::FILE_RESULT_CAP));
        assert_eq!(
            panel.visible().len(),
            crate::overlay::completion::FILE_RESULT_CAP
        );
    }

    #[test]
    fn the_footer_hint_keeps_the_surface_action_when_nothing_matches() {
        let mut rows = vec![candidate(0, "alpha"), candidate(1, "beta")];
        for row in &mut rows {
            row.kind = CandidateKind::Session;
        }
        let mut panel = IvyPanel::new("sessions", rows);
        panel.insert("zzz");
        assert!(panel.visible().is_empty());
        assert_eq!(
            panel.footer_hint(),
            "type to filter \u{b7} enter to resume \u{b7} esc to dismiss"
        );
    }

    #[test]
    fn a_short_band_drops_the_separator_to_keep_three_candidates() {
        let mut panel = panel();
        let area = Rect::new(0, 0, 80, 5);
        let viewport = Rect::new(0, 0, 80, 10);
        let buffer = render_in(&mut panel, area, viewport);
        assert!(row(&buffer, 1, 80).starts_with("> "));
        assert!(row(&buffer, 2, 80).starts_with("  "));
        assert!(row(&buffer, 3, 80).starts_with("  "));
        assert!(row(&buffer, 4, 80).starts_with("1/3"));
    }

    #[test]
    fn a_narrow_band_drops_the_separator_and_keeps_three_candidates() {
        let candidates: Vec<Candidate> = (0..6)
            .map(|index| candidate(index, &format!("file{index:02}")))
            .collect();
        let mut panel = IvyPanel::new("files", candidates);
        let area = Rect::new(0, 0, 60, 6);
        let viewport = Rect::new(0, 0, 60, 20);
        let buffer = render_in(&mut panel, area, viewport);
        assert!(row(&buffer, 1, 60).starts_with("> "));
        assert!(row(&buffer, 2, 60).starts_with("  "));
        assert!(row(&buffer, 3, 60).starts_with("  "));
        assert_eq!(row(&buffer, 4, 60), "");
        assert!(row(&buffer, 5, 60).starts_with("1/6"));
    }

    #[test]
    fn a_wide_band_keeps_the_tier_candidate_rows() {
        let candidates: Vec<Candidate> = (0..20)
            .map(|index| candidate(index, &format!("file{index:02}")))
            .collect();
        let mut panel = IvyPanel::new("files", candidates);
        let area = Rect::new(0, 0, 120, 14);
        let viewport = Rect::new(0, 0, 120, 40);
        let buffer = render_in(&mut panel, area, viewport);
        assert!(row(&buffer, 2, 120).starts_with("> "));
        assert!(row(&buffer, 11, 120).starts_with("  "));
        assert_eq!(row(&buffer, 12, 120), "");
        assert!(row(&buffer, 13, 120).starts_with("1/20"));
        assert!(panel.click(area, 11));
        assert_eq!(panel.selected_index(), 9);
        assert!(panel.click(area, 12));
        assert_eq!(panel.selected_index(), 9);
    }

    #[test]
    fn clicking_the_short_band_maps_every_candidate_row() {
        let mut panel = panel();
        let area = Rect::new(0, 0, 80, 5);
        assert!(panel.click(area, 1));
        assert_eq!(panel.selected_index(), 0);
        assert!(panel.click(area, 2));
        assert_eq!(panel.selected_index(), 1);
        assert!(panel.click(area, 3));
        assert_eq!(panel.selected_index(), 2);
        assert!(panel.click(area, 4));
        assert_eq!(panel.selected_index(), 2);
    }

    #[test]
    fn clicking_the_narrow_band_skips_the_blank_row() {
        let candidates: Vec<Candidate> = (0..6)
            .map(|index| candidate(index, &format!("file{index:02}")))
            .collect();
        let mut panel = IvyPanel::new("files", candidates);
        let area = Rect::new(0, 0, 60, 6);
        let viewport = Rect::new(0, 0, 60, 20);
        let _ = render_in(&mut panel, area, viewport);
        assert!(panel.click(area, 2));
        assert_eq!(panel.selected_index(), 1);
        assert!(panel.click(area, 4));
        assert_eq!(panel.selected_index(), 1);
        assert!(panel.click(area, 3));
        assert_eq!(panel.selected_index(), 2);
    }

    struct GatedPreview {
        started: Sender<()>,
        release: Receiver<()>,
    }

    impl PreviewSource for GatedPreview {
        fn load(&self, spec: &PreviewSpec, _limit: PreviewLimit) -> Result<Preview, PreviewError> {
            let _ = self.started.send(());
            let _ = self.release.recv();
            let lines = match spec {
                PreviewSpec::Text(text) => text.lines().map(ToOwned::to_owned).collect(),
                _ => vec!["stale".to_owned()],
            };
            Ok(Preview {
                lines,
                read_bytes: 0,
                truncated: false,
            })
        }
    }
}
