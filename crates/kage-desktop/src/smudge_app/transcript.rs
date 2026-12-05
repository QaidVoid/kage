//! The conversation pane in the middle of the window.
//!
//! A plain row is a label; an assistant row is a `MarkdownSource` shown with
//! smudge's markdown view, so a reply reads as formatted text as it arrives.
//! A row that carries media shows its images beneath the text. The image
//! pixels arrive from smudge's loader on a later frame, so each image is
//! bound to its source rather than read once.

use std::cell::RefCell;
use std::collections::HashMap;
use std::rc::Rc;

use base64::Engine as _;
use smudge::image::{ImageSource, LoadState};
use smudge::markdown::{MarkdownOptions, markdown_blocks};

/// The markdown options kage's transcript views share.
///
/// Footnotes render by default. Math is recognized when a resolver is
/// present. Smudge ships no TeX renderer, so a TeX expression keeps its
/// source as inline code, which is the same output the old shell gave.
pub(crate) fn markdown_options() -> MarkdownOptions {
    MarkdownOptions::default().math(|_tex, _style| None)
}
use smudge::prelude::*;

use super::bridge::{AppState, TranscriptRow};
use super::detail::{self, FoldState};
use super::images;

/// The width an image in the transcript is shown at, in logical pixels.
const MEDIA_WIDTH: f32 = 320.0;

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
    let find_matches = state.find_matches.clone();
    let find_current = state.find_current.clone();
    let stream_lines = state.stream_lines.clone();
    // One source per distinct image, kept for as long as this transcript
    // view lives. The source's state signal wakes the image binding when the
    // worker delivers the pixels, so a row does not reload on every frame.
    let sources = Rc::new(RefCell::new(HashMap::<String, ImageSource>::new()));
    // The detail rows and the vim cursor rail read the app's one state, so
    // a vim outcome changes this view instead of a copy rebuilt per frame.
    let detail = state.detail.clone();
    let fold = detail.fold.clone();
    let fold_label = detail.fold.clone();
    let find_typing = detail.typing.clone();

    column()
        .grow(1.0)
        .padding(px(12.0))
        .gap(Size {
            width: 0.0,
            height: 8.0,
        })
        .child(
            row()
                .gap(Size {
                    width: 8.0,
                    height: 0.0,
                })
                .align_items(Align::Center)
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
                .child(spacer().grow(1.0))
                .child(
                    button(move || {
                        if fold_label.get().all_open() {
                            "Fold all".to_owned()
                        } else {
                            "Unfold all".to_owned()
                        }
                    })
                    .on_press(move || fold.update(FoldState::toggle_all)),
                ),
        )
        .child(show(move || find_open.get(), {
            let value = find_text.clone();
            let typing = find_typing.clone();
            move || {
                let typing = typing.clone();
                row()
                    .gap(Size {
                        width: 8.0,
                        height: 0.0,
                    })
                    .child(label("Find"))
                    .child(
                        text_input(value.clone())
                            .grow(1.0)
                            .on_focus(move |focused| typing.set(focused)),
                    )
            }
        }))
        .child(for_each(
            {
                let store = Rc::clone(&state.store);
                let rows = rows.clone();
                move || {
                    // Re-read the ask list whenever a refresh lands, and key
                    // the card by the ask itself so answering one ask mounts
                    // the next instead of leaving the old card on screen.
                    let _ = rows.get();
                    let data = store.borrow();
                    data.active_asks()
                        .first()
                        .map(|(_, ask)| (ask.request_id.clone(), format!("{ask:?}")))
                        .into_iter()
                        .collect::<Vec<_>>()
                }
            },
            |(request, shape)| (request.clone(), shape.clone()),
            {
                let store = Rc::clone(&state.store);
                let rows = rows.clone();
                let lines = state.transcript_lines.clone();
                let detail = detail.clone();
                move |_| {
                    detail::approval_card(&store, &rows, &lines, &detail)
                        .unwrap_or_else(|| column().into_any())
                }
            },
        ))
        .child(
            scroll(
                for_each(
                    move || {
                        rows.get()
                            .into_iter()
                            .enumerate()
                            .collect::<Vec<(usize, TranscriptRow)>>()
                    },
                    |(index, _)| *index,
                    {
                        let sources = Rc::clone(&sources);
                        let store = Rc::clone(&state.store);
                        let rows_signal = state.transcript_rows.clone();
                        let lines_signal = state.transcript_lines.clone();
                        let detail = detail.clone();
                        let matches = find_matches.clone();
                        let current = find_current.clone();
                        move |(index, item)| {
                            let matches = matches.get();
                            let current = current.get();
                            let tint = if super::find::is_current(&matches, current, index) {
                                Some(ColorToken::SURFACE_SELECTED)
                            } else if super::find::is_match(&matches, index) {
                                Some(ColorToken::SURFACE_HOVER)
                            } else {
                                None
                            };
                            if let Some(detail_row) = detail::row_for_item(
                                &store,
                                &rows_signal,
                                &lines_signal,
                                &detail,
                                index,
                            ) {
                                return tinted(tint, detail_row);
                            }
                            let data = store.borrow();
                            let media = media_entries(&data, index);
                            // A media item's row is a debug rendering of the
                            // base64 blob; the image below carries it, so the
                            // dump is not shown.
                            let media_only = is_media_item(&data, index);
                            let mut body = column().gap(Size {
                                width: 0.0,
                                height: 6.0,
                            });
                            if !media_only {
                                body = body.child(match item {
                                    TranscriptRow::Plain(text) => panel().child(label(text)),
                                    TranscriptRow::Markdown(source) => {
                                        panel().child(markdown_blocks(&source, markdown_options()))
                                    }
                                });
                            }
                            for (mime, data) in media {
                                body = body.child(media_view(mime, data, &sources));
                            }
                            // Detail rows carry their own rail; a plain row
                            // gets one here so the vim cursor marks it too.
                            let cursor = detail.cursor.clone();
                            let marked = row()
                                .gap(Size {
                                    width: 4.0,
                                    height: 0.0,
                                })
                                .align_items(Align::Start)
                                .child(
                                    label(move || {
                                        if cursor.get() == Some(index) {
                                            "\u{258c}".to_owned()
                                        } else {
                                            " ".to_owned()
                                        }
                                    })
                                    .text_color(ColorToken::ACCENT),
                                )
                                .child(body);
                            tinted(tint, marked.into_any())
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

/// Wraps a row in a panel that carries the find highlight, when there is one.
fn tinted(tint: Option<ColorToken>, row: AnyElement) -> AnyElement {
    let Some(color) = tint else {
        return row;
    };
    panel()
        .width(pct(100.0))
        .background(color)
        .child(row)
        .into_any()
}

/// Whether the transcript item at `index` is a media blob rather than text.
fn is_media_item(store: &crate::store::Store, index: usize) -> bool {
    matches!(
        store
            .active_session()
            .and_then(|session| session.items.get(index)),
        Some(kage_client::TranscriptItem::Media { .. })
    )
}

/// The image and audio chunks of the transcript item at `index`.
///
/// A media item carries one blob. A tool call carries the blobs among its
/// content blocks, in the order the call reported them.
fn media_entries(store: &crate::store::Store, index: usize) -> Vec<(&str, &str)> {
    use kage_client::TranscriptItem;
    use kage_client::wire::{ContentBlock, ToolCallContent};

    let Some(session) = store.active_session() else {
        return Vec::new();
    };
    match session.items.get(index) {
        Some(TranscriptItem::Media { mime, data }) => vec![(mime.as_str(), data.as_str())],
        Some(TranscriptItem::ToolCall(call)) => call
            .content
            .iter()
            .filter_map(|content| match content {
                ToolCallContent::Content(chunk) => match &chunk.content {
                    ContentBlock::Image(blob) | ContentBlock::Audio(blob) => {
                        Some((blob.mime_type.as_str(), blob.data.as_str()))
                    }
                    _ => None,
                },
                _ => None,
            })
            .collect(),
        _ => Vec::new(),
    }
}

/// One media blob, shown as an image when it decodes as one.
///
/// The base64 bytes are decoded here. A blob whose format this build does
/// not decode reports its MIME type and the loader's reason in place of
/// pixels, so a JPEG in a PNG build says so instead of showing nothing.
fn media_view(
    mime: &str,
    data: &str,
    sources: &Rc<RefCell<HashMap<String, ImageSource>>>,
) -> impl IntoElement {
    if !mime.starts_with("image/") {
        return column()
            .child(label(format!("audio clip ({mime})")).text_color(ColorToken::TEXT_MUTED));
    }
    // The key is the base64 text, so a row that rebuilds while the reply
    // streams finds its source without decoding the bytes again.
    let key = images::content_key(data.as_bytes());
    if let Some(source) = sources.borrow().get(&key).cloned() {
        return media_element(mime, source);
    }
    let bytes = match base64::engine::general_purpose::STANDARD.decode(data) {
        Ok(bytes) => bytes,
        Err(error) => {
            crate::warn(&format!(
                "transcript {mime} could not be decoded from base64: {error}"
            ));
            return column().child(
                label(format!("{mime}: invalid base64 data")).text_color(ColorToken::TEXT_MUTED),
            );
        }
    };
    let source = images::source_for_bytes(bytes);
    sources.borrow_mut().insert(key, source.clone());
    media_element(mime, source)
}

/// The image widget and its failure label for one decoded source.
fn media_element(mime: &str, source: ImageSource) -> Element<Panel> {
    let shown = source.clone();
    let status_source = source.clone();
    let status_mime = mime.to_owned();
    let status_shown = status_source.clone();
    column()
        .gap(Size {
            width: 0.0,
            height: 4.0,
        })
        .child(
            image(move || shown.image())
                .width(px(MEDIA_WIDTH))
                .corner_radius(6.0),
        )
        .child(show(
            move || matches!(status_shown.state(), LoadState::Failed(_)),
            move || {
                let status = status_source.clone();
                let mime = status_mime.clone();
                label(move || match status.state() {
                    LoadState::Failed(error) => format!("{mime}: {error}"),
                    _ => String::new(),
                })
                .text_color(ColorToken::TEXT_MUTED)
            },
        ))
}
