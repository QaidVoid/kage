//! Fuzzy-filtered modal picker.
//!
//! [`OverlayPicker`] backs the blocking select plugin
//! dialog. The data model (search, selection, paginated window) is
//! identical to the standalone [`crate::picker`] used outside the TUI.
//! We share [`crate::picker::PickItem`], [`crate::picker::filter`],
//! and [`crate::picker::compute_window`].
//!
//! Implements [`OverlayWidget`].

use ratatui::buffer::Buffer;
use ratatui::crossterm::event::{KeyCode, KeyEvent, KeyEventKind, KeyModifiers};
use ratatui::layout::{Constraint, Layout, Rect};
use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{List, ListItem, ListState, Paragraph, StatefulWidget, Widget};

use crate::overlay::widget::{OverlayAction, OverlayCtx, OverlayWidget};
use crate::picker::{PickItem, compute_window, filter};
use crate::view::UnicodeWidthStr as _;
use crate::view::frame::{NO_POINTER, POINTER, selected_style};
use crate::view::{pad_to_width, truncate_to_width};

/// Most rows of the list, with its group headers.
const LIST_ROWS: usize = 16;

/// Stateful picker rendered as a modal overlay.
#[derive(Debug)]
pub struct OverlayPicker {
    title: String,
    items: Vec<PickItem>,
    search: String,
    selected: usize,
    scroll_offset: usize,
    note: Option<String>,
}

impl OverlayPicker {
    /// Construct a picker with the given header and rows. Ungrouped
    /// rows are sorted alphabetically by label (predictable for
    /// arbitrary lists); grouped rows keep the caller's order so the
    /// caller controls section ordering (chronological for sessions,
    /// provider order for models).
    #[must_use]
    pub fn new(title: impl Into<String>, mut items: Vec<PickItem>) -> Self {
        if items.iter().all(|i| i.group.is_none()) {
            items.sort_by(|a, b| a.label.cmp(&b.label));
        }
        Self::new_ordered(title, items)
    }

    /// Construct a picker that keeps the caller's row order, grouped
    /// or not. Use this when the order carries meaning, such as
    /// newest-first message targets.
    #[must_use]
    pub fn new_ordered(title: impl Into<String>, items: Vec<PickItem>) -> Self {
        Self {
            title: title.into(),
            items,
            search: String::new(),
            selected: 0,
            scroll_offset: 0,
            note: None,
        }
    }

    /// Add a muted note row between the list and the key hint.
    #[must_use]
    pub fn with_note(mut self, note: impl Into<String>) -> Self {
        self.note = Some(note.into());
        self
    }

    /// Start the selection on row `index`, leaving the rows as the
    /// caller ordered them. The first render scrolls the window to the
    /// selection, so a long list opens showing that row.
    #[must_use]
    pub fn with_selected(mut self, index: usize) -> Self {
        self.selected = index.min(self.items.len().saturating_sub(1));
        self
    }

    /// The rows the picker offers, after any replacement by a refresh.
    #[must_use]
    pub fn items(&self) -> &[PickItem] {
        &self.items
    }

    /// The value of the row the selection is on, after the search
    /// filter is applied.
    #[must_use]
    pub fn selected_value(&self) -> Option<String> {
        let filtered = filter(&self.items, &self.search);
        filtered
            .get(self.selected)
            .map(|&index| self.items[index].value.clone())
    }

    /// Replace the rows, keeping the search and resetting the
    /// selection to the first visible row.
    pub fn set_items(&mut self, items: Vec<PickItem>) {
        self.items = items;
        self.selected = 0;
        self.scroll_offset = 0;
    }

    /// Move the selection to the first visible row whose value
    /// satisfies `matches`. Returns whether a row was found.
    pub fn select_matching(&mut self, matches: impl Fn(&str) -> bool) -> bool {
        let filtered = filter(&self.items, &self.search);
        let found = filtered
            .iter()
            .position(|&index| matches(&self.items[index].value));
        if let Some(position) = found {
            self.selected = position;
            self.scroll_offset = 0;
        }
        found.is_some()
    }
}

impl OverlayWidget for OverlayPicker {
    fn title(&self) -> String {
        self.title.clone()
    }

    fn aside(&self) -> Vec<String> {
        vec![match filter(&self.items, &self.search).len() {
            0 => "No matches".to_owned(),
            shown => format!("{} of {shown}", self.selected + 1),
        }]
    }

    fn content_rows(&self, _width: u16) -> u16 {
        let groups: std::collections::BTreeSet<&str> = self
            .items
            .iter()
            .filter_map(|i| i.group.as_deref())
            .collect();
        let list = (self.items.len() + (groups.len() * 2).saturating_sub(1)).clamp(1, LIST_ROWS);
        let rows = 1 + list + usize::from(self.note.is_some());
        u16::try_from(rows).unwrap_or(u16::MAX)
    }

    fn render(&mut self, area: Rect, buf: &mut Buffer, ctx: &OverlayCtx<'_>) {
        let [search, list, note] = Layout::vertical([
            Constraint::Length(1),
            Constraint::Min(0),
            Constraint::Length(u16::from(self.note.is_some())),
        ])
        .areas(area);
        self.render_search(buf, search);
        self.render_list(buf, list);
        if let Some(text) = &self.note {
            let style = Style::default().fg(ctx.theme.muted_fg);
            Widget::render(
                Paragraph::new(Span::styled(text.as_str(), style)),
                note,
                buf,
            );
        }
    }

    fn footer_hint(&self) -> &'static str {
        "enter to pick \u{b7} esc to close"
    }

    fn handle_key(&mut self, key: KeyEvent) -> OverlayAction {
        if key.kind != KeyEventKind::Press {
            return OverlayAction::Stay;
        }
        if key.modifiers.contains(KeyModifiers::CONTROL) && matches!(key.code, KeyCode::Char('c')) {
            return OverlayAction::Close;
        }
        let filtered = filter(&self.items, &self.search);
        match key.code {
            KeyCode::Esc => OverlayAction::Close,
            KeyCode::Up => {
                self.selected = self.selected.saturating_sub(1);
                OverlayAction::Stay
            }
            KeyCode::Down if self.selected + 1 < filtered.len() => {
                self.selected += 1;
                OverlayAction::Stay
            }
            KeyCode::PageUp => {
                self.selected = self.selected.saturating_sub(8);
                OverlayAction::Stay
            }
            KeyCode::PageDown => {
                self.selected = (self.selected + 8).min(filtered.len().saturating_sub(1));
                OverlayAction::Stay
            }
            KeyCode::Home => {
                self.selected = 0;
                OverlayAction::Stay
            }
            KeyCode::End => {
                self.selected = filtered.len().saturating_sub(1);
                OverlayAction::Stay
            }
            KeyCode::Enter => match filtered.get(self.selected) {
                Some(&idx) => {
                    let value = self.items[idx].value.clone();
                    OverlayAction::Resolve(serde_json::Value::String(value))
                }
                None => OverlayAction::Stay,
            },
            KeyCode::Backspace => {
                self.search.pop();
                self.selected = 0;
                self.scroll_offset = 0;
                OverlayAction::Stay
            }
            KeyCode::Char(c)
                if key
                    .modifiers
                    .intersects(KeyModifiers::CONTROL | KeyModifiers::ALT) =>
            {
                crate::picker::edit_search(&mut self.search, c);
                self.selected = 0;
                self.scroll_offset = 0;
                OverlayAction::Stay
            }
            KeyCode::Char(c) => {
                self.search.push(c);
                self.selected = 0;
                self.scroll_offset = 0;
                OverlayAction::Stay
            }
            _ => OverlayAction::Stay,
        }
    }

    fn handle_paste(&mut self, text: &str) {
        let clean: String = text.chars().filter(|c| !c.is_control()).collect();
        if clean.is_empty() {
            return;
        }
        self.search.push_str(&clean);
        self.selected = 0;
        self.scroll_offset = 0;
    }
}

impl OverlayPicker {
    fn render_search(&self, buf: &mut Buffer, area: Rect) {
        let t = crate::theme::current();
        let search_text = if self.search.is_empty() {
            Line::from(vec![
                Span::styled("/ ", Style::default().fg(t.muted_fg)),
                Span::styled("type to filter", Style::default().fg(t.muted_fg)),
            ])
        } else {
            Line::from(vec![
                Span::styled("/ ", Style::default().fg(t.muted_fg)),
                Span::styled(self.search.clone(), Style::default().fg(t.overlay_fg)),
            ])
        };
        Widget::render(Paragraph::new(search_text), area, buf);
    }

    /// Build the visible rows, including group headers, spacers and
    /// the above/below indicators, clipped to `capacity` rows so the
    /// list never scrolls the selected row out of its window.
    fn grouped_rows(
        &self,
        filtered: &[usize],
        offset: usize,
        end: usize,
        capacity: usize,
        width: u16,
    ) -> (Vec<ListItem<'static>>, usize) {
        if capacity == 0 {
            return (Vec::new(), 0);
        }
        let t = crate::theme::current();
        let total = filtered.len();
        let above = offset;
        let below = total.saturating_sub(end);

        let mut items: Vec<ListItem<'static>> = Vec::with_capacity(capacity + 4);
        if above > 0 {
            items.push(ListItem::new(Line::from(Span::styled(
                format!("... {above} more above"),
                Style::default().fg(t.muted_fg),
            ))));
        }
        // Section headers are non-selectable render-only rows emitted
        // whenever the group changes within the visible window (the
        // first visible row always gets one so a scrolled-into group
        // keeps its label). `sel_render` tracks the selected item's
        // index *after* headers/spacers so the highlight lands right.
        let mut prev_group: Option<String> = None;
        let mut sel_render = 0usize;
        for (vi, &idx) in filtered.iter().enumerate().take(end).skip(offset) {
            let item = &self.items[idx];
            if let Some(group) = item.group.as_deref()
                && prev_group.as_deref() != Some(group)
            {
                if !items.is_empty() {
                    items.push(ListItem::new(Line::raw("")));
                }
                items.push(ListItem::new(Line::from(Span::styled(
                    group.to_owned(),
                    Style::default().fg(t.muted_fg).add_modifier(Modifier::BOLD),
                ))));
                prev_group = Some(group.to_owned());
            }
            let is_sel = vi == self.selected;
            if is_sel {
                sel_render = items.len();
            }
            items.push(ListItem::new(row_line(item, is_sel, width)));
        }
        if below > 0 {
            items.push(ListItem::new(Line::from(Span::styled(
                format!("... {below} more below"),
                Style::default().fg(t.muted_fg),
            ))));
        }
        if items.len() > capacity {
            let drop = sel_render.saturating_add(1).saturating_sub(capacity);
            if drop > 0 {
                items.drain(..drop);
                sel_render -= drop;
            }
            items.truncate(capacity);
        }
        (items, sel_render)
    }

    fn render_list(&mut self, buf: &mut Buffer, area: Rect) {
        let filtered = filter(&self.items, &self.search);
        let max_visible = usize::from(area.height);
        let (offset, window) = compute_window(
            self.scroll_offset,
            self.selected,
            filtered.len(),
            max_visible,
        );
        self.scroll_offset = offset;

        if filtered.is_empty() {
            Widget::render(
                Paragraph::new(Line::from(Span::styled(
                    "(no matches)",
                    Style::default().fg(crate::theme::current().muted_fg),
                ))),
                area,
                buf,
            );
            return;
        }

        let end = (offset + window).min(filtered.len());
        let (items, sel_render) =
            self.grouped_rows(&filtered, offset, end, max_visible, area.width);

        let mut state = ListState::default();
        state.select(Some(sel_render));
        StatefulWidget::render(List::new(items), area, buf, &mut state);
    }
}

/// Build one selectable row: the pointer, the badge when there is one,
/// the label and an optional column flushed to the row's right edge. The
/// label is cut so a gap of two columns always stays before that column.
fn row_line(item: &PickItem, is_sel: bool, width: u16) -> Line<'static> {
    let t = crate::theme::current();
    let (lead, main, aside) = if is_sel {
        let style = selected_style();
        (POINTER, style, style.remove_modifier(Modifier::BOLD))
    } else {
        let main = Style::default().fg(t.overlay_fg);
        (NO_POINTER, main, main.fg(t.muted_fg))
    };
    let mut spans = vec![Span::styled(lead, main)];
    if let Some(badge) = item.badge {
        let style = if badge == '*' {
            aside.fg(t.success_fg)
        } else {
            aside
        };
        spans.push(Span::styled(format!("{badge} "), style));
    }
    let right = item.right.clone().unwrap_or_default();
    let used: usize = spans.iter().map(Span::width).sum();
    let room = usize::from(width).saturating_sub(used + right.width());
    let gap = if right.is_empty() { 0 } else { 2 };
    let label = truncate_to_width(&item.label, room.saturating_sub(gap), "\u{2026}");
    spans.push(Span::styled(pad_to_width(&label, room), main));
    spans.push(Span::styled(right, aside));
    Line::from(spans)
}

#[cfg(test)]
mod tests {
    use ratatui::crossterm::event::KeyEvent;

    use super::*;

    fn key(code: KeyCode) -> KeyEvent {
        KeyEvent::new(code, KeyModifiers::NONE)
    }

    fn ctrl(c: char) -> KeyEvent {
        KeyEvent::new(KeyCode::Char(c), KeyModifiers::CONTROL)
    }

    fn pick(items: &[&str]) -> OverlayPicker {
        OverlayPicker::new("Pick", items.iter().map(|s| PickItem::simple(*s)).collect())
    }

    fn resolved(action: OverlayAction) -> Option<String> {
        match action {
            OverlayAction::Resolve(serde_json::Value::String(s)) => Some(s),
            _ => None,
        }
    }

    #[test]
    fn enter_picks_the_selected_value() {
        let mut p = pick(&["a", "b", "c"]);
        let action = p.handle_key(key(KeyCode::Enter));
        assert_eq!(resolved(action), Some("a".into()));
    }

    #[test]
    fn paste_extends_the_search_filter() {
        let mut p = pick(&["apple", "banana"]);
        p.handle_key(key(KeyCode::Char('b')));
        p.handle_paste("an\n");
        assert_eq!(p.search, "ban");
        assert_eq!(p.selected, 0);
        assert_eq!(p.scroll_offset, 0);
    }

    #[test]
    fn down_arrow_moves_selection_then_enter_picks() {
        let mut p = pick(&["a", "b", "c"]);
        assert_eq!(p.handle_key(key(KeyCode::Down)), OverlayAction::Stay);
        let action = p.handle_key(key(KeyCode::Enter));
        assert_eq!(resolved(action), Some("b".into()));
    }

    #[test]
    fn esc_and_ctrl_c_cancel() {
        let mut p = pick(&["a"]);
        assert_eq!(p.handle_key(key(KeyCode::Esc)), OverlayAction::Close);
        let mut p2 = pick(&["a"]);
        assert_eq!(p2.handle_key(ctrl('c')), OverlayAction::Close);
    }

    #[test]
    fn typing_filters_the_visible_set() {
        let mut p = pick(&["anthropic", "openai", "google"]);
        for c in "open".chars() {
            p.handle_key(key(KeyCode::Char(c)));
        }
        let action = p.handle_key(key(KeyCode::Enter));
        assert_eq!(resolved(action), Some("openai".into()));
    }

    #[test]
    fn selection_clamps_when_filter_shrinks_results() {
        let mut p = pick(&["alpha", "beta", "gamma"]);
        p.handle_key(key(KeyCode::Down));
        p.handle_key(key(KeyCode::Down));
        for c in "alp".chars() {
            p.handle_key(key(KeyCode::Char(c)));
        }
        let action = p.handle_key(key(KeyCode::Enter));
        assert_eq!(resolved(action), Some("alpha".into()));
    }

    #[test]
    fn picker_with_no_matches_returns_stay_on_enter() {
        let mut p = pick(&["a"]);
        for c in "zzz".chars() {
            p.handle_key(key(KeyCode::Char(c)));
        }
        assert_eq!(p.handle_key(key(KeyCode::Enter)), OverlayAction::Stay);
    }

    #[test]
    fn grouped_items_keep_caller_order_and_resolve_correctly() {
        // Two sections; caller order is preserved (no alphabetical
        // re-sort) so groups stay contiguous, and selection still
        // maps to the right value despite render-only headers.
        let items = vec![
            PickItem::simple("s1")
                .with_label("first")
                .with_group("Today"),
            PickItem::simple("s2")
                .with_label("second")
                .with_group("Today"),
            PickItem::simple("s3")
                .with_label("third")
                .with_group("Yesterday"),
        ];
        let mut p = OverlayPicker::new("Sessions", items);
        // Order unchanged (would be s1,s2,s3 alphabetically too, so
        // assert via a group that would re-sort if sorting ran).
        p.handle_key(key(KeyCode::Down));
        p.handle_key(key(KeyCode::Down));
        let action = p.handle_key(key(KeyCode::Enter));
        assert_eq!(resolved(action), Some("s3".into()));
    }

    #[test]
    fn render_emits_section_headers_for_groups() {
        use ratatui::buffer::Buffer;
        use ratatui::layout::Rect;

        let items = vec![
            PickItem::simple("s1")
                .with_label("alpha")
                .with_group("Today"),
            PickItem::simple("s2")
                .with_label("beta")
                .with_group("Yesterday"),
        ];
        let mut p = OverlayPicker::new("Sessions", items);
        let area = Rect::new(0, 0, 80, 24);
        let mut buf = Buffer::empty(area);
        let theme = crate::theme::Theme::default();
        let ctx = OverlayCtx {
            theme: &theme,
            viewport: area,
        };
        OverlayWidget::render(&mut p, area, &mut buf, &ctx);
        let mut text = String::new();
        for y in 0..area.height {
            for x in 0..area.width {
                text.push_str(buf[(x, y)].symbol());
            }
            text.push('\n');
        }
        assert!(text.contains("Today"), "section header missing:\n{text}");
        assert!(text.contains("Yesterday"), "second header missing");
        assert!(text.contains("alpha") && text.contains("beta"));
    }

    #[test]
    fn ctrl_chords_edit_the_filter_instead_of_typing_letters() {
        let mut p = pick(&["alpha", "beta"]);
        for c in "be ta".chars() {
            p.handle_key(key(KeyCode::Char(c)));
        }
        p.handle_key(ctrl('w'));
        assert_eq!(p.search, "be ");
        p.handle_key(ctrl('u'));
        assert_eq!(p.search, "");
        p.handle_key(ctrl('x'));
        assert_eq!(p.search, "");
    }

    #[test]
    fn new_ordered_keeps_caller_order() {
        let items = ["b", "c", "a"].map(PickItem::simple).to_vec();
        let mut p = OverlayPicker::new_ordered("Pick", items);
        assert_eq!(
            resolved(p.handle_key(key(KeyCode::Enter))),
            Some("b".into())
        );
    }

    #[test]
    fn grouped_rows_clip_to_the_window_and_keep_the_selected_row() {
        let items: Vec<PickItem> = (0..10)
            .map(|i| PickItem {
                group: Some(format!("group {i}")),
                ..PickItem::simple(format!("item{i}"))
            })
            .collect();
        let mut p = OverlayPicker::new("Pick", items);
        p.selected = 9;
        let filtered: Vec<usize> = (0..10).collect();
        let (rows, sel) = p.grouped_rows(&filtered, 0, 10, 5, 20);
        assert!(rows.len() <= 5, "{} grouped rows", rows.len());
        assert!(sel < 5, "selected render row {sel}");

        let area = Rect::new(0, 0, 20, 5);
        let mut buf = Buffer::empty(area);
        p.render_list(&mut buf, area);
        let painted: Vec<String> = (0..5)
            .map(|y| (0..20).map(|x| buf[(x, y)].symbol()).collect::<String>())
            .collect();
        assert!(
            painted.iter().any(|row| row.contains("item9")),
            "{painted:?}"
        );

        let (rows, sel) = p.grouped_rows(&filtered, 0, 10, 0, 20);
        assert!(rows.is_empty(), "{} rows at zero capacity", rows.len());
        assert_eq!(sel, 0);
        let empty = Rect::new(0, 0, 20, 0);
        let mut buf = Buffer::empty(empty);
        p.render_list(&mut buf, empty);
    }
}
