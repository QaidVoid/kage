//! The conversation pane in the middle of the window.
//!
//! A plain row is a label; an assistant row is a `MarkdownSource` shown with
//! smudge's markdown view, so a reply reads as formatted text as it arrives.

use smudge::markdown::{MarkdownOptions, markdown_blocks};
use smudge::prelude::*;

use super::bridge::{AppState, TranscriptRow};

/// Builds the transcript: a heading, a find bar and the rows of the
/// conversation.
///
/// The selected session's title is read from the titles signal; the rows
/// come from the transcript signal, which the bridge refreshes after each
/// store mutation. The find bar filters rows by substring when Ctrl+F
/// opened it.
#[must_use]
pub fn transcript(state: &AppState) -> impl IntoElement {
    let titles = state.session_titles.clone();
    let selected = state.selected_session.clone();
    let rows = state.transcript_rows.clone();
    let find_open = state.find_open.clone();
    let find_text = state.find_text.clone();
    let stream_lines = state.stream_lines.clone();

    column()
        .grow(1.0)
        .padding(px(12.0))
        .gap(Size {
            width: 0.0,
            height: 8.0,
        })
        .child(
            label(move || {
                let at = selected.get();
                titles
                    .get()
                    .get(at)
                    .cloned()
                    .unwrap_or_else(|| "Conversation".to_owned())
            })
            .weight(FontWeight::SEMI_BOLD),
        )
        .child(show(move || find_open.get(), {
            let value = find_text.clone();
            move || {
                row()
                    .gap(Size {
                        width: 8.0,
                        height: 0.0,
                    })
                    .child(label("Find"))
                    .child(text_input(value.clone()).grow(1.0))
            }
        }))
        .child(
            scroll(
                for_each(
                    move || {
                        let needle = find_text.get().to_lowercase();
                        rows.get()
                            .into_iter()
                            .enumerate()
                            .filter(|(_, row)| {
                                needle.is_empty() || row_text(row).to_lowercase().contains(&needle)
                            })
                            .collect::<Vec<(usize, TranscriptRow)>>()
                    },
                    |(index, _)| *index,
                    |(_, row)| match row {
                        TranscriptRow::Plain(text) => panel().child(label(text)),
                        TranscriptRow::Markdown(source) => {
                            panel().child(markdown_blocks(&source, MarkdownOptions::default()))
                        }
                    },
                )
                .column()
                .gap(Size {
                    width: 0.0,
                    height: 4.0,
                }),
            )
            .grow(1.0),
        )
        .child(label(move || {
            let lines = stream_lines.get();
            lines.last().cloned().unwrap_or_default()
        }))
}

/// The plain text of a row, for the find filter.
fn row_text(row: &TranscriptRow) -> String {
    match row {
        TranscriptRow::Plain(text) => text.clone(),
        TranscriptRow::Markdown(source) => source.text(),
    }
}
