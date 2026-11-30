//! Multi-line text editor overlay.
//!
//! Bare-minimum primitive behind the `kage.ui.editor(title, prefill?)`
//! plugin dialog. The overlay paints a large bordered modal hosting a
//! multi-line text buffer. `Ctrl+S` resolves with the edited string as
//! a JSON string value; Esc and Ctrl+C close without resolving.
//!
//! Deliberately small: arrow keys, Backspace, Enter for newlines,
//! visible cursor cell. Bracketed paste routes through
//! [`OverlayWidget::handle_paste`] and inserts at the cursor.
//! Kill-ring or undo can layer on top later; the primitive itself
//! stays lean.

use ratatui::buffer::{Buffer, CellWidth};
use ratatui::crossterm::event::{KeyCode, KeyEvent, KeyEventKind, KeyModifiers};
use ratatui::layout::{Constraint, Direction, Layout, Rect};
use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, BorderType, Borders, Paragraph, Widget};
use unicode_segmentation::UnicodeSegmentation;

use crate::overlay::widget::{OverlayAction, OverlayCtx, OverlayWidget};

/// Modal multi-line text editor.
#[derive(Debug)]
pub struct EditorOverlay {
    title: String,
    lines: Vec<String>,
    /// `(row, col)` cursor position. `col` is in characters, not bytes.
    cursor: (usize, usize),
}

impl EditorOverlay {
    /// Build an empty editor with the given title.
    #[must_use]
    pub fn new(title: impl Into<String>) -> Self {
        Self {
            title: title.into(),
            lines: vec![String::new()],
            cursor: (0, 0),
        }
    }

    /// Prefill the editor with `text`. Newlines split into rows.
    #[must_use]
    pub fn with_prefill(mut self, text: impl AsRef<str>) -> Self {
        let text = text.as_ref();
        self.lines = if text.is_empty() {
            vec![String::new()]
        } else {
            text.split('\n').map(str::to_owned).collect()
        };
        let last = self.lines.len().saturating_sub(1);
        let col = self.lines[last].chars().count();
        self.cursor = (last, col);
        self
    }

    /// Current text with `\n` joining lines.
    #[must_use]
    pub fn text(&self) -> String {
        self.lines.join("\n")
    }

    fn line(&self) -> &str {
        &self.lines[self.cursor.0]
    }

    fn line_mut(&mut self) -> &mut String {
        &mut self.lines[self.cursor.0]
    }

    fn insert_char(&mut self, c: char) {
        let col = self.cursor.1;
        let line = self.line_mut();
        let byte_idx: usize = line.char_indices().nth(col).map_or(line.len(), |(i, _)| i);
        line.insert(byte_idx, c);
        self.cursor.1 += 1;
    }

    fn insert_newline(&mut self) {
        let (row, col) = self.cursor;
        let line = self.line_mut();
        let byte_idx: usize = line.char_indices().nth(col).map_or(line.len(), |(i, _)| i);
        let tail = line.split_off(byte_idx);
        self.lines.insert(row + 1, tail);
        self.cursor = (row + 1, 0);
    }

    fn backspace(&mut self) {
        let (row, col) = self.cursor;
        if col > 0 {
            let target = col - 1;
            let line = self.line_mut();
            let byte_idx: usize = line
                .char_indices()
                .nth(target)
                .map_or(line.len(), |(i, _)| i);
            let next: usize = line.char_indices().nth(col).map_or(line.len(), |(i, _)| i);
            line.drain(byte_idx..next);
            self.cursor.1 = target;
        } else if row > 0 {
            let removed = self.lines.remove(row);
            let prev_len = self.lines[row - 1].chars().count();
            self.lines[row - 1].push_str(&removed);
            self.cursor = (row - 1, prev_len);
        }
    }

    fn move_left(&mut self) {
        let (row, col) = self.cursor;
        if col > 0 {
            self.cursor.1 = col - 1;
        } else if row > 0 {
            let prev_len = self.lines[row - 1].chars().count();
            self.cursor = (row - 1, prev_len);
        }
    }

    fn move_right(&mut self) {
        let (row, col) = self.cursor;
        let line_len = self.line().chars().count();
        if col < line_len {
            self.cursor.1 = col + 1;
        } else if row + 1 < self.lines.len() {
            self.cursor = (row + 1, 0);
        }
    }

    fn move_up(&mut self) {
        if self.cursor.0 == 0 {
            return;
        }
        self.cursor.0 -= 1;
        let line_len = self.line().chars().count();
        self.cursor.1 = self.cursor.1.min(line_len);
    }

    fn move_down(&mut self) {
        if self.cursor.0 + 1 >= self.lines.len() {
            return;
        }
        self.cursor.0 += 1;
        let line_len = self.line().chars().count();
        self.cursor.1 = self.cursor.1.min(line_len);
    }
}

impl OverlayWidget for EditorOverlay {
    fn measure(&self, available: Rect) -> Rect {
        let width = available.width.clamp(40, 100).min(available.width);
        let height = available.height.clamp(10, 20).min(available.height);
        let x = available.x + available.width.saturating_sub(width) / 2;
        let y = available.y + available.height.saturating_sub(height) / 2;
        Rect::new(x, y, width, height)
    }

    fn render(&mut self, area: Rect, buf: &mut Buffer, _ctx: &OverlayCtx<'_>) {
        Widget::render(crate::opaque::OpaqueClear, area, buf);
        let t = crate::theme::current();
        let block = Block::default()
            .title(format!(" {} ", self.title))
            .borders(Borders::ALL)
            .border_type(BorderType::Rounded)
            .border_style(Style::default().fg(t.overlay_border));
        let inner = block.inner(area);
        Widget::render(block, area, buf);

        let chunks = Layout::default()
            .direction(Direction::Vertical)
            .constraints([Constraint::Min(1), Constraint::Length(1)])
            .split(inner);

        let body_area = chunks[0];
        // Keep the cursor row on screen: when it falls below the
        // visible window, scroll just far enough to bring it back.
        // The offset is derived per frame from the cursor, so there
        // is no scroll state to keep in sync with edits.
        let visible = usize::from(body_area.height);
        let (wrapped, cursor) = wrap_body(&self.lines, self.cursor, usize::from(body_area.width));
        let offset = (cursor.0 + 1).saturating_sub(visible);
        let lines: Vec<Line<'static>> = wrapped
            .into_iter()
            .map(|l| Line::from(Span::styled(l, Style::default().fg(t.overlay_fg))))
            .collect();
        let scroll = u16::try_from(offset).unwrap_or(u16::MAX);
        Widget::render(Paragraph::new(lines).scroll((scroll, 0)), body_area, buf);

        Self::paint_cursor(body_area, buf, offset, cursor);

        Widget::render(
            Paragraph::new(Line::from(Span::styled(
                "ctrl+s to save \u{b7} esc to cancel",
                Style::default()
                    .fg(t.muted_fg)
                    .add_modifier(Modifier::ITALIC),
            ))),
            chunks[1],
            buf,
        );
    }

    fn footer_hint(&self) -> &'static str {
        "ctrl+s to save \u{b7} esc to cancel"
    }

    fn handle_key(&mut self, key: KeyEvent) -> OverlayAction {
        if key.kind != KeyEventKind::Press {
            return OverlayAction::Stay;
        }
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        if ctrl && matches!(key.code, KeyCode::Char('c')) {
            return OverlayAction::Close;
        }
        if ctrl && matches!(key.code, KeyCode::Char('s')) {
            return OverlayAction::Resolve(serde_json::Value::String(self.text()));
        }
        match key.code {
            KeyCode::Esc => OverlayAction::Close,
            KeyCode::Char(c) => {
                self.insert_char(c);
                OverlayAction::Stay
            }
            KeyCode::Enter => {
                self.insert_newline();
                OverlayAction::Stay
            }
            KeyCode::Backspace => {
                self.backspace();
                OverlayAction::Stay
            }
            KeyCode::Left => {
                self.move_left();
                OverlayAction::Stay
            }
            KeyCode::Right => {
                self.move_right();
                OverlayAction::Stay
            }
            KeyCode::Up => {
                self.move_up();
                OverlayAction::Stay
            }
            KeyCode::Down => {
                self.move_down();
                OverlayAction::Stay
            }
            KeyCode::Home => {
                self.cursor.1 = 0;
                OverlayAction::Stay
            }
            KeyCode::End => {
                self.cursor.1 = self.line().chars().count();
                OverlayAction::Stay
            }
            _ => OverlayAction::Stay,
        }
    }

    fn handle_paste(&mut self, text: &str) {
        for c in text.chars() {
            match c {
                '\n' => self.insert_newline(),
                // Normalize CRLF; other control characters carry no
                // meaning in a plain text buffer (tab is kept).
                '\r' => {}
                c if c.is_control() && c != '\t' => {}
                c => self.insert_char(c),
            }
        }
    }
}

impl EditorOverlay {
    /// Paint the cursor cell for the wrapped `cursor` position,
    /// translated into the window `[offset, offset + height)`. Rows
    /// outside the window (never happens with the render-side offset,
    /// but kept as a bounds guard) are skipped.
    fn paint_cursor(body_area: Rect, buf: &mut Buffer, offset: usize, cursor: (usize, usize)) {
        let (row, col) = cursor;
        if row < offset || row >= offset + usize::from(body_area.height) {
            return;
        }
        let row_u16 = u16::try_from(row - offset).unwrap_or(u16::MAX);
        let col_u16 = u16::try_from(col).unwrap_or(u16::MAX);
        let x = body_area.x.saturating_add(col_u16);
        let y = body_area.y.saturating_add(row_u16);
        if x >= body_area.right() || y >= body_area.bottom() {
            return;
        }
        let cell = &mut buf[(x, y)];
        let t = crate::theme::current();
        cell.set_style(
            Style::default()
                .bg(t.overlay_selected_bg)
                .fg(t.overlay_selected_fg)
                .add_modifier(Modifier::REVERSED),
        );
    }
}

/// Hard-wrap each logical line at `width` display cells and map the
/// logical cursor `(line, char)` into the same wrapped space. Each
/// grapheme cluster takes the cells the renderer gives it, and tabs
/// take none, matching how the paragraph paints the text. A cursor at
/// the end of a line that exactly fills the width maps onto the empty
/// row below, where the paint will not clip it.
fn wrap_body(
    lines: &[String],
    cursor: (usize, usize),
    width: usize,
) -> (Vec<String>, (usize, usize)) {
    let width = width.max(1);
    let mut out: Vec<String> = Vec::new();
    let mut cursor_pos = (0, 0);
    for (row, line) in lines.iter().enumerate() {
        let mut current = String::new();
        let mut col = 0usize;
        let mut chars = 0usize;
        let mut mapped = None;
        for grapheme in line.graphemes(true) {
            let cells = if grapheme.contains(char::is_control) {
                0
            } else {
                usize::from(grapheme.cell_width())
            };
            if cells > 0 && col + cells > width {
                out.push(std::mem::take(&mut current));
                col = 0;
            }
            let len = grapheme.chars().count();
            if row == cursor.0 && cursor.1 >= chars && cursor.1 < chars + len {
                mapped = Some((out.len(), col));
            }
            current.push_str(grapheme);
            col += cells;
            chars += len;
        }
        if row == cursor.0 {
            cursor_pos = match mapped {
                Some(pos) => pos,
                None if col >= width => {
                    out.push(std::mem::take(&mut current));
                    (out.len(), 0)
                }
                None => (out.len(), col),
            };
        }
        out.push(current);
    }
    (out, cursor_pos)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn key(code: KeyCode) -> KeyEvent {
        KeyEvent::new(code, KeyModifiers::NONE)
    }

    fn ctrl(c: char) -> KeyEvent {
        KeyEvent::new(KeyCode::Char(c), KeyModifiers::CONTROL)
    }

    fn ch(c: char) -> KeyEvent {
        KeyEvent::new(KeyCode::Char(c), KeyModifiers::NONE)
    }

    #[test]
    fn typing_appends_to_first_line() {
        let mut e = EditorOverlay::new("Edit");
        for c in "abc".chars() {
            e.handle_key(ch(c));
        }
        assert_eq!(e.text(), "abc");
    }

    #[test]
    fn measure_stays_inside_a_tiny_viewport() {
        let e = EditorOverlay::new("Edit");
        let available = Rect::new(0, 0, 12, 4);
        let modal = e.measure(available);
        assert!(modal.right() <= available.right(), "{modal:?}");
        assert!(modal.bottom() <= available.bottom(), "{modal:?}");
        let mut buf = Buffer::empty(available);
        let theme = crate::theme::Theme::default();
        let ctx = OverlayCtx {
            theme: &theme,
            viewport: available,
        };
        let mut e = e;
        e.render(modal, &mut buf, &ctx);
    }

    #[test]
    fn enter_inserts_newline() {
        let mut e = EditorOverlay::new("Edit");
        for c in "ab".chars() {
            e.handle_key(ch(c));
        }
        e.handle_key(key(KeyCode::Enter));
        for c in "cd".chars() {
            e.handle_key(ch(c));
        }
        assert_eq!(e.text(), "ab\ncd");
    }

    #[test]
    fn ctrl_s_resolves_with_text() {
        let mut e = EditorOverlay::new("Edit").with_prefill("hello");
        let action = e.handle_key(ctrl('s'));
        assert_eq!(
            action,
            OverlayAction::Resolve(serde_json::Value::String("hello".into()))
        );
    }

    #[test]
    fn esc_closes() {
        let mut e = EditorOverlay::new("Edit");
        assert_eq!(e.handle_key(key(KeyCode::Esc)), OverlayAction::Close);
    }

    #[test]
    fn backspace_joins_with_previous_line() {
        let mut e = EditorOverlay::new("Edit").with_prefill("a\nb");
        // Cursor is at end of "b". Backspace x2 -> "a"
        e.handle_key(key(KeyCode::Backspace));
        e.handle_key(key(KeyCode::Backspace));
        assert_eq!(e.text(), "a");
    }

    #[test]
    fn arrows_move_cursor() {
        let mut e = EditorOverlay::new("Edit").with_prefill("ab\ncd");
        e.handle_key(key(KeyCode::Up));
        // Cursor at (0, 2). Type X -> "abX\ncd"
        e.handle_key(ch('X'));
        assert_eq!(e.text(), "abX\ncd");
    }

    #[test]
    fn with_prefill_initial_text() {
        let e = EditorOverlay::new("Edit").with_prefill("preset");
        assert_eq!(e.text(), "preset");
    }

    #[test]
    fn paste_inserts_multiline_at_cursor() {
        let mut e = EditorOverlay::new("Edit").with_prefill("ab\ncd");
        // Cursor starts at end of "cd".
        e.handle_paste("X\nY");
        assert_eq!(e.text(), "ab\ncdX\nY");
        assert_eq!(e.cursor, (2, 1));
    }

    #[test]
    fn paste_normalizes_crlf_and_keeps_tabs() {
        let mut e = EditorOverlay::new("Edit");
        e.handle_paste("x\r\ny\tz");
        assert_eq!(e.text(), "x\ny\tz");
    }

    fn snapshot(e: &mut EditorOverlay, area: Rect) -> Vec<String> {
        let mut buf = Buffer::empty(area);
        let theme = crate::theme::Theme::default();
        let ctx = OverlayCtx {
            theme: &theme,
            viewport: area,
        };
        let modal = e.measure(area);
        e.render(modal, &mut buf, &ctx);
        let mut out = Vec::with_capacity(usize::from(area.height));
        for y in 0..area.height {
            let mut row = String::new();
            for x in 0..area.width {
                row.push_str(buf[(x, y)].symbol());
            }
            out.push(row.trim_end().to_owned());
        }
        out
    }

    #[test]
    fn render_default_paints_title_and_help() {
        let mut e = EditorOverlay::new("Compose");
        let lines = snapshot(&mut e, Rect::new(0, 0, 80, 24));
        assert!(lines.iter().any(|l| l.contains("Compose")));
        assert!(lines.iter().any(|l| l.contains("ctrl+s to save")));
    }

    #[test]
    fn render_with_prefill_paints_lines() {
        let mut e = EditorOverlay::new("Compose").with_prefill("first\nsecond");
        let lines = snapshot(&mut e, Rect::new(0, 0, 80, 24));
        assert!(lines.iter().any(|l| l.contains("first")));
        assert!(lines.iter().any(|l| l.contains("second")));
    }

    #[test]
    fn render_scrolls_to_keep_the_cursor_row_visible() {
        // 25 lines in a viewport whose modal body shows 17 rows: the
        // cursor parks on "line24", previously clipped off-screen.
        let body: Vec<String> = (0..25).map(|i| format!("line{i:02}")).collect();
        let mut e = EditorOverlay::new("Compose").with_prefill(body.join("\n"));
        let lines = snapshot(&mut e, Rect::new(0, 0, 80, 24));
        assert!(lines.iter().any(|l| l.contains("line24")));
        // The window scrolled down, hiding the first rows.
        assert!(!lines.iter().any(|l| l.contains("line00")));
    }

    #[test]
    fn render_narrow_viewport_still_paints_box() {
        let mut e = EditorOverlay::new("Compose");
        let lines = snapshot(&mut e, Rect::new(0, 0, 42, 12));
        assert!(lines.iter().any(|l| l.contains("Compose")));
    }

    #[test]
    fn cursor_maps_to_display_columns_for_wide_chars() {
        let (_, cursor) = wrap_body(&["\u{65e5}\u{672c}\u{8a9e}".to_owned()], (0, 3), 80);
        assert_eq!(cursor, (0, 6));
        let (_, cursor) = wrap_body(&["\u{65e5}\u{672c}\u{8a9e}".to_owned()], (0, 1), 80);
        assert_eq!(cursor, (0, 2));
    }

    #[test]
    fn cursor_maps_to_display_columns_for_grapheme_clusters() {
        let family = "a\u{1f468}\u{200d}\u{1f469}\u{200d}\u{1f467}z";
        let (_, cursor) = wrap_body(&[family.to_owned()], (0, 6), 80);
        assert_eq!(cursor, (0, 3));
        let (_, cursor) = wrap_body(&["\u{ff76}\u{ff9e}z".to_owned()], (0, 2), 80);
        assert_eq!(cursor, (0, 2));
    }

    #[test]
    fn cursor_maps_into_the_wrapped_rows() {
        let (wrapped, cursor) = wrap_body(&["abcdef".to_owned()], (0, 4), 3);
        assert_eq!(wrapped, vec!["abc".to_owned(), "def".to_owned()]);
        assert_eq!(cursor, (1, 1));
        let (wrapped, cursor) = wrap_body(&["abcdef".to_owned()], (0, 6), 3);
        assert_eq!(
            wrapped,
            vec!["abc".to_owned(), "def".to_owned(), String::new()]
        );
        assert_eq!(
            cursor,
            (2, 0),
            "an end-of-line cursor at the exact width wraps onto its own row"
        );
    }

    #[test]
    fn render_paints_the_cursor_after_wide_chars() {
        let mut e = EditorOverlay::new("Compose").with_prefill("\u{65e5}");
        let area = Rect::new(0, 0, 80, 24);
        let modal = e.measure(area);
        let inner = Rect::new(
            modal.x + 1,
            modal.y + 1,
            modal.width.saturating_sub(2),
            modal.height.saturating_sub(2),
        );
        let body = Rect::new(
            inner.x,
            inner.y,
            inner.width,
            inner.height.saturating_sub(1),
        );
        let mut buf = Buffer::empty(area);
        let theme = crate::theme::Theme::default();
        let ctx = OverlayCtx {
            theme: &theme,
            viewport: area,
        };
        e.render(modal, &mut buf, &ctx);
        assert!(!buf[(body.x, body.y)].modifier.contains(Modifier::REVERSED));
        assert!(
            buf[(body.x + 2, body.y)]
                .modifier
                .contains(Modifier::REVERSED)
        );
    }

    #[test]
    fn render_keeps_the_cursor_visible_at_the_exact_body_width() {
        let width = 78usize;
        let mut e = EditorOverlay::new("Compose").with_prefill("a".repeat(width));
        let area = Rect::new(0, 0, 80, 24);
        let modal = e.measure(area);
        let inner = Rect::new(
            modal.x + 1,
            modal.y + 1,
            modal.width.saturating_sub(2),
            modal.height.saturating_sub(2),
        );
        let body = Rect::new(
            inner.x,
            inner.y,
            inner.width,
            inner.height.saturating_sub(1),
        );
        assert_eq!(usize::from(body.width), width);
        let mut buf = Buffer::empty(area);
        let theme = crate::theme::Theme::default();
        let ctx = OverlayCtx {
            theme: &theme,
            viewport: area,
        };
        e.render(modal, &mut buf, &ctx);
        let clipped =
            (body.x..body.right()).any(|x| buf[(x, body.y)].modifier.contains(Modifier::REVERSED));
        assert!(!clipped, "the cursor must not be clipped at the right edge");
        assert!(
            buf[(body.x, body.y + 1)]
                .modifier
                .contains(Modifier::REVERSED),
            "the cursor wraps onto the empty row below the filled line"
        );
    }
}
