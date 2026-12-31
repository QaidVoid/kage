//! Yes/no/cancel confirmation overlay.
//!
//! Bare-minimum primitive behind the plugin confirm dialog. The overlay shows a
//! wrapped message and two options ("Yes" / "No").
//! Enter resolves with the current selection as a JSON boolean; Esc
//! and Ctrl+C close without resolving.
//!
//! Tab / Left / Right move between Yes and No. `y` and `n` are
//! shortcuts that resolve immediately.

use ratatui::buffer::Buffer;
use ratatui::crossterm::event::{KeyCode, KeyEvent, KeyEventKind, KeyModifiers};
use ratatui::layout::{Constraint, Layout, Rect};
use ratatui::style::{Color, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Paragraph, Widget};

use crate::overlay::widget::{OverlayAction, OverlayCtx, OverlayWidget};
use crate::theme::Theme;
use crate::view::frame::selected_style;

/// Which option the user is hovering. Defaults to [`Choice::No`] so a
/// stray Enter on a destructive prompt doesn't fire the dangerous path.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Choice {
    /// Confirm.
    Yes,
    /// Decline.
    No,
}

/// Modal yes/no overlay.
#[derive(Debug)]
pub struct ConfirmOverlay {
    title: String,
    message: String,
    selected: Choice,
}

impl ConfirmOverlay {
    /// Build a confirm dialog with the given title and message body.
    /// Default selection is [`Choice::No`].
    #[must_use]
    pub fn new(title: impl Into<String>, message: impl Into<String>) -> Self {
        Self {
            title: title.into(),
            message: message.into(),
            selected: Choice::No,
        }
    }

    /// Override the default selection (e.g. for affirmative prompts
    /// where `Yes` is the safe answer).
    #[must_use]
    pub fn with_default(mut self, choice: Choice) -> Self {
        self.selected = choice;
        self
    }

    /// The byte ranges of the message's rows at `width` columns.
    fn message_rows(&self, width: u16) -> Vec<(usize, usize)> {
        crate::view::wrap_input_rows(&self.message, width)
    }

    /// Current highlighted option. Exposed for tests.
    #[must_use]
    pub fn selected(&self) -> Choice {
        self.selected
    }

    fn toggle(&mut self) {
        self.selected = match self.selected {
            Choice::Yes => Choice::No,
            Choice::No => Choice::Yes,
        };
    }
}

impl OverlayWidget for ConfirmOverlay {
    fn title(&self) -> String {
        self.title.clone()
    }

    fn color(&self, theme: &Theme) -> Option<Color> {
        Some(theme.warning_fg)
    }

    fn content_rows(&self, width: u16) -> u16 {
        u16::try_from(self.message_rows(width).len() + 2).unwrap_or(u16::MAX)
    }

    fn render(&mut self, area: Rect, buf: &mut Buffer, ctx: &OverlayCtx<'_>) {
        let [message, buttons] =
            Layout::vertical([Constraint::Min(0), Constraint::Length(1)]).areas(area);
        let style = Style::default().fg(ctx.theme.overlay_fg);
        let rows: Vec<Line<'_>> = self
            .message_rows(message.width)
            .into_iter()
            .map(|(start, end)| Line::styled(&self.message[start..end], style))
            .collect();
        Widget::render(Paragraph::new(rows), message, buf);

        let button = |text, choice| {
            let style = if self.selected == choice {
                selected_style()
            } else {
                Style::default().fg(ctx.theme.muted_fg)
            };
            Span::styled(text, style)
        };
        let line = Line::from(vec![
            button("  Yes  ", Choice::Yes),
            Span::raw("   "),
            button("  No  ", Choice::No),
        ]);
        Widget::render(line, buttons, buf);
    }

    fn footer_hint(&self) -> &'static str {
        "y or n to answer \u{b7} esc to cancel"
    }

    fn handle_key(&mut self, key: KeyEvent) -> OverlayAction {
        if key.kind != KeyEventKind::Press {
            return OverlayAction::Stay;
        }
        if key.modifiers.contains(KeyModifiers::CONTROL) && matches!(key.code, KeyCode::Char('c')) {
            return OverlayAction::Close;
        }
        if key
            .modifiers
            .intersects(KeyModifiers::CONTROL | KeyModifiers::ALT | KeyModifiers::SUPER)
        {
            return OverlayAction::Stay;
        }
        match key.code {
            KeyCode::Esc => OverlayAction::Close,
            KeyCode::Tab | KeyCode::BackTab | KeyCode::Left | KeyCode::Right => {
                self.toggle();
                OverlayAction::Stay
            }
            KeyCode::Char('y' | 'Y') => OverlayAction::Resolve(serde_json::Value::Bool(true)),
            KeyCode::Char('n' | 'N') => OverlayAction::Resolve(serde_json::Value::Bool(false)),
            KeyCode::Enter => {
                let value = matches!(self.selected, Choice::Yes);
                OverlayAction::Resolve(serde_json::Value::Bool(value))
            }
            _ => OverlayAction::Stay,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn key(code: KeyCode) -> KeyEvent {
        KeyEvent::new(code, KeyModifiers::NONE)
    }

    #[test]
    fn defaults_to_no() {
        let c = ConfirmOverlay::new("Delete?", "are you sure?");
        assert_eq!(c.selected(), Choice::No);
    }

    #[test]
    fn enter_resolves_with_current_selection() {
        let mut c = ConfirmOverlay::new("ok?", "msg");
        let action = c.handle_key(key(KeyCode::Enter));
        assert_eq!(
            action,
            OverlayAction::Resolve(serde_json::Value::Bool(false))
        );
    }

    #[test]
    fn tab_toggles_selection() {
        let mut c = ConfirmOverlay::new("ok?", "msg");
        c.handle_key(key(KeyCode::Tab));
        assert_eq!(c.selected(), Choice::Yes);
        c.handle_key(key(KeyCode::Tab));
        assert_eq!(c.selected(), Choice::No);
    }

    #[test]
    fn y_shortcut_resolves_true() {
        let mut c = ConfirmOverlay::new("ok?", "msg");
        let action = c.handle_key(key(KeyCode::Char('y')));
        assert_eq!(
            action,
            OverlayAction::Resolve(serde_json::Value::Bool(true))
        );
    }

    #[test]
    fn n_shortcut_resolves_false() {
        let mut c = ConfirmOverlay::new("ok?", "msg");
        let action = c.handle_key(key(KeyCode::Char('n')));
        assert_eq!(
            action,
            OverlayAction::Resolve(serde_json::Value::Bool(false))
        );
    }

    #[test]
    fn modified_y_and_n_are_ignored() {
        let mut c = ConfirmOverlay::new("ok?", "msg");
        let ctrl_y = KeyEvent::new(KeyCode::Char('y'), KeyModifiers::CONTROL);
        assert_eq!(c.handle_key(ctrl_y), OverlayAction::Stay);
        let alt_n = KeyEvent::new(KeyCode::Char('n'), KeyModifiers::ALT);
        assert_eq!(c.handle_key(alt_n), OverlayAction::Stay);
        let shift_y = KeyEvent::new(KeyCode::Char('Y'), KeyModifiers::SHIFT);
        assert_eq!(
            c.handle_key(shift_y),
            OverlayAction::Resolve(serde_json::Value::Bool(true))
        );
    }

    #[test]
    fn esc_closes_without_resolving() {
        let mut c = ConfirmOverlay::new("ok?", "msg");
        assert_eq!(c.handle_key(key(KeyCode::Esc)), OverlayAction::Close);
    }

    #[test]
    fn with_default_overrides_initial_selection() {
        let c = ConfirmOverlay::new("ok?", "msg").with_default(Choice::Yes);
        assert_eq!(c.selected(), Choice::Yes);
    }

    #[test]
    fn a_long_message_wraps_above_the_buttons() {
        let mut c = ConfirmOverlay::new("Delete?", "one two three four five six seven eight");
        let rows = crate::overlay::widget::snapshot(&mut c, 30, 12);
        let at = |text: &str| rows.iter().position(|row| row.contains(text));
        assert_eq!(at("Delete?"), Some(6), "{rows:#?}");
        assert_eq!(at("one two"), Some(7), "{rows:#?}");
        assert_eq!(at("Yes"), Some(10), "{rows:#?}");
        assert!(rows[10].contains("No"), "{rows:#?}");
    }

    #[test]
    fn a_tiny_screen_does_not_panic() {
        let mut c = ConfirmOverlay::new("Save?", "unsaved changes");
        for (width, height) in [(1, 1), (3, 2), (12, 3), (12, 4)] {
            crate::overlay::widget::snapshot(&mut c, width, height);
        }
    }
}
