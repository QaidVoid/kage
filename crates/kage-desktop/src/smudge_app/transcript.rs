//! The conversation pane in the middle of the window.
//!
//! A plain row is a label; an assistant row is a `MarkdownSource` shown with
//! smudge's markdown view, so a reply reads as formatted text as it arrives.
//! A row that carries media shows its images beneath the text. The image
//! pixels arrive from smudge's loader on a later frame, so each image is
//! bound to its source rather than read once.

use std::cell::RefCell;
use std::rc::Rc;
use std::time::Duration;

use kage_client::wire::{ContentBlock, NoticeTone, ToolCallContent, TurnReason};
use kage_client::{Session, ToolCallItem, TranscriptItem};
use serde_json::Value;
use smudge::core::window::Cursor;
use smudge::image::{ImageSource, LoadState};
use smudge::markdown::{MarkdownOptions, MarkdownSource, markdown_blocks};

/// The markdown options kage's transcript views share.
///
/// Footnotes render by default. Math is recognized when a resolver is
/// present. Smudge ships no TeX renderer, so a TeX expression keeps its
/// source as inline code, which is the same output the old shell gave.
pub(crate) fn markdown_options() -> MarkdownOptions {
    MarkdownOptions::default().math(|_tex, _style| None)
}
use smudge::prelude::*;

use super::StoreCell;
use super::brand;
use super::bridge::{AppState, TranscriptRow};
use super::detail::{self, TodoState, todos_of_call};
use super::images;
use crate::timing::SessionTimes;

/// The width an image in the transcript is shown at, in logical pixels.
const MEDIA_WIDTH: f32 = 320.0;

/// Builds the transcript: a find bar and the rows of the conversation.
///
/// The topbar breadcrumb is the only heading. The rows come from the
/// transcript signal, which the bridge refreshes after each store mutation.
/// The find bar filters rows by substring when Ctrl+F opened it.
#[must_use]
pub fn transcript(state: &AppState) -> impl IntoElement {
    let rows = state.transcript_rows.clone();
    let find_open = state.find_open.clone();
    let find_text = state.find_text.clone();
    let find_matches = state.find_matches.clone();
    let find_current = state.find_current.clone();
    let stream_lines = state.stream_lines.clone();
    // The detail rows and the vim cursor rail read the app's one state, so
    // a vim outcome changes this view instead of a copy rebuilt per frame.
    let detail = state.detail.clone();
    let find_typing = detail.typing.clone();

    column()
        .width(pct(100.0))
        .grow(1.0)
        .min_height(px(0.0))
        .padding_edges(smudge::core::style::Edges {
            top: 2.0,
            right: 12.0,
            bottom: 12.0,
            left: 12.0,
        })
        .align_items(Align::Center)
        .child(
            column()
                .width(pct(100.0))
                .max_width(px(super::bridge::CONTENT_W))
                .grow(1.0)
                .min_height(px(0.0))
                .gap(Size {
                    width: 0.0,
                    height: 8.0,
                })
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
                            rows.with(|_| ());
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
                .child({
                    // Tail-follow: a new row keeps the view pinned to the
                    // end until the user scrolls up, then the scrollbar's
                    // own position holds until they return.
                    let following = RwSignal::new(true);
                    let offset = RwSignal::new(0.0_f32);
                    scroll(
                        for_each(
                            {
                                let store = Rc::clone(&state.store);
                                let versions = RefCell::new(RowVersions::default());
                                move || {
                                    let data = store.borrow();
                                    let mut versions = versions.borrow_mut();
                                    let session = data.active_session();
                                    let times = session.and_then(|s| data.timings(&s.id));
                                    versions.follow(session);
                                    rows.with(|rows| {
                                        rows.iter()
                                            .enumerate()
                                            .map(|(index, row)| {
                                                let version = session.map_or(0, |session| {
                                                    versions.key(session, index, row, times)
                                                });
                                                (index, row.clone(), version)
                                            })
                                            .collect::<Vec<_>>()
                                    })
                                }
                            },
                            |(index, _, version)| (*index, *version),
                            {
                                let store = Rc::clone(&state.store);
                                let rows_signal = state.transcript_rows.clone();
                                let lines_signal = state.transcript_lines.clone();
                                let detail = detail.clone();
                                let matches = find_matches.clone();
                                let current = find_current.clone();
                                let actions = UserActions {
                                    store: Rc::clone(&state.store),
                                    composer: state.composer_text.clone(),
                                    rewind_open: state.rewind_dialog_open.clone(),
                                    rewind_index: state.rewind_index.clone(),
                                    fold: detail.fold.clone(),
                                };
                                move |(index, item, _version)| {
                                    let tint = {
                                        let matches = matches.clone();
                                        let current = current.clone();
                                        move || {
                                            matches.with(|matches| {
                                                if super::find::is_current(
                                                    matches,
                                                    current.get(),
                                                    index,
                                                ) {
                                                    ColorToken::SURFACE_SELECTED.into()
                                                } else if super::find::is_match(matches, index) {
                                                    ColorToken::SURFACE_HOVER.into()
                                                } else {
                                                    Color::TRANSPARENT.into()
                                                }
                                            })
                                        }
                                    };
                                    let reveal = {
                                        let matches = matches.clone();
                                        let current = current.clone();
                                        move || {
                                            matches.with(|matches| {
                                                super::find::is_current(
                                                    matches,
                                                    current.get(),
                                                    index,
                                                )
                                                .then_some(smudge::core::geometry::Rect::new(
                                                    0.0, 0.0, 1.0, 1.0,
                                                ))
                                            })
                                        }
                                    };
                                    if let Some(detail_row) = detail::row_for_item(
                                        &store,
                                        &rows_signal,
                                        &lines_signal,
                                        &detail,
                                        index,
                                    ) {
                                        return panel()
                                            .width(pct(100.0))
                                            .reveal(reveal)
                                            .background(tint)
                                            .child(detail_row)
                                            .into_any();
                                    }
                                    let data = store.borrow();
                                    let media = media_entries(&data, index);
                                    let media_only = is_media_item(&data, index);
                                    let session = data.active_session();
                                    let times =
                                        session.and_then(|session| data.timings(&session.id));
                                    let mut body = column().grow(1.0).gap(Size {
                                        width: 0.0,
                                        height: 6.0,
                                    });
                                    if !media_only {
                                        if let Some(session) =
                                            session.filter(|session| index < session.items.len())
                                        {
                                            body = body.child(row_body(
                                                session,
                                                &item,
                                                times,
                                                index,
                                                Some(&actions),
                                                &actions.fold,
                                            ));
                                        } else {
                                            body = body.child(match item {
                                                TranscriptRow::Plain(text) => panel()
                                                    .width(pct(100.0))
                                                    .column()
                                                    .child(label(text))
                                                    .into_any(),
                                                TranscriptRow::Markdown(source) => panel()
                                                    .width(pct(100.0))
                                                    .column()
                                                    .child(markdown_blocks(
                                                        &source,
                                                        markdown_options(),
                                                    ))
                                                    .into_any(),
                                            });
                                        }
                                    }
                                    for (mime, data) in media {
                                        body = body.child(media_view(mime, data));
                                    }
                                    // Detail rows carry their own rail; a plain row
                                    // gets one here so the vim cursor marks it too.
                                    let cursor = detail.cursor.clone();
                                    let marked = row()
                                        .width(pct(100.0))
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
                                    panel()
                                        .width(pct(100.0))
                                        .reveal(reveal)
                                        .background(tint)
                                        .child(marked)
                                        .into_any()
                                }
                            },
                        )
                        .column()
                        .gap(Size {
                            width: 0.0,
                            height: 6.0,
                        }),
                    )
                    .offset(offset)
                    .follow_end(following)
                    .grow(1.0)
                    .min_height(px(0.0))
                })
                .child(label(move || {
                    let lines = stream_lines.get();
                    lines.last().cloned().unwrap_or_default()
                })),
        )
}

/// Exact item comparison avoids serializing the entire transcript for a key.
/// In the headless probe, formatting a 2 MiB media row on each text update
/// added tens of milliseconds to reconciliation in a debug build.
#[derive(Default)]
struct RowVersions {
    session: Option<String>,
    items: Vec<(RowShape, u64)>,
    next: u64,
}

impl RowVersions {
    fn follow(&mut self, session: Option<&Session>) {
        let id = session.map(|session| session.id.as_str());
        if self.session.as_deref() != id {
            self.session = id.map(str::to_owned);
            self.items.clear();
        }
        self.items
            .truncate(session.map_or(0, |session| session.items.len()));
    }

    fn key(
        &mut self,
        session: &Session,
        index: usize,
        row: &TranscriptRow,
        times: Option<&SessionTimes>,
    ) -> u64 {
        let Some(item) = session.items.get(index) else {
            return 0;
        };
        let thinking = match item {
            TranscriptItem::Thinking { took_ms, .. } => {
                Some(ThinkingStatus::of(session, index, *took_ms, times))
            }
            _ => None,
        };
        if let Some((shown, key)) = self.items.get(index)
            && shown.matches(row, item, thinking)
        {
            return *key;
        }
        self.next += 1;
        let shape = match (row, thinking) {
            (_, Some(status)) => RowShape::Thinking(status),
            (TranscriptRow::Markdown(source), _) => RowShape::Markdown(Rc::clone(source)),
            (TranscriptRow::Plain(_), _) => RowShape::Item(Box::new(item.clone())),
        };
        let entry = (shape, self.next);
        if let Some(slot) = self.items.get_mut(index) {
            *slot = entry;
        } else {
            self.items.push(entry);
        }
        self.next
    }
}

/// A plain row captures its item at mount; a Markdown row follows its source.
enum RowShape {
    Item(Box<TranscriptItem>),
    Markdown(Rc<MarkdownSource>),
    Thinking(ThinkingStatus),
}

impl RowShape {
    fn matches(
        &self,
        row: &TranscriptRow,
        item: &TranscriptItem,
        thinking: Option<ThinkingStatus>,
    ) -> bool {
        match (self, row) {
            (Self::Thinking(shown), _) => Some(*shown) == thinking,
            (Self::Markdown(shown), TranscriptRow::Markdown(next)) => Rc::ptr_eq(shown, next),
            (Self::Item(shown), TranscriptRow::Plain(_)) => shown.as_ref() == item,
            _ => false,
        }
    }
}

/// The handles a user turn's action strip edits, forks and rewinds through.
struct UserActions {
    store: Rc<StoreCell>,
    composer: RwSignal<smudge::text::TextDocument>,
    rewind_open: RwSignal<bool>,
    rewind_index: RwSignal<usize>,
    /// The rows' fold state, shared with the detail rows.
    fold: RwSignal<detail::FoldState>,
}

/// The body of one transcript item, in the shape its kind calls for.
///
/// A user turn is a right-aligned bubble, a tool call a compact card with
/// its metadata chips, a thought a muted block, and a turn end the small
/// timestamp footer the store timed. Assistant text keeps the markdown
/// view. A media item draws nothing here because its pixels follow.
fn row_body(
    session: &Session,
    row: &TranscriptRow,
    times: Option<&SessionTimes>,
    index: usize,
    actions: Option<&UserActions>,
    fold: &RwSignal<detail::FoldState>,
) -> AnyElement {
    match &session.items[index] {
        TranscriptItem::User { content, steered } => {
            let text = user_bubble_text(content);
            let mut body = column()
                .width(pct(100.0))
                .child(user_bubble(text.clone(), *steered));
            if let Some(actions) = actions {
                body = body.child(user_action_strip(&text, index, actions));
            }
            body.child(panel().height(px(24.0))).into_any()
        }
        TranscriptItem::Assistant { .. } => match row {
            TranscriptRow::Markdown(source) => panel()
                .width(pct(100.0))
                .column()
                .child(markdown_blocks(source, markdown_options()))
                .into_any(),
            TranscriptRow::Plain(text) => panel()
                .width(pct(100.0))
                .column()
                .child(label(text.clone()))
                .into_any(),
        },
        TranscriptItem::Thinking { took_ms, .. } => {
            thinking_row(ThinkingStatus::of(session, index, *took_ms, times))
        }
        TranscriptItem::ToolCall(call) => {
            tool_card(call, times.and_then(|times| times.tool(index)), index, fold)
        }
        TranscriptItem::TurnEnd {
            reason,
            at,
            took_ms,
        } => {
            // A tool-call boundary is not the end of the user's turn, so it
            // shows nothing. The run end carries the timestamp footer.
            if *reason == Some(TurnReason::ToolCalls) {
                return column().into_any();
            }
            let end = times.and_then(|times| times.run_end(index));
            let (at, took) = match end {
                Some(end) => (Some(end.at), Some(end.took)),
                None => (*at, took_ms.map(Duration::from_millis)),
            };
            match turn_footer_label(at, took) {
                Some(text) => label(text)
                    .text_size(11.0)
                    .text_color(ColorToken::TEXT_MUTED)
                    .into_any(),
                None => column().into_any(),
            }
        }
        TranscriptItem::Notice { tone, text } => notice_row(*tone, text),
        TranscriptItem::Compaction {
            kept,
            before,
            after,
            summarized,
            ..
        } => compaction_row(*kept, *before, *after, *summarized),
        TranscriptItem::Decision {
            subject,
            label,
            allowed,
            feedback,
        } => decision_row(subject, label, *allowed, feedback.as_deref()),
        TranscriptItem::Media { .. } => column().into_any(),
        TranscriptItem::Plan { .. } => match row {
            TranscriptRow::Markdown(source) => panel()
                .child(markdown_blocks(source, markdown_options()))
                .into_any(),
            TranscriptRow::Plain(text) => label(text.clone()).into_any(),
        },
    }
}

/// The text of a user turn: its text blocks, one per line.
#[must_use]
pub fn user_bubble_text(content: &[ContentBlock]) -> String {
    content
        .iter()
        .filter_map(ContentBlock::as_text)
        .collect::<Vec<_>>()
        .join("\n")
}

/// The tint behind a user bubble.
pub const USER_BUBBLE_BACKGROUND: ColorToken = super::kage_palette::KAGE_BUBBLE;

/// The side a user bubble sits on.
#[must_use]
pub fn user_bubble_align() -> Align {
    Align::End
}

/// A user turn as a right-aligned rounded bubble on a tint.
fn user_bubble(text: String, steered: bool) -> AnyElement {
    let mut bubble = panel()
        .max_width(pct(85.0))
        .padding_xy(Size {
            width: 14.0,
            height: 9.0,
        })
        .background(if steered {
            ColorToken::SURFACE
        } else {
            USER_BUBBLE_BACKGROUND
        })
        .corner_radius(12.0)
        .child(label(text).text_color(ColorToken::TEXT));
    if steered {
        bubble = bubble.border(1.0).border_color(ColorToken::BORDER);
    }
    row()
        .width(pct(100.0))
        .justify_content(Justify::End)
        .child(bubble)
        .into_any()
}

/// The labels of the user message action strip, in the order they draw.
#[must_use]
pub fn user_action_labels() -> Vec<&'static str> {
    vec!["Copy", "Edit", "Fork", "Rewind"]
}

/// One small action button in a user row's strip.
fn action_button(label_text: &'static str, on_press: impl Fn() + 'static) -> Element<Panel> {
    panel()
        .height(px(18.0))
        .padding_xy(Size {
            width: 6.0,
            height: 0.0,
        })
        .background(ColorToken::SURFACE_HOVER)
        .corner_radius(5.0)
        .focusable()
        .accessible_label(label_text)
        .child(
            label(label_text)
                .text_size(10.0)
                .text_color(ColorToken::TEXT_MUTED),
        )
        .cursor(Cursor::Pointer)
        .on_press(on_press)
}

/// The hover strip under a user bubble: Copy, Edit, Fork and Rewind.
///
/// The buttons are small text chips, shown while the pointer rests on the
/// bubble so a long conversation keeps its quiet look. Copy reaches smudge's
/// app clipboard through `clipboard::with`, which is a no-op when no app owns
/// the running code, so the button is honest on a headless frame too.
fn user_action_strip(text: &str, index: usize, actions: &UserActions) -> AnyElement {
    let hovered = RwSignal::new(false);
    let copy_text = text.to_owned();
    let edit_text = text.to_owned();
    let edit_composer = actions.composer.clone();
    let fork_store = Rc::clone(&actions.store);
    let rewind_set_index = actions.rewind_index.clone();
    let rewind_set_open = actions.rewind_open.clone();

    row()
        .width(pct(100.0))
        .height(px(18.0))
        .justify_content(Justify::End)
        .gap(Size {
            width: 4.0,
            height: 0.0,
        })
        .on_hover({
            let flag = hovered.clone();
            move |over| flag.set(over)
        })
        .child(show(
            move || hovered.get(),
            move || {
                let value = copy_text.clone();
                let copy = action_button("Copy", move || {
                    let value = value.clone();
                    smudge::core::clipboard::with(move |clipboard| clipboard.set(value));
                });
                let value = edit_text.clone();
                let edit_composer = edit_composer.clone();
                let edit = action_button("Edit", move || {
                    edit_composer.set(smudge::text::TextDocument::from(value.as_str()));
                });
                let fork_store = Rc::clone(&fork_store);
                let fork = action_button("Fork", move || {
                    fork_store.borrow_mut().fork(Some(index));
                });
                let rewind_set_index = rewind_set_index.clone();
                let rewind_set_open = rewind_set_open.clone();
                let rewind = action_button("Rewind", move || {
                    rewind_set_index.set(index);
                    rewind_set_open.set(true);
                });
                row()
                    .child(copy)
                    .child(edit)
                    .child(fork)
                    .child(rewind)
                    .into_any()
            },
        ))
        .into_any()
}

/// The title a tool card shows: the verb and the thing it acted on.
#[must_use]
pub fn tool_card_title(call: &ToolCallItem) -> String {
    let (verb, target) = tool_title_parts(call);
    if target.is_empty() {
        verb
    } else {
        format!("{verb} {target}")
    }
}

/// The verb and target of a tool row, so the verb can use the paragraph's
/// regular weight and the target a muted color, as the egui shell does.
#[must_use]
pub fn tool_title_parts(call: &ToolCallItem) -> (String, String) {
    let title = call.title.trim();
    let target = tool_target(call);
    let verb = match title {
        "read" => "Read",
        "edit" => "Edited",
        "write" => "Wrote",
        "shell" => "Ran",
        "grep" | "find" => "Searched",
        "ls" => "Listed",
        "web_search" => return ("Searched the web".to_owned(), String::new()),
        "web_fetch" => "Fetched",
        "todo_list" => return ("Updated todos".to_owned(), String::new()),
        "ask_user_question" => return ("Asked a question".to_owned(), String::new()),
        "" => return ("Tool call".to_owned(), String::new()),
        other => return (capitalize(other), target),
    };
    (verb.to_owned(), target)
}

/// The tool row's title: a regular-weight verb followed by a muted target.
fn tool_title_view(call: &ToolCallItem) -> Element<smudge::text::RichText> {
    use smudge::text::{Span, SpanStyle};
    use std::rc::Rc;

    let (verb, target) = tool_title_parts(call);
    let mut spans = vec![Span::new(verb, SpanStyle::default())];
    if !target.is_empty() {
        spans.push(Span::new(
            format!(" {target}"),
            SpanStyle {
                color: Some(ColorToken::TEXT_MUTED.into()),
                ..SpanStyle::default()
            },
        ));
    }
    rich_text(Rc::from(spans.into_boxed_slice()))
}

/// The one-line subtitle under a tool card's title, when the call has one.
#[must_use]
pub fn tool_card_subtitle(call: &ToolCallItem) -> String {
    if matches!(call.title.as_str(), "read" | "edit" | "write" | "todo_list") {
        return String::new();
    }
    if let Some(input) = call.input.as_ref() {
        if let Some(description) = input.get("description").and_then(Value::as_str) {
            return truncate(description, 80);
        }
        if call.title == "shell"
            && let Some(command) = input.get("command").and_then(Value::as_str)
        {
            return truncate(command, 80);
        }
    }
    let text = call.text();
    let first = text
        .lines()
        .map(str::trim)
        .find(|line| !line.is_empty())
        .unwrap_or_default();
    truncate(first, 80)
}

/// The metadata chips a tool card carries: line counts, todo progress and
/// the measured duration.
#[must_use]
pub fn meta_chips(call: &ToolCallItem, took: Option<Duration>) -> Vec<String> {
    let mut chips = Vec::new();
    if call.title == "todo_list" {
        if let Some(todos) = todos_of_call(call) {
            let done = todos
                .iter()
                .filter(|todo| todo.state == TodoState::Done)
                .count();
            chips.push(format!("{done}/{}", todos.len()));
        }
    } else if call.title == "read"
        && let Some(lines) = call_line_count(call)
    {
        chips.push(format!("{lines} line{}", if lines == 1 { "" } else { "s" }));
    }
    let took = took.or_else(|| call.took_ms.map(Duration::from_millis));
    if let Some(took) = took {
        chips.push(crate::clock::span(took));
    }
    chips
}

/// The sentence a thinking row leads with.
///
/// A finished thought reads as a whole second even when the measured span
/// was shorter, the way the reference client rounds it up. A live thought
/// with no measurement still reads as `Thinking`.
#[must_use]
pub fn thinking_label(took: Option<Duration>) -> String {
    match took {
        Some(took) => format!(
            "Thought for {}",
            crate::clock::duration(took.as_secs().max(1) as i64)
        ),
        None => "Thinking".to_owned(),
    }
}

/// The footer under a finished turn: the wall clock and how long it ran.
#[must_use]
pub fn turn_footer_label(at: Option<i64>, took: Option<Duration>) -> Option<String> {
    let took = took?;
    let duration = crate::clock::span(took);
    Some(match at {
        Some(at) => format!("{} \u{b7} {}", crate::clock::time_of_day(at), duration),
        None => duration,
    })
}

/// A 14px Lucide icon tinted with a theme token, held in a fixed box.
fn tool_icon(name: &'static str, tint: ColorToken) -> impl IntoElement {
    let source: Rc<RefCell<Option<smudge::image::ImageSource>>> = Rc::new(RefCell::new(None));
    let make = {
        let source = Rc::clone(&source);
        move || {
            let mut slot = source.borrow_mut();
            let image_source = slot.get_or_insert_with(|| brand::icon_image(name)).clone();
            image(move || image_source.image()).tint(tint)
        }
    };
    row()
        .width(px(14.0))
        .height(px(14.0))
        .align_items(Align::Center)
        .justify_content(Justify::Center)
        .child(make())
}

/// The Lucide asset that stands for one tool call.
#[must_use]
pub fn tool_icon_name(title: &str) -> &'static str {
    match title {
        "read" => "file-text",
        "edit" | "write" => "square-pen",
        "shell" => "square-terminal",
        "grep" | "find" => "search",
        "ls" => "folder",
        "web_search" | "web_fetch" => "globe",
        "todo_list" => "list-todo",
        "agent" | "swarm" => "waypoints",
        _ => "circle",
    }
}

/// The shell output lines shown before the rest folds behind a footer.
pub const SHELL_TAIL: usize = 40;
/// The tallest an expanded output box grows before it scrolls.
pub const OUTPUT_MAX_H: f32 = 320.0;

/// A tool call as a plain row: a small icon, the title and its metadata
/// chips at the right. No card border; the surface appears only on hover,
/// as in the egui baseline.
///
/// A call with output text expands to a scrollable output box under the
/// head, its state kept in the transcript's fold set by row index so a
/// streaming rebuild does not close it. A shell call keeps only its tail
/// visible until the earlier-lines footer is pressed, as in the egui shell.
fn tool_card(
    call: &ToolCallItem,
    took: Option<Duration>,
    index: usize,
    fold: &RwSignal<detail::FoldState>,
) -> AnyElement {
    let subtitle = tool_card_subtitle(call);
    let output = call.text();
    let expandable = !output.is_empty();
    let open = {
        let fold = fold.clone();
        move || fold.get().is_open(index)
    };
    let toggle = {
        let fold = fold.clone();
        move || fold.update(|state| state.toggle(index))
    };
    let mut head = row()
        .width(pct(100.0))
        .gap(Size {
            width: 8.0,
            height: 0.0,
        })
        .align_items(Align::Center)
        .child(tool_icon(
            tool_icon_name(&call.title),
            ColorToken::TEXT_MUTED,
        ))
        .child(tool_title_view(call));
    if !subtitle.is_empty() {
        head = head.child(label(subtitle).text_color(ColorToken::TEXT_MUTED));
    }
    let chips = meta_chips(call, took);
    if !chips.is_empty() {
        head = head.child(spacer().grow(1.0));
    }
    for chip in chips {
        head = head.child(chip_label(chip));
    }
    if expandable {
        head = head
            .focusable()
            .accessible_label(format!("{} output", call.title))
            .cursor(Cursor::Pointer)
            .on_press(toggle.clone());
    }
    let mut body = column()
        .width(pct(100.0))
        .gap(Size {
            width: 0.0,
            height: 4.0,
        })
        .child(head.into_any());
    if expandable {
        let full = RwSignal::new(false);
        let all = output.clone();
        let shown = {
            let full = full.clone();
            let all = all.clone();
            move || {
                if full.get() || !all.lines().count().gt(&SHELL_TAIL) {
                    all.clone()
                } else {
                    let lines: Vec<&str> = all.lines().collect();
                    lines[lines.len() - SHELL_TAIL..].join("\n")
                }
            }
        };
        let hidden: Rc<dyn Fn() -> Option<usize>> = {
            let all = all.clone();
            let full = full.clone();
            Rc::new(move || {
                if full.get() {
                    return None;
                }
                let hidden = all.lines().count().saturating_sub(SHELL_TAIL);
                (hidden > 0).then_some(hidden)
            })
        };
        let expand_more = full.clone();
        body = body.child(show(
            {
                let open = open.clone();
                move || open()
            },
            move || {
                let expand_more = expand_more.clone();
                let hidden = hidden.clone();
                column()
                    .width(pct(100.0))
                    .gap(Size {
                        width: 0.0,
                        height: 2.0,
                    })
                    .child(
                        panel()
                            .width(pct(100.0))
                            .padding(px(8.0))
                            .background(ColorToken::SURFACE_HOVER)
                            .corner_radius(6.0)
                            .child(scroll(label(shown.clone())).max_height(px(OUTPUT_MAX_H))),
                    )
                    .child(show(
                        {
                            let hidden = Rc::clone(&hidden);
                            move || hidden().is_some()
                        },
                        {
                            let hidden = Rc::clone(&hidden);
                            move || {
                                let expand_more = expand_more.clone();
                                let hidden = Rc::clone(&hidden);
                                let caption = Rc::clone(&hidden);
                                button(move || {
                                    format!("{} earlier lines", caption().unwrap_or_default())
                                })
                                .cursor(Cursor::Pointer)
                                .on_press(move || expand_more.set(true))
                            }
                        },
                    ))
            },
        ));
    }
    body.into_any()
}

/// One rounded metadata chip on a tool row.
fn chip_label(text: String) -> Element<Panel> {
    panel()
        .padding_xy(Size {
            width: 6.0,
            height: 1.0,
        })
        .background(ColorToken::SURFACE_HOVER)
        .corner_radius(9.0)
        .child(
            label(text)
                .text_size(11.0)
                .text_color(ColorToken::TEXT_MUTED),
        )
}

/// Only the tail thought of a running session is live.
#[derive(Clone, Copy, PartialEq, Eq)]
enum ThinkingStatus {
    Live,
    Done(Duration),
}

impl ThinkingStatus {
    fn of(
        session: &Session,
        index: usize,
        took_ms: Option<u64>,
        times: Option<&SessionTimes>,
    ) -> Self {
        if session.running && index + 1 == session.items.len() {
            Self::Live
        } else {
            Self::Done(thinking_duration(took_ms, times, index))
        }
    }
}

/// A thought as a single muted line with its icon and measured duration.
fn thinking_row(status: ThinkingStatus) -> AnyElement {
    let (icon, caption) = match status {
        ThinkingStatus::Live => (brand::working_mark(14.0).into_any(), thinking_label(None)),
        ThinkingStatus::Done(took) => (
            tool_icon("lightbulb", ColorToken::TEXT_MUTED).into_any(),
            thinking_label(Some(took)),
        ),
    };
    row()
        .gap(Size {
            width: 6.0,
            height: 0.0,
        })
        .align_items(Align::Center)
        .child(icon)
        .child(
            label(caption)
                .text_color(ColorToken::TEXT_MUTED)
                .text_size(12.0),
        )
        .into_any()
}

/// A notice in the tone it was sent with.
fn notice_row(tone: NoticeTone, text: &str) -> AnyElement {
    let color = match tone {
        NoticeTone::Info => ColorToken::INFO,
        NoticeTone::Warn => ColorToken::WARNING,
        NoticeTone::Error => ColorToken::ERROR,
        NoticeTone::Success => ColorToken::SUCCESS,
    };
    label(text.to_owned()).text_color(color).into_any()
}

/// A compaction as a readable summary instead of its debug form.
fn compaction_row(
    kept: u64,
    before: Option<u64>,
    after: Option<u64>,
    summarized: Option<u64>,
) -> AnyElement {
    let mut text = format!("Compacted older turns, kept {kept}");
    if let Some(summarized) = summarized {
        text.push_str(&format!(", summarized {summarized}"));
    }
    if let (Some(before), Some(after)) = (before, after) {
        text.push_str(&format!(" ({before} to {after} tokens)"));
    }
    label(text).text_color(ColorToken::TEXT_MUTED).into_any()
}

/// An answered permission ask as a readable line.
fn decision_row(subject: &str, chosen: &str, allowed: bool, feedback: Option<&str>) -> AnyElement {
    let glyph = if allowed { "\u{2713}" } else { "\u{2715}" };
    let mut text = format!("{glyph} {subject}: {chosen}");
    if let Some(feedback) = feedback.filter(|feedback| !feedback.trim().is_empty()) {
        text.push_str(&format!(" ({feedback})"));
    }
    label(text).text_color(ColorToken::TEXT_MUTED).into_any()
}

/// The glyph a tool card leads with.
#[must_use]
pub fn tool_glyph(title: &str) -> &'static str {
    match title {
        "read" => "\u{25a4}",
        "edit" => "\u{270e}",
        "write" => "\u{270d}",
        "shell" => "\u{203a}",
        "grep" | "find" => "\u{2315}",
        "ls" => "\u{2630}",
        "web_search" | "web_fetch" => "\u{25ce}",
        "todo_list" => "\u{2611}",
        "agent" | "swarm" => "\u{2726}",
        _ => "\u{2022}",
    }
}

/// The duration of the thinking item at `index`, from the item or the store.
///
/// A finished thought with neither a recorded duration nor a measured span
/// still reads as a second, so a replay that streams no clock metadata shows
/// the same label as a live run the reference client rounded up.
fn thinking_duration(
    recorded: Option<u64>,
    times: Option<&SessionTimes>,
    index: usize,
) -> Duration {
    recorded
        .map(Duration::from_millis)
        .or_else(|| times.and_then(|times| times.thinking(index)))
        .unwrap_or(Duration::from_secs(1))
}

/// The number of lines a tool call carries, when its content has text.
fn call_line_count(call: &ToolCallItem) -> Option<usize> {
    let mut count = None;
    for content in &call.content {
        match content {
            ToolCallContent::Diff(diff) => {
                let lines = diff.new_text.lines().count();
                if lines > 0 {
                    count = Some(lines);
                }
            }
            ToolCallContent::Content(chunk) => {
                if let ContentBlock::Text(text) = &chunk.content {
                    let lines = text.text.lines().count();
                    if lines > 0 {
                        count = Some(lines);
                    }
                }
            }
            _ => {}
        }
    }
    count
}

/// The target a tool card title names.
fn tool_target(call: &ToolCallItem) -> String {
    let input = call.input.as_ref();
    let field = |key: &str| {
        input
            .and_then(|value| value.get(key))
            .and_then(Value::as_str)
    };
    if let Some(path) = field("path")
        .or_else(|| field("file_path"))
        .or_else(|| field("filename"))
    {
        return basename(path);
    }
    if let Some(pattern) = field("pattern").or_else(|| field("query")) {
        return truncate(pattern, 48);
    }
    if let Some(url) = field("url") {
        return truncate(url, 48);
    }
    if let Some(command) = field("command") {
        return truncate(command, 48);
    }
    if let Some(description) = field("description") {
        return truncate(description, 48);
    }
    if let Some(path) = call
        .locations
        .as_ref()
        .and_then(|locations| locations.first())
        .map(|location| location.path.as_str())
    {
        return basename(path);
    }
    String::new()
}

/// The last component of a path, keeping a bare name whole.
fn basename(path: &str) -> String {
    path.rsplit(['/', '\\'])
        .find(|part| !part.is_empty())
        .unwrap_or(path)
        .to_owned()
}

/// `text` with its first letter capitalized.
fn capitalize(text: &str) -> String {
    let mut chars = text.chars();
    match chars.next() {
        Some(first) => first.to_uppercase().chain(chars).collect(),
        None => String::new(),
    }
}

/// `text` cut to `max` characters, with an ellipsis when it was longer.
fn truncate(text: &str, max: usize) -> String {
    if text.chars().count() <= max {
        return text.to_owned();
    }
    let kept: String = text.chars().take(max.saturating_sub(3)).collect();
    format!("{kept}...")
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
fn media_view(mime: &str, data: &str) -> impl IntoElement {
    if !mime.starts_with("image/") {
        return column()
            .child(label(format!("audio clip ({mime})")).text_color(ColorToken::TEXT_MUTED));
    }
    match images::source_for_base64(data) {
        Ok(source) => media_element(mime, source),
        Err(error) => {
            crate::warn(&format!(
                "transcript {mime} could not be decoded from base64: {error}"
            ));
            column().child(
                label(format!("{mime}: invalid base64 data")).text_color(ColorToken::TEXT_MUTED),
            )
        }
    }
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

/// The transcript of subagent `id`, pinned in the workbench.
///
/// The same row bodies as the main transcript, without the user action
/// strip: fork and rewind act on the active session, not on a child. A
/// child the store holds no items for draws its waiting line.
#[must_use]
pub fn pinned_agent_view(
    store: &Rc<StoreCell>,
    shown: &RwSignal<Vec<TranscriptRow>>,
    id: &str,
) -> AnyElement {
    let shown = shown.clone();
    let fold = RwSignal::new(detail::FoldState::default());
    let mut list = column().width(pct(100.0)).gap(Size {
        width: 0.0,
        height: 6.0,
    });
    shown.with(|_| ());
    let data = store.borrow();
    let Some(session) = data.state().session(id) else {
        return label("Loading the agent's transcript\u{2026}")
            .text_color(ColorToken::TEXT_MUTED)
            .into_any();
    };
    let times = data.timings(&session.id);
    for (index, item) in session.items.iter().enumerate() {
        let row = match item {
            TranscriptItem::Assistant { text } => {
                // The markdown source wraps the text the same way the
                // bridge does for the active transcript.
                let source = Rc::new(MarkdownSource::new());
                source.push(text);
                source.finish();
                TranscriptRow::Markdown(source)
            }
            TranscriptItem::Plan { .. } => TranscriptRow::Plain(String::new()),
            TranscriptItem::Thinking { text, .. } => TranscriptRow::Plain(text.clone()),
            TranscriptItem::User { content, .. } => TranscriptRow::Plain(user_bubble_text(content)),
            _ => TranscriptRow::Plain(String::new()),
        };
        list = list.child(row_body(session, &row, times, index, None, &fold));
    }
    scroll(list).grow(1.0).into_any()
}
