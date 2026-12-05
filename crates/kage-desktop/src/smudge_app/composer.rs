//! The prompt composer below the transcript.
//!
//! The toolbar is one 32px-tall row: the plus button and the mode pill on
//! the left, the context ring, the model pill and the send circle on the
//! right. Each pill opens a popover from [`super::pickers`].

use std::cell::RefCell;
use std::rc::Rc;

use kage_client::{Session, TranscriptItem};
use smudge::core::element::{Layer, Placement};
use smudge::core::input::{Handled, Key};
use smudge::image::ImageSource;
use smudge::prelude::*;
use smudge::text::{TextAreaExt, TextDocument, text_area_document};

use super::brand;
use super::bridge::AppState;
use super::detail::{TodoState, todos_of_call, todos_of_plan};
use super::pickers::{
    PICKER_MODE, PICKER_MODEL, PICKER_PLUS, PickerState, mode_picker, model_picker, plus_picker,
    toggle_picker,
};

/// The text the composer shows while it is empty.
pub const COMPOSER_PLACEHOLDER: &str = "Ask kage anything, @ to mention, / for commands";

/// The key hints under the composer.
pub const COMPOSER_HINT: &str = "Enter send  Shift+Enter newline";

/// The composer column's maximum width, matching the egui crop's ~768px.
pub const COMPOSER_MAX_WIDTH: f32 = 768.0;

/// The low-opacity accent border around the input box.
pub const COMPOSER_BORDER: Color = Color::rgba(242, 166, 90, 110);

/// The toolbar's height, the send circle's diameter.
pub const SEND_D: f32 = 32.0;
/// The side of the round plus and send buttons.
pub const SQUARE_BTN: f32 = 28.0;
/// The gap between the toolbar's pills.
pub const TOOLBAR_GAP: f32 = 8.0;

/// A Lucide icon tinted with a theme token, held in a fixed square box.
fn icon(name: &'static str, tint: ColorToken, side: f32) -> impl IntoElement {
    let source: Rc<RefCell<Option<ImageSource>>> = Rc::new(RefCell::new(None));
    let make = {
        let source = Rc::clone(&source);
        move || {
            let mut slot = source.borrow_mut();
            let image_source = slot.get_or_insert_with(|| brand::icon_image(name)).clone();
            image(move || image_source.image())
                .tint(tint)
                .width(px(side))
                .height(px(side))
        }
    };
    row()
        .width(px(side))
        .height(px(side))
        .align_items(Align::Center)
        .justify_content(Justify::Center)
        .child(make())
}

/// Creates a local open flag mirrored from the shared picker signal.
///
/// The flag lives on the pill for `overlay_in` to read. The shared
/// `picker_open` signal stays the single source of truth: a `RenderEffect`
/// copies it into the flag, and a press outside writes `false` back to it.
#[must_use]
fn open_signal_for(picker: RwSignal<Option<&'static str>>, name: &'static str) -> RwSignal<bool> {
    let open = RwSignal::new(false);
    let flag = open.clone();
    let mirror = picker.clone();
    let _ = RenderEffect::new(move || flag.set(mirror.get() == Some(name)));
    let write = picker.clone();
    let flag_write = open.clone();
    let _ = RenderEffect::new(move || {
        if !flag_write.get() && write.get() == Some(name) {
            write.set(None);
        }
    });
    open
}

/// A small round pill, centered vertically, with a hairline border.
fn pill(child: impl IntoElement, accessible: &'static str) -> Element<Panel> {
    panel()
        .row()
        .height(px(28.0))
        .gap(Size {
            width: 6.0,
            height: 0.0,
        })
        .align_items(Align::Center)
        .padding_xy(Size {
            width: 8.0,
            height: 0.0,
        })
        .background(ColorToken::SURFACE_HOVER)
        .border(1.0)
        .border_color(ColorToken::BORDER)
        .corner_radius(14.0)
        .accessible_label(accessible)
        .child(child)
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
        .min_lines(2)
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

    // The toolbar's labels read the store on each refresh, like the progress
    // chip, so a permission or model change shows without a rebuild.
    let mode_store = Rc::clone(&store);
    let mode_rows = rows.clone();
    let mode_text = move || {
        let _ = mode_rows.get();
        let data = mode_store.borrow();
        super::pickers::mode_pill_label(
            data.composer_option("mode").as_ref(),
            data.permission_mode().as_deref(),
        )
    };
    let model_store = Rc::clone(&store);
    let model_rows = rows.clone();
    let model_text = move || {
        let _ = model_rows.get();
        let data = model_store.borrow();
        let catalog = data.models();
        super::pickers::model_pill_label(data.composer_option("model").as_ref(), catalog)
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

    let picker = state.picker_open.clone();
    let query = state.picker_query.clone();

    // Each pill toggles its own picker by writing one shared signal, so a
    // second pill switches the menu rather than stacking two of them.
    let plus_state = picker.clone();
    let plus_query = query.clone();
    let plus_toggle = move || {
        let next = toggle_picker(plus_state.get(), PICKER_PLUS);
        plus_state.set(next);
        plus_query.set(String::new());
    };
    let mode_state = picker.clone();
    let mode_query = query.clone();
    let mode_toggle = move || {
        let next = toggle_picker(mode_state.get(), PICKER_MODE);
        mode_state.set(next);
        mode_query.set(String::new());
    };
    let model_state = picker.clone();
    let model_query = query.clone();
    let model_toggle = move || {
        let next = toggle_picker(model_state.get(), PICKER_MODEL);
        model_state.set(next);
        model_query.set(String::new());
    };

    // The picker handles and one local open flag per pill. Each overlay
    // hangs off its own pill, so `Above` and `AboveEnd` anchor the card to
    // the pill rather than to a zero-sized panel at the window's root.
    let handles = PickerState::of(state);

    let plus_open = open_signal_for(picker.clone(), PICKER_PLUS);
    let plus_close = plus_open.clone();
    let plus_handles = handles.clone();
    let plus_view = move || plus_picker(&plus_handles, plus_close.clone()).into_any();

    let mode_open = open_signal_for(picker.clone(), PICKER_MODE);
    let mode_close = mode_open.clone();
    let mode_handles = handles.clone();
    let mode_view = move || mode_picker(&mode_handles, mode_close.clone()).into_any();

    let model_open = open_signal_for(picker.clone(), PICKER_MODEL);
    let model_close = model_open.clone();
    let model_handles = handles.clone();
    let model_view = move || model_picker(&model_handles, model_close.clone()).into_any();

    let button_send = Rc::clone(&send);
    let toolbar = row()
        .width(pct(100.0))
        .height(px(SEND_D))
        .gap(Size {
            width: TOOLBAR_GAP,
            height: 0.0,
        })
        .align_items(Align::Center)
        .child(
            panel()
                .width(px(SQUARE_BTN))
                .height(px(SQUARE_BTN))
                .align_items(Align::Center)
                .justify_content(Justify::Center)
                .background(ColorToken::SURFACE_HOVER)
                .corner_radius(14.0)
                .focusable()
                .accessible_label("Attach")
                .child(icon("plus", ColorToken::TEXT, 16.0))
                .on_press(plus_toggle.clone())
                .overlay_in(Layer::Popup, plus_open, Placement::Above, plus_view),
        )
        .child(
            panel()
                .row()
                .height(px(28.0))
                .gap(Size {
                    width: 6.0,
                    height: 0.0,
                })
                .align_items(Align::Center)
                .padding_xy(Size {
                    width: 8.0,
                    height: 0.0,
                })
                .background(ColorToken::SURFACE_HOVER)
                .border(1.0)
                .border_color(ColorToken::BORDER)
                .corner_radius(14.0)
                .focusable()
                .accessible_label("Permission mode")
                .child(icon("shield-check", ColorToken::ACCENT, 14.0))
                .child(label(mode_text))
                .child(icon("chevron-down", ColorToken::TEXT_MUTED, 12.0))
                .on_press(mode_toggle.clone())
                .overlay_in(Layer::Popup, mode_open, Placement::Above, mode_view),
        )
        .child(spacer().grow(1.0))
        .child(
            panel()
                .row()
                .height(px(28.0))
                .gap(Size {
                    width: 4.0,
                    height: 0.0,
                })
                .align_items(Align::Center)
                .accessible_label("Context")
                .child(icon("circle", ColorToken::ACCENT, 14.0))
                .child(
                    label(cost_text)
                        .text_size(12.0)
                        .text_color(ColorToken::TEXT_MUTED),
                ),
        )
        .child(
            pill(
                row()
                    .gap(Size {
                        width: 4.0,
                        height: 0.0,
                    })
                    .align_items(Align::Center)
                    .child(label(model_text).text_size(12.0))
                    .child(icon("chevron-down", ColorToken::TEXT_MUTED, 12.0)),
                "Model",
            )
            .on_press(model_toggle.clone())
            .focusable()
            .overlay_in(Layer::Popup, model_open, Placement::AboveEnd, model_view),
        )
        .child(
            panel()
                .width(px(SQUARE_BTN))
                .height(px(SQUARE_BTN))
                .align_items(Align::Center)
                .justify_content(Justify::Center)
                .background(ColorToken::SURFACE_HOVER)
                .corner_radius(14.0)
                .focusable()
                .accessible_label("Send")
                .child(icon("arrow-up", ColorToken::TEXT, 14.0))
                .on_press(move || button_send()),
        );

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
                                .child(icon("list-todo", ColorToken::ACCENT, 14.0))
                                .child(
                                    label(move || progress_text().unwrap_or_default())
                                        .text_size(12.0),
                                )
                                .child(
                                    panel()
                                        .width(px(20.0))
                                        .height(px(4.0))
                                        .background(Color::rgb(120, 190, 130))
                                        .corner_radius(2.0),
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
                        .child(toolbar),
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
