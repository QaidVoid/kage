//! The prompt composer below the transcript.

use std::cell::RefCell;
use std::rc::Rc;

use kage_client::{Session, TranscriptItem};
use smudge::core::input::{Handled, Key};
use smudge::image::ImageSource;
use smudge::prelude::*;
use smudge::text::{TextAreaExt, TextDocument, text_area_document};

use super::brand;
use super::bridge::AppState;
use super::detail::{TodoState, todos_of_call, todos_of_plan};
use crate::store::Store;

/// The text the composer shows while it is empty.
pub const COMPOSER_PLACEHOLDER: &str = "Ask kage anything, @ to mention, / for commands";

/// The key hints under the composer.
pub const COMPOSER_HINT: &str = "Enter send  Shift+Enter newline";

/// The composer column's maximum width, matching the egui crop's ~768px.
pub const COMPOSER_MAX_WIDTH: f32 = 768.0;

/// The low-opacity accent border around the input box.
pub const COMPOSER_BORDER: Color = Color::rgba(242, 166, 90, 110);

/// A 14px Lucide icon tinted with a theme token, held in a fixed box.
fn icon(name: &'static str, tint: ColorToken) -> impl IntoElement {
    let source: Rc<RefCell<Option<ImageSource>>> = Rc::new(RefCell::new(None));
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

/// Builds the composer: a progress chip, the bordered prompt box with its
/// toolbar, and the key hint strip. The column is centered in the chat pane
/// and never wider than [`COMPOSER_MAX_WIDTH`].
#[must_use]
pub fn composer(state: &AppState) -> impl IntoElement {
    let text = state.composer_text.clone();
    let lines = state.transcript_lines.clone();
    let rows = state.transcript_rows.clone();
    let store = Rc::clone(&state.store);

    let send = Rc::new({
        let text = text.clone();
        let lines = lines.clone();
        let rows = rows.clone();
        let store = Rc::clone(&store);
        move || {
            let prompt = text.get().to_string();
            if prompt.trim().is_empty() {
                return;
            }
            {
                let mut store = store.borrow_mut();
                store.prompt(&prompt);
                lines.set(super::bridge::transcript_lines_from_store(&store));
                rows.set(super::bridge::transcript_rows_from_store(&store));
            }
            text.set(TextDocument::default());
        }
    });

    let input_send = Rc::clone(&send);
    let input = text_area_document(text.clone())
        .focus_target(&state.composer_focus)
        .placeholder(COMPOSER_PLACEHOLDER)
        .min_lines(1)
        .on_key_first(move |event| {
            if event.pressed
                && event.key == Key::Enter
                && event.modifiers.control
                && !event.modifiers.shift
            {
                input_send();
                return Handled::Yes;
            }
            Handled::No
        });

    // The progress chip reads the newest todo list, or the session plan when
    // it has no todo call.
    let progress_store = Rc::clone(&store);
    let progress_rows = rows.clone();
    let progress_text = move || {
        let _ = progress_rows.get();
        let data = progress_store.borrow();
        let session = data.active_session()?;
        let (done, total) = todos_from_session(session).unwrap_or((0, 0));
        progress_chip_text(done, total, session.running)
    };
    let progress_when = progress_text.clone();

    let mode_store = Rc::clone(&store);
    let mode_rows = rows.clone();
    let dropdown_text = move || {
        let _ = mode_rows.get();
        mode_display(&mode_store.borrow())
    };
    let name_store = Rc::clone(&store);
    let name_rows = rows.clone();
    let model_name_text = move || {
        let _ = name_rows.get();
        let name = model_display(&name_store.borrow());
        model_name_label(name.as_deref())
    };

    let cost_store = Rc::clone(&store);
    let cost_rows = rows.clone();
    let cost_text = move || {
        let _ = cost_rows.get();
        let fill = cost_store
            .borrow()
            .active_session()
            .map_or(0.0, |session| session.usage.fill());
        cost_gauge_label(fill)
    };

    let button_send = Rc::clone(&send);

    column()
        .width(pct(100.0))
        .align_items(Align::Center)
        .gap(Size {
            width: 0.0,
            height: 6.0,
        })
        .padding(px(12.0))
        .child(
            column()
                .width(pct(100.0))
                .max_width(px(COMPOSER_MAX_WIDTH))
                .align_items(Align::Start)
                .gap(Size {
                    width: 0.0,
                    height: 6.0,
                })
                .child(show(move || progress_when().is_some(), {
                    let progress_text = progress_text.clone();
                    move || {
                        let progress_text = progress_text.clone();
                        row().child(
                            panel()
                                .row()
                                .gap(Size {
                                    width: 6.0,
                                    height: 0.0,
                                })
                                .align_items(Align::Center)
                                .padding_xy(Size {
                                    width: 10.0,
                                    height: 4.0,
                                })
                                .background(ColorToken::SURFACE)
                                .border(1.0)
                                .border_color(ColorToken::BORDER)
                                .corner_radius(12.0)
                                .child(icon("list-todo", ColorToken::ACCENT))
                                .child(
                                    label(move || progress_text().unwrap_or_default())
                                        .text_size(12.0),
                                ),
                        )
                    }
                }))
                .child(
                    panel()
                        .column()
                        .width(pct(100.0))
                        .gap(Size {
                            width: 0.0,
                            height: 6.0,
                        })
                        .padding(px(10.0))
                        .background(ColorToken::SURFACE)
                        .border(1.0)
                        .border_color(COMPOSER_BORDER)
                        .corner_radius(10.0)
                        .child(input)
                        .child(
                            row()
                                .width(pct(100.0))
                                .gap(Size {
                                    width: 8.0,
                                    height: 0.0,
                                })
                                .align_items(Align::Center)
                                .child(
                                    button("+")
                                        .size(Size {
                                            width: 28.0,
                                            height: 28.0,
                                        })
                                        .corner_radius(14.0)
                                        .accessible_label("Attach"),
                                )
                                .child(
                                    row()
                                        .gap(Size {
                                            width: 4.0,
                                            height: 0.0,
                                        })
                                        .align_items(Align::Center)
                                        .child(icon("shield-check", ColorToken::ACCENT))
                                        .child(
                                            button(move || dropdown_text())
                                                .corner_radius(8.0)
                                                .accessible_label("Model"),
                                        )
                                        .child(icon("chevron-down", ColorToken::TEXT_MUTED)),
                                )
                                .child(spacer().grow(1.0))
                                .child(
                                    row()
                                        .gap(Size {
                                            width: 4.0,
                                            height: 0.0,
                                        })
                                        .align_items(Align::Center)
                                        .child(icon("circle", ColorToken::TEXT_MUTED))
                                        .child(
                                            label(move || cost_text())
                                                .text_size(12.0)
                                                .text_color(ColorToken::TEXT_MUTED),
                                        ),
                                )
                                .child(
                                    label(move || model_name_text())
                                        .text_size(12.0)
                                        .text_color(ColorToken::TEXT_MUTED),
                                )
                                // A muted circular arrow, not the bright primary button.
                                .child(
                                    button("")
                                        .size(Size {
                                            width: 28.0,
                                            height: 28.0,
                                        })
                                        .corner_radius(14.0)
                                        .child(icon("arrow-up", ColorToken::TEXT_MUTED))
                                        .accessible_label("Send")
                                        .on_press(move || button_send()),
                                ),
                        ),
                )
                .child(
                    label(COMPOSER_HINT)
                        .text_size(11.0)
                        .text_color(ColorToken::TEXT_MUTED),
                ),
        )
}

/// The text of the progress chip, or none when the session has nothing to
/// report.
#[must_use]
pub fn progress_chip_text(done: usize, total: usize, running: bool) -> Option<String> {
    if total > 0 {
        Some(format!("Progress {done}/{total}"))
    } else if running {
        Some("Progress running".to_owned())
    } else {
        None
    }
}

/// The word the left toolbar pill shows: the active permission mode.
#[must_use]
pub fn mode_dropdown_label(current: Option<&str>) -> String {
    current
        .map(str::trim)
        .filter(|name| !name.is_empty())
        .unwrap_or("Default")
        .to_owned()
}

/// The active permission mode's display name from the store.
fn mode_display(store: &Store) -> String {
    let Some(option) = store.composer_option("mode") else {
        return mode_dropdown_label(None);
    };
    let active = option
        .options
        .iter()
        .find(|choice| choice.value == option.current_value)
        .map_or_else(
            || option.current_value.clone(),
            |choice| choice.name.clone(),
        );
    mode_dropdown_label(Some(&active))
}

/// The model name beside the gauge, empty when the store names none.
#[must_use]
pub fn model_name_label(current: Option<&str>) -> String {
    current
        .map(str::trim)
        .filter(|name| !name.is_empty())
        .unwrap_or_default()
        .to_owned()
}

/// The context gauge's percentage, clamped to its window.
#[must_use]
pub fn cost_gauge_label(fill: f64) -> String {
    let fill = if fill.is_nan() {
        0.0
    } else {
        fill.clamp(0.0, 1.0)
    };
    format!("{:.0}%", fill * 100.0)
}

/// The display name of the model option the composer holds.
fn model_display(store: &Store) -> Option<String> {
    let option = store.composer_option("model")?;
    let name = option
        .options
        .iter()
        .find(|choice| choice.value == option.current_value)
        .map_or_else(
            || option.current_value.clone(),
            |choice| choice.name.clone(),
        );
    let name = name.trim().to_owned();
    (!name.is_empty()).then_some(name)
}

/// The newest todo progress of `session`.
fn todos_from_session(session: &Session) -> Option<(usize, usize)> {
    for item in session.items.iter().rev() {
        if let TranscriptItem::ToolCall(call) = item
            && let Some(todos) = todos_of_call(call)
        {
            if todos.is_empty() {
                continue;
            }
            let done = todos
                .iter()
                .filter(|todo| todo.state == TodoState::Done)
                .count();
            return Some((done, todos.len()));
        }
    }
    let todos = todos_of_plan(session.plan.as_deref()?);
    if todos.is_empty() {
        return None;
    }
    let done = todos
        .iter()
        .filter(|todo| todo.state == TodoState::Done)
        .count();
    Some((done, todos.len()))
}

/// The focus destination the vim `i` and `a` keys request.
#[must_use]
pub fn focus_target(state: &AppState) -> smudge::core::element::FocusTarget {
    state.composer_focus.clone()
}
