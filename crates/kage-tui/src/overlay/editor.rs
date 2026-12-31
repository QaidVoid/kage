//! Multi-line text editor overlay.
//!
//! Bare-minimum primitive behind the plugin editor dialog. The overlay paints a large bordered modal hosting a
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
use ratatui::layout::Rect;
use ratatui::style::{Modifier, Style};
use ratatui::text::Line;
use ratatui::widgets::{Paragraph, Widget};
use unicode_segmentation::UnicodeSegmentation;

use crate::overlay::widget::{OverlayAction, OverlayCtx, OverlayWidget};

/// Fewest rows of the text the dialog opens with.
const MIN_ROWS: usize = 6;
/// Most rows of the text before it scrolls.
const MAX_ROWS: usize = 17;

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
    fn title(&self) -> String {
        self.title.clone()
    }

    fn content_rows(&self, width: u16) -> u16 {
        let (rows, _) = wrap_body(&self.lines, self.cursor, usize::from(width));
        u16::try_from(rows.len().clamp(MIN_ROWS, MAX_ROWS)).unwrap_or(u16::MAX)
    }

    fn render(&mut self, area: Rect, buf: &mut Buffer, ctx: &OverlayCtx<'_>) {
        // Keep the cursor row on screen: when it falls below the
        // visible window, scroll just far enough to bring it back.
        // The offset is derived per frame from the cursor, so there
        // is no scroll state to keep in sync with edits.
        let visible = usize::from(area.height);
        let (wrapped, cursor) = wrap_body(&self.lines, self.cursor, usize::from(area.width));
        let offset = (cursor.0 + 1).saturating_sub(visible);
        let style = Style::default().fg(ctx.theme.overlay_fg);
        let lines: Vec<Line<'static>> = wrapped
            .into_iter()
            .map(|l| Line::styled(l, style))
            .collect();
        let scroll = u16::try_from(offset).unwrap_or(u16::MAX);
        Widget::render(Paragraph::new(lines).scroll((scroll, 0)), area, buf);
        Self::paint_cursor(area, buf, offset, cursor);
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

    #[test]
    fn a_long_text_scrolls_to_keep_the_cursor_row_visible() {
        let body: Vec<String> = (0..25).map(|i| format!("line{i:02}")).collect();
        let mut e = EditorOverlay::new("Compose").with_prefill(body.join("\n"));
        let rows = crate::overlay::widget::snapshot(&mut e, 80, 24);
        assert!(rows.iter().any(|l| l.contains("Compose")), "{rows:#?}");
        assert!(rows.iter().any(|l| l.contains("line24")), "{rows:#?}");
        assert!(!rows.iter().any(|l| l.contains("line00")), "{rows:#?}");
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

    fn painted(text: &str, area: Rect) -> Buffer {
        let mut buf = Buffer::empty(area);
        let theme = crate::theme::Theme::default();
        let ctx = OverlayCtx {
            theme: &theme,
            viewport: area,
        };
        EditorOverlay::new("Compose")
            .with_prefill(text)
            .render(area, &mut buf, &ctx);
        buf
    }

    #[test]
    fn render_paints_the_cursor_after_wide_chars() {
        let buf = painted("\u{65e5}", Rect::new(0, 0, 20, 4));
        assert!(!buf[(0, 0)].modifier.contains(Modifier::REVERSED));
        assert!(buf[(2, 0)].modifier.contains(Modifier::REVERSED));
    }

    #[test]
    fn the_cursor_wraps_onto_the_next_row_at_the_exact_width() {
        let buf = painted(&"a".repeat(20), Rect::new(0, 0, 20, 4));
        assert!((0..20).all(|x| !buf[(x, 0)].modifier.contains(Modifier::REVERSED)));
        assert!(buf[(0, 1)].modifier.contains(Modifier::REVERSED));
    }
}
