//! The line that closes a turn: how long kage worked, when it was done,
//! the files it changed and what packages tell about it.

use chrono::{DateTime, Local, NaiveDate};
use kage_core::protocol::TurnField;
use ratatui::style::Style;
use ratatui::text::{Line, Span};

use super::marked_rows;
use super::widget::{BlockWidget, RenderCtx};
use crate::buffer::Block;
use crate::theme::current;

/// The whole line as text: the closing `text`, then each field.
pub(crate) fn closing_text(text: &str, fields: &[TurnField]) -> String {
    let mut line = text.to_owned();
    for field in fields {
        line.push_str(" \u{b7} ");
        line.push_str(&field.text);
    }
    line
}

/// The text of the line that closes a turn: how long kage worked, when it
/// was done, then the files it changed with the added and removed lines.
pub(crate) fn turn_text(
    took_ms: u64,
    done: &str,
    files: usize,
    (added, removed): (usize, usize),
) -> String {
    let took = super::tool_view::format_seconds(took_ms);
    let text = format!("Worked for {took} \u{b7} done {done}");
    if files == 0 {
        return text;
    }
    let noun = if files == 1 { "file" } else { "files" };
    let lines = if added + removed == 0 {
        String::new()
    } else {
        format!(" +{added} -{removed}")
    };
    format!("{text} \u{b7} {files} {noun}{lines}")
}

/// The time of day of `at`, with its date when that is not today.
pub(crate) fn done_at(at: DateTime<Local>, today: NaiveDate) -> String {
    let format = if at.date_naive() == today {
        "%H:%M"
    } else {
        "%Y-%m-%d %H:%M"
    };
    at.format(format).to_string()
}

/// A turn's closing line, with its line counts in the diff colors.
fn turn_line(text: &str) -> Line<'static> {
    let theme = current();
    let spans = text.split_inclusive(' ').map(|word| {
        let style = match word.as_bytes()[0] {
            b'+' => Style::default().fg(theme.success_fg),
            b'-' => Style::default().fg(theme.tool_error_fg),
            _ => Style::default().fg(theme.muted_fg),
        };
        Span::styled(word.to_owned(), style)
    });
    Line::from(spans.collect::<Vec<_>>())
}

/// Draws a [`Block::Turn`].
pub(crate) struct TurnWidget {
    text: String,
    fields: String,
}

impl TurnWidget {
    /// The widget of `block`, or `None` when it closes no turn.
    pub(crate) fn from_block(block: &Block) -> Option<Self> {
        match block {
            Block::Turn { text, fields, .. } => Some(Self {
                text: text.clone(),
                fields: closing_text("", fields),
            }),
            _ => None,
        }
    }
}

impl BlockWidget for TurnWidget {
    fn lines(&self, width: u16, ctx: &RenderCtx<'_>) -> Vec<Line<'static>> {
        let mut line = turn_line(&self.text);
        if !self.fields.is_empty() {
            let muted = Style::default().fg(current().muted_fg);
            line.push_span(Span::styled(self.fields.clone(), muted));
        }
        marked_rows(None, vec![line], width, ctx.emphasis)
    }
}
