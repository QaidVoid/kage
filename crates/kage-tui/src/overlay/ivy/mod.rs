//! Modal file picker with a query line, a scored candidate list, and a
//! status line.
//!
//! The panel is a [`crate::overlay::widget::OverlayWidget`] so the App
//! can paint it over the area above the input. Filtering uses the
//! scored matcher in [`r#match`], and the rows come from the candidate
//! model in [`model`].

pub mod r#match;
pub mod model;

use ratatui::buffer::Buffer;
use ratatui::crossterm::event::{KeyCode, KeyEvent, KeyEventKind, KeyModifiers};
use ratatui::layout::Rect;
use ratatui::style::{Modifier, Style};
use unicode_segmentation::UnicodeSegmentation;

use crate::overlay::completion::FILE_RESULT_CAP;
use crate::overlay::widget::{OverlayAction, OverlayCtx, OverlayWidget};
use crate::view::{UnicodeWidthStr as _, truncate_to_width};

pub use r#match::{Match, Scheme, highlight_ranges, score, sort_candidates};
pub use model::{
    ActionId, ActionSpec, Candidate, CandidateId, CandidateKind, CandidatePayload, PreviewSpec,
    from_autocomplete_items, from_pick_items,
};

/// Prompt shown before the query.
const PROMPT: &str = "> ";

/// Rows reserved for the query line, the separator, and the status
/// line.
const CHROME_ROWS: u16 = 3;

/// A modal picker over a scored candidate list.
#[derive(Debug)]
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
        };
        panel.refresh();
        panel
    }

    /// Open the panel again, keeping the query and the selection.
    pub fn open(&mut self) {
        self.open = true;
    }

    /// Close the panel without clearing the query or the selection.
    pub fn close(&mut self) {
        self.open = false;
    }

    /// Whether the panel currently owns keys and paints.
    #[must_use]
    pub fn is_open(&self) -> bool {
        self.open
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

    /// The rows the query currently matches, in display order.
    #[must_use]
    pub fn visible(&self) -> &[Candidate] {
        &self.visible
    }

    /// Replace the rows, keeping the query and the selection where
    /// possible.
    pub fn set_candidates(&mut self, candidates: Vec<Candidate>) {
        self.all = candidates;
        self.refresh();
    }

    fn refresh(&mut self) {
        let mut scored: Vec<(Candidate, i32)> = self
            .all
            .iter()
            .filter_map(|candidate| {
                score(&self.query, &candidate.label, Scheme::Path)
                    .map(|matched| (candidate.clone(), matched.score))
            })
            .collect();
        sort_candidates(&mut scored);
        scored.truncate(FILE_RESULT_CAP);
        self.visible = scored.into_iter().map(|(candidate, _)| candidate).collect();
        if self.selected >= self.visible.len() {
            self.selected = self.visible.len().saturating_sub(1);
        }
        self.clamp_scroll();
    }

    fn clamp_scroll(&mut self) {
        let page = self.page_rows.max(1);
        if self.selected < self.scroll {
            self.scroll = self.selected;
        }
        if self.selected >= self.scroll + page {
            self.scroll = self.selected + 1 - page;
        }
        let last = self.visible.len().saturating_sub(page);
        self.scroll = self.scroll.min(last);
    }

    fn select(&mut self, index: usize) {
        if self.visible.is_empty() {
            self.selected = 0;
        } else {
            self.selected = index.min(self.visible.len() - 1);
        }
        self.clamp_scroll();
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

    fn resolve(&self) -> Option<OverlayAction> {
        let candidate = self.visible.get(self.selected)?;
        if candidate.disabled.is_some() {
            return None;
        }
        let value = match &candidate.payload {
            CandidatePayload::Path(path) | CandidatePayload::Session(path) => {
                path.to_string_lossy().into_owned()
            }
            CandidatePayload::Text(text) => text.clone(),
            CandidatePayload::Index(index) => index.to_string(),
        };
        Some(OverlayAction::Resolve(serde_json::Value::String(value)))
    }

    fn render_list(
        &self,
        area: Rect,
        list_start: u16,
        list_rows: usize,
        status_row: u16,
        buf: &mut Buffer,
        theme: &crate::theme::Theme,
    ) {
        let width = usize::from(area.width);
        let selected_style = Style::default()
            .fg(theme.overlay_selected_fg)
            .bg(theme.overlay_selected_bg)
            .add_modifier(Modifier::BOLD);
        let plain_style = Style::default().fg(theme.overlay_fg);
        for (offset, candidate) in self
            .visible
            .iter()
            .enumerate()
            .skip(self.scroll)
            .take(list_rows)
        {
            let row = list_start.saturating_add(u16::try_from(offset - self.scroll).unwrap_or(0));
            if row >= status_row {
                break;
            }
            let selected = offset == self.selected;
            let marker = if selected { "> " } else { "  " };
            let style = if selected {
                selected_style
            } else {
                plain_style
            };
            buf.set_string(area.x, row, marker, style);
            let label_width = width.saturating_sub(marker.width());
            let matched = score(&self.query, &candidate.label, Scheme::Path);
            let ranges = matched
                .as_ref()
                .map(|matched| highlight_ranges(&candidate.label, &matched.indices))
                .unwrap_or_default();
            let mut x = area
                .x
                .saturating_add(u16::try_from(marker.width()).unwrap_or(2));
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
        let status = if self.visible.is_empty() {
            format!("no matches \u{b7} {}", self.source)
        } else {
            format!(
                "{}/{} \u{b7} {}",
                self.selected + 1,
                self.visible.len(),
                self.source
            )
        };
        let status = truncate_to_width(&status, width, "");
        buf.set_string(
            area.x,
            status_row,
            &status,
            Style::default().fg(theme.muted_fg),
        );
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
            3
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
        let theme = ctx.theme;
        let width = usize::from(area.width);
        let list_rows = usize::from(area.height.saturating_sub(CHROME_ROWS).max(1));
        self.page_rows = list_rows.max(1);
        self.clamp_scroll();

        let query_row = area.y;
        let prompt_style = Style::default().fg(theme.overlay_fg);
        buf.set_string(area.x, query_row, PROMPT, prompt_style);
        let query_width = width.saturating_sub(PROMPT.width());
        let query_start = usize::from(area.x) + PROMPT.width();
        let shown = truncate_to_width(&self.query, query_width, "");
        buf.set_string(
            u16::try_from(query_start).unwrap_or(u16::MAX),
            query_row,
            &shown,
            prompt_style,
        );
        let cursor_width = self.query[..self.cursor].width().min(query_width);
        let cursor_x = query_start.saturating_add(cursor_width);
        if cursor_x < usize::from(area.x) + width {
            let cursor_x = u16::try_from(cursor_x).unwrap_or(u16::MAX);
            buf[(cursor_x, query_row)]
                .set_symbol(" ")
                .set_style(Style::default().add_modifier(Modifier::REVERSED));
        }

        let list_start = area.y.saturating_add(2);
        let status_row = area.y + area.height.saturating_sub(1);
        if area.height >= 2 {
            let separator_row = area.y.saturating_add(1);
            let rule = "\u{2500}".repeat(width);
            buf.set_string(
                area.x,
                separator_row,
                &rule,
                Style::default().fg(theme.muted_fg),
            );
        }
        self.render_list(area, list_start, list_rows, status_row, buf, theme);
        if area.height >= 2 {
            self.render_status(area, status_row, width, buf, theme);
        }
    }

    fn handle_key(&mut self, key: KeyEvent) -> OverlayAction {
        if key.kind != KeyEventKind::Press {
            return OverlayAction::Stay;
        }
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        let alt = key.modifiers.contains(KeyModifiers::ALT);
        match key.code {
            KeyCode::Esc => OverlayAction::Close,
            KeyCode::Char('c') if ctrl => OverlayAction::Close,
            KeyCode::Char('g') if ctrl => {
                self.clear_query();
                OverlayAction::Close
            }
            KeyCode::Enter | KeyCode::Tab => self.resolve().unwrap_or(OverlayAction::Stay),
            KeyCode::Down => {
                self.move_next();
                OverlayAction::Stay
            }
            KeyCode::Up => {
                self.move_previous();
                OverlayAction::Stay
            }
            KeyCode::Char('n' | 'j') if ctrl => {
                self.move_next();
                OverlayAction::Stay
            }
            KeyCode::Char('p' | 'k') if ctrl => {
                self.move_previous();
                OverlayAction::Stay
            }
            KeyCode::Home => {
                self.select(0);
                OverlayAction::Stay
            }
            KeyCode::End => {
                self.select(self.visible.len().saturating_sub(1));
                OverlayAction::Stay
            }
            KeyCode::Char('<') if alt => {
                self.select(0);
                OverlayAction::Stay
            }
            KeyCode::Char('>') if alt => {
                self.select(self.visible.len().saturating_sub(1));
                OverlayAction::Stay
            }
            KeyCode::PageDown => {
                self.page_forward();
                OverlayAction::Stay
            }
            KeyCode::PageUp => {
                self.page_back();
                OverlayAction::Stay
            }
            KeyCode::Char('v') if ctrl => {
                self.page_forward();
                OverlayAction::Stay
            }
            KeyCode::Char('v') if alt => {
                self.page_back();
                OverlayAction::Stay
            }
            KeyCode::Char('a') if ctrl => {
                self.cursor = 0;
                OverlayAction::Stay
            }
            KeyCode::Char('e') if ctrl => {
                self.cursor = self.query.len();
                OverlayAction::Stay
            }
            KeyCode::Char('l') if ctrl => {
                self.clear_query();
                OverlayAction::Stay
            }
            KeyCode::Char('w') if ctrl => {
                self.delete_word_before_cursor();
                OverlayAction::Stay
            }
            KeyCode::Char('u') if ctrl => {
                self.delete_to_start();
                OverlayAction::Stay
            }
            KeyCode::Char('y') if ctrl => OverlayAction::Stay,
            KeyCode::Backspace => {
                self.delete_before_cursor();
                OverlayAction::Stay
            }
            KeyCode::Char(character) if !ctrl && !alt => {
                let mut text = String::new();
                text.push(character);
                self.insert(&text);
                OverlayAction::Stay
            }
            _ => OverlayAction::Stay,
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
        "type to filter \u{b7} enter to insert \u{b7} esc to dismiss"
    }
}

#[cfg(test)]
mod tests {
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

    fn row(buffer: &Buffer, y: u16, width: u16) -> String {
        (0..width)
            .map(|x| buffer[(x, y)].symbol())
            .collect::<String>()
            .trim_end()
            .to_owned()
    }

    #[test]
    fn render_shows_the_query_rows_and_status() {
        let mut panel = panel();
        let buffer = render(&mut panel, 80, 24);
        assert_eq!(row(&buffer, 16, 80), ">");
        assert!(row(&buffer, 17, 80).starts_with('\u{2500}'));
        assert!(row(&buffer, 18, 80).starts_with("> beta"));
        assert!(row(&buffer, 19, 80).starts_with("  alpha"));
        assert_eq!(row(&buffer, 23, 80), "1/3 \u{b7} files");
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
                OverlayAction::Stay
            );
        }
        assert_eq!(panel.visible().len(), 1);
        assert_eq!(panel.visible()[0].label, "gamma");
        assert_eq!(
            panel.handle_key(key(KeyCode::Enter)),
            OverlayAction::Resolve(serde_json::Value::String("gamma".into()))
        );
    }

    #[test]
    fn navigation_moves_the_selection_without_changing_the_query() {
        let mut panel = panel();
        assert_eq!(panel.handle_key(ctrl('n')), OverlayAction::Stay);
        assert_eq!(panel.selected_index(), 1);
        assert_eq!(panel.handle_key(key(KeyCode::Down)), OverlayAction::Stay);
        assert_eq!(panel.selected_index(), 2);
        assert_eq!(panel.handle_key(key(KeyCode::Down)), OverlayAction::Stay);
        assert_eq!(panel.selected_index(), 2);
        assert_eq!(panel.handle_key(ctrl('p')), OverlayAction::Stay);
        assert_eq!(panel.selected_index(), 1);
        assert_eq!(panel.handle_key(key(KeyCode::Home)), OverlayAction::Stay);
        assert_eq!(panel.selected_index(), 0);
        assert_eq!(panel.handle_key(key(KeyCode::End)), OverlayAction::Stay);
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
        assert_eq!(panel.handle_key(key(KeyCode::Esc)), OverlayAction::Close);
        assert_eq!(panel.query(), "al");

        panel.open();
        assert_eq!(panel.handle_key(ctrl('g')), OverlayAction::Close);
        assert_eq!(panel.query(), "");
    }

    #[test]
    fn a_disabled_candidate_cannot_be_resolved() {
        let mut disabled = candidate(0, "alpha");
        disabled.disabled = Some("in use".into());
        let mut panel = IvyPanel::new("files", vec![disabled]);
        assert_eq!(panel.handle_key(key(KeyCode::Enter)), OverlayAction::Stay);
    }

    #[test]
    fn tab_resolves_like_enter() {
        let mut panel = panel();
        assert_eq!(
            panel.handle_key(key(KeyCode::Tab)),
            OverlayAction::Resolve(serde_json::Value::String("beta".into()))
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
}
