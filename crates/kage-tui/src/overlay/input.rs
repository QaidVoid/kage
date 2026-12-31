//! Single-line text input overlay.
//!
//! Bare-minimum primitive behind the plugin input dialog. The overlay is
//! a single-line editor. Enter resolves with the typed string as a
//! JSON string value; Esc and Ctrl+C close without resolving.
//!
//! Internally wraps a [`crate::cmdline::CommandLine`] with an empty
//! command registry so the same Backspace / Left / Right / Home / End
//! key map applies. No completion popup ever opens because there are
//! no commands to match.

use ratatui::buffer::Buffer;
use ratatui::crossterm::event::KeyEvent;
use ratatui::layout::Rect;
use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span};
use unicode_segmentation::UnicodeSegmentation as _;

use crate::cmdline::{CommandLine, CommandLineEvent};
use crate::cmdparse::EmptyResolver;
use crate::command::CommandSpec;
use crate::overlay::widget::{OverlayAction, OverlayCtx, OverlayWidget};
use crate::view::UnicodeWidthStr as _;
use crate::view::frame::POINTER;

/// Modal single-line input overlay.
#[derive(Debug)]
pub struct InputOverlay {
    title: String,
    placeholder: Option<String>,
    cmdline: CommandLine,
}

impl InputOverlay {
    /// Build an empty input dialog with the given title.
    #[must_use]
    pub fn new(title: impl Into<String>) -> Self {
        Self {
            title: title.into(),
            placeholder: None,
            cmdline: CommandLine::new(),
        }
    }

    /// Attach a placeholder shown in dimmed text while the input is
    /// empty. The placeholder is not part of the resolved value.
    #[must_use]
    pub fn with_placeholder(mut self, hint: impl Into<String>) -> Self {
        self.placeholder = Some(hint.into());
        self
    }

    /// Current typed text. Exposed for tests.
    #[must_use]
    pub fn text(&self) -> &str {
        self.cmdline.text()
    }
}

impl OverlayWidget for InputOverlay {
    fn title(&self) -> String {
        self.title.clone()
    }

    fn content_rows(&self, _width: u16) -> u16 {
        1
    }

    fn render(&mut self, area: Rect, buf: &mut Buffer, ctx: &OverlayCtx<'_>) {
        let (text, cursor) = (self.cmdline.text(), self.cmdline.cursor());
        let caret = Style::default().add_modifier(Modifier::REVERSED);
        let mut spans = vec![Span::styled(
            POINTER,
            Style::default().fg(ctx.theme.input_glyph_fg),
        )];
        if text.is_empty() {
            let hint = self.placeholder.clone().unwrap_or_default();
            let muted = Style::default().fg(ctx.theme.muted_fg);
            spans.extend([Span::styled(" ", caret), Span::styled(hint, muted)]);
        } else {
            let style = Style::default().fg(ctx.theme.overlay_fg);
            let room = usize::from(area.width).saturating_sub(POINTER.width() + 1);
            let start = tail_start(&text[..cursor], room);
            let under = text[cursor..].graphemes(true).next().unwrap_or(" ");
            let after = text.get(cursor + under.len()..).unwrap_or("");
            spans.extend([
                Span::styled(text[start..cursor].to_owned(), style),
                Span::styled(under.to_owned(), style.patch(caret)),
                Span::styled(after.to_owned(), style),
            ]);
        }
        buf.set_line(area.x, area.y, &Line::from(spans), area.width);
    }

    fn handle_key(&mut self, key: KeyEvent) -> OverlayAction {
        let empty: [&CommandSpec; 0] = [];
        match self.cmdline.handle_key(key, &empty, &EmptyResolver) {
            CommandLineEvent::Pending => OverlayAction::Stay,
            CommandLineEvent::Cancelled => OverlayAction::Close,
            CommandLineEvent::Submit(text) => {
                OverlayAction::Resolve(serde_json::Value::String(text))
            }
        }
    }

    fn handle_paste(&mut self, text: &str) {
        let empty: [&CommandSpec; 0] = [];
        self.cmdline.paste_str(text, &empty, &EmptyResolver);
    }
}

/// Where the last `room` columns of `text` start.
fn tail_start(text: &str, room: usize) -> usize {
    let mut start = text.len();
    let mut used = 0;
    for (at, grapheme) in text.grapheme_indices(true).rev() {
        used += grapheme.width();
        if used > room {
            break;
        }
        start = at;
    }
    start
}

#[cfg(test)]
mod tests {
    use ratatui::crossterm::event::{KeyCode, KeyModifiers};

    use super::*;

    fn key(code: KeyCode) -> KeyEvent {
        KeyEvent::new(code, KeyModifiers::NONE)
    }

    fn ch(c: char) -> KeyEvent {
        KeyEvent::new(KeyCode::Char(c), KeyModifiers::NONE)
    }

    #[test]
    fn typing_appends_to_text() {
        let mut i = InputOverlay::new("Name");
        for c in "abc".chars() {
            i.handle_key(ch(c));
        }
        assert_eq!(i.text(), "abc");
    }

    #[test]
    fn paste_inserts_into_the_field_skipping_newlines() {
        let mut i = InputOverlay::new("Name");
        i.handle_paste("hel\nlo");
        assert_eq!(i.text(), "hello");
    }

    #[test]
    fn enter_resolves_with_typed_text() {
        let mut i = InputOverlay::new("Name");
        for c in "hi".chars() {
            i.handle_key(ch(c));
        }
        let action = i.handle_key(key(KeyCode::Enter));
        assert_eq!(
            action,
            OverlayAction::Resolve(serde_json::Value::String("hi".into()))
        );
    }

    #[test]
    fn esc_closes_without_resolving() {
        let mut i = InputOverlay::new("Name");
        assert_eq!(i.handle_key(key(KeyCode::Esc)), OverlayAction::Close);
    }

    #[test]
    fn backspace_deletes_previous_char() {
        let mut i = InputOverlay::new("Name");
        for c in "ab".chars() {
            i.handle_key(ch(c));
        }
        i.handle_key(key(KeyCode::Backspace));
        assert_eq!(i.text(), "a");
    }

    #[test]
    fn placeholder_is_optional() {
        let i = InputOverlay::new("Name").with_placeholder("type something");
        assert_eq!(i.text(), "");
    }

    #[test]
    fn a_long_text_scrolls_to_the_cursor() {
        let mut i = InputOverlay::new("Name");
        for c in "abcdefghijklmnopqrstuvwxyz".chars() {
            i.handle_key(ch(c));
        }
        let rows = crate::overlay::widget::snapshot(&mut i, 20, 5);
        assert!(rows[2].contains("Name"), "{rows:#?}");
        assert!(rows[3].contains("xyz"), "{rows:#?}");
        assert!(!rows[3].contains("abc"), "{rows:#?}");
    }
}
