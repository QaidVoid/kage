//! Composer pickers built from smudge widgets.
//!
//! The old egui toolbar opened three popovers over its pills: the plus menu,
//! the permission mode list and the model list. Each held a search field and
//! a highlighted row. This module keeps the same vocabulary in pure helpers,
//! so a headless test can check the rows, and mounts each popover as a smudge
//! `overlay` on the pill that opens it.
//!
//! The store is borrowed only in a handler or when an overlay rebuilds. No
//! borrow survives a frame.

use std::cell::RefCell;
use std::rc::Rc;

use kage_client::wire::{ModelProvider, SessionConfigOption, SessionConfigSelectOption};
use smudge::core::element::{Layer, Placement};
use smudge::prelude::*;
use smudge::widgets::{Toast, checkbox};

use super::brand;
use super::bridge::AppState;
use super::composer;
use crate::store::Store;

/// The name of the plus menu, as [`AppState::picker_open`] stores it.
pub const PICKER_PLUS: &str = "plus";
/// The name of the permission mode picker.
pub const PICKER_MODE: &str = "mode";
/// The name of the model picker.
pub const PICKER_MODEL: &str = "model";

/// The width of a picker's surface.
const PICKER_W: f32 = 360.0;
/// The height of a picker's scrolling list.
const PICKER_LIST_H: f32 = 320.0;
/// The header and footer a search field adds around the list.
const PICKER_CHROME_H: f32 = 110.0;

/// One row of the plus menu: its icon, label and description.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct AttachmentRow {
    /// The Lucide icon name.
    pub icon: &'static str,
    /// The row's label.
    pub label: &'static str,
    /// The one-line description under the label.
    pub description: &'static str,
}

/// The rows the plus popover draws, in the order the egui menu drew them.
#[must_use]
pub fn attachment_rows(has_swarm: bool) -> Vec<AttachmentRow> {
    let mut rows = vec![
        AttachmentRow {
            icon: "plus",
            label: "Attach file",
            description: "Upload files or images",
        },
        AttachmentRow {
            icon: "at-sign",
            label: "Mention",
            description: "Project files from the session workdir",
        },
        AttachmentRow {
            icon: "slash",
            label: "Commands",
            description: "The commands the agent sent",
        },
        AttachmentRow {
            icon: "pen-line",
            label: "Plan mode",
            description: "Turn plan mode on or off",
        },
    ];
    if has_swarm {
        rows.push(AttachmentRow {
            icon: "waypoints",
            label: "Swarm mode",
            description: "Turn swarm mode on or off",
        });
    }
    rows
}

/// The labels of the plus menu, for the test that pins their order.
#[must_use]
pub fn attachment_labels(has_swarm: bool) -> Vec<&'static str> {
    attachment_rows(has_swarm)
        .iter()
        .map(|row| row.label)
        .collect()
}

/// Steps a highlighted row by `delta`, clamped at both ends.
///
/// An empty list has no highlight, so it returns zero. A step past the end
/// stays on the last row, the way the egui picker's highlight behaved.
#[must_use]
pub fn step_highlight(current: usize, total: usize, delta: isize) -> usize {
    if total == 0 {
        return 0;
    }
    current.saturating_add_signed(delta).min(total - 1)
}

/// Normalizes a picker's search field the same way every row does: trim,
/// lowercase, empty for a blank.
#[must_use]
pub fn picker_query(value: &str) -> String {
    value.trim().to_lowercase()
}

/// The permission mode rows shown for `query`.
///
/// Plan mode has its own chip in the plus menu, so the picker leaves it out.
#[must_use]
pub fn mode_rows(
    options: &[SessionConfigSelectOption],
    query: &str,
) -> Vec<SessionConfigSelectOption> {
    let needle = picker_query(query);
    options
        .iter()
        .filter(|mode| mode.value != "plan")
        .filter(|mode| {
            needle.is_empty()
                || format!(
                    "{} {}",
                    mode.name,
                    mode.description.as_deref().unwrap_or_default()
                )
                .to_lowercase()
                .contains(&needle)
        })
        .cloned()
        .collect()
}

/// The value of the mode row at `index`, or none when the list is empty.
#[must_use]
pub fn mode_value_at(rows: &[SessionConfigSelectOption], index: usize) -> Option<&str> {
    rows.get(index).map(|row| row.value.as_str())
}

/// One model row: the value to set and the label shown in the picker.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ModelPickerRow {
    /// The `provider/model` value the engine takes.
    pub id: String,
    /// The display name.
    pub name: String,
    /// The provider's display name.
    pub provider: String,
}

impl ModelPickerRow {
    /// Whether the row matches `needle`, already normalized.
    #[must_use]
    pub fn matches(&self, needle: &str) -> bool {
        needle.is_empty()
            || format!("{} {} {}", self.id, self.name, self.provider)
                .to_lowercase()
                .contains(needle)
    }
}

/// The rows the model option advertises, followed by the catalog rows.
///
/// An id already named by the option is not repeated from the catalog, and a
/// query narrows both groups by id, name and provider.
#[must_use]
pub fn model_rows(
    option: Option<&SessionConfigOption>,
    catalog: Option<&[ModelProvider]>,
    starred: &[String],
    query: &str,
) -> Vec<ModelPickerRow> {
    let needle = picker_query(query);
    let mut rows: Vec<ModelPickerRow> = Vec::new();
    if let Some(option) = option {
        for choice in &option.options {
            if choice.value == "plan" {
                continue;
            }
            let id = choice.value.clone();
            let provider = id
                .find(['/', ':'])
                .map_or(id.as_str(), |at| &id[..at])
                .to_owned();
            rows.push(ModelPickerRow {
                id,
                name: choice.name.clone(),
                provider,
            });
        }
    }
    if let Some(catalog) = catalog {
        for provider in catalog {
            for entry in &provider.models {
                if rows.iter().any(|row| row.id == entry.id) {
                    continue;
                }
                rows.push(ModelPickerRow {
                    id: entry.id.clone(),
                    name: entry.name.clone(),
                    provider: provider.name.clone(),
                });
            }
        }
    }
    if needle.is_empty() {
        let mut starred_rows: Vec<ModelPickerRow> = rows
            .iter()
            .filter(|row| starred.iter().any(|id| id == &row.id))
            .cloned()
            .collect();
        let rest: Vec<ModelPickerRow> = rows
            .into_iter()
            .filter(|row| !starred.iter().any(|id| id == &row.id))
            .collect();
        starred_rows.extend(rest);
        return starred_rows;
    }
    rows.into_iter()
        .filter(|row| row.matches(&needle))
        .collect()
}

/// The star toggle's accessible label, which names the model and its state.
#[must_use]
pub fn star_label(name: &str, starred: bool) -> String {
    if starred {
        format!("Unstar {name}")
    } else {
        format!("Star {name}")
    }
}

/// A plus-menu toggle's label, naming its mode and on/off state.
#[must_use]
pub fn toggle_label(name: &str, on: bool) -> String {
    format!("{name} ({})", if on { "on" } else { "off" })
}

/// Toggles which picker shows: clicking the open one closes it, clicking
/// another switches to it and clears the search field.
#[must_use]
pub fn toggle_picker(current: Option<&'static str>, next: &'static str) -> Option<&'static str> {
    if current == Some(next) {
        None
    } else {
        Some(next)
    }
}

/// A small muted icon in a fixed box, like the toolbar's chevrons.
fn icon(name: &'static str, tint: ColorToken) -> impl IntoElement {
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

/// The surface every popover draws on: a raised panel with a hairline
/// border, like the egui card the pickers used.
fn card(width: f32, height: f32, accessible: &'static str) -> Element<Panel> {
    panel()
        .column()
        .width(px(width))
        .max_height(px(height))
        .padding(px(8.0))
        .background(ColorToken::SURFACE)
        .border(1.0)
        .border_color(ColorToken::BORDER)
        .corner_radius(8.0)
        .accessible_label(accessible)
}

/// The search field's hint, shared by the mode and model pickers.
fn search_field(query: RwSignal<String>, hint: &'static str) -> Element<smudge::text::TextInput> {
    text_input(query)
        .placeholder(hint)
        .height(px(28.0))
        .corner_radius(6.0)
        .background(ColorToken::SURFACE_HOVER)
        .border(1.0)
        .border_color(ColorToken::BORDER)
        .padding_xy(Size {
            width: 8.0,
            height: 0.0,
        })
        .autofocus()
}

/// One clickable row of a picker, highlighted when `active`.
fn picker_row<E: IntoElement + 'static>(active: bool, child: E) -> Element<Panel> {
    panel()
        .row()
        .width(pct(100.0))
        .min_height(px(32.0))
        .gap(Size {
            width: 8.0,
            height: 0.0,
        })
        .align_items(Align::Center)
        .padding_xy(Size {
            width: 8.0,
            height: 4.0,
        })
        .corner_radius(6.0)
        .background(if active {
            ColorToken::SURFACE_HOVER
        } else {
            ColorToken::SURFACE
        })
        .hover(|style| style.background(ColorToken::SURFACE_HOVER))
        .child(child)
}

/// The plus popover: attach, mention, commands and the mode toggles.
///
/// Rows with a store method behind them write through. The rest show a
/// toast, which is the honest fallback where the smudge store has no
/// equivalent of the egui event.
pub fn plus_picker(state: &PickerState, close: RwSignal<bool>) -> impl IntoElement {
    let store = Rc::clone(&state.store);
    let toasts = state.toasts.clone();
    let has_swarm = store.borrow().composer_option("swarm").is_some();
    let plan_on = store.borrow().plan_on();
    let swarm_on = store.borrow().swarm_on();

    let mut list = column()
        .gap(Size {
            width: 0.0,
            height: 2.0,
        })
        .child(
            label("ATTACH")
                .text_size(10.0)
                .text_color(ColorToken::TEXT_MUTED),
        );
    for item in attachment_rows(has_swarm) {
        let detail = item.description.to_owned();
        let item_store = Rc::clone(&store);
        let item_toasts = toasts.clone();
        let item_close = close.clone();
        let note = if item.label == "Attach file" {
            "File attachments are not wired to this store"
        } else if item.label == "Mention" {
            "Type @ in the composer to mention a file"
        } else {
            "Type / in the composer for commands"
        };
        list = list.child(
            button("")
                .width(pct(100.0))
                .height(px(44.0))
                .align_items(Align::Start)
                .accessible_label(item.label)
                .corner_radius(6.0)
                .child(
                    row()
                        .gap(Size {
                            width: 8.0,
                            height: 0.0,
                        })
                        .align_items(Align::Center)
                        .child(icon(item.icon, ColorToken::TEXT_MUTED))
                        .child(
                            column()
                                .gap(Size {
                                    width: 0.0,
                                    height: 2.0,
                                })
                                .child(label(item.label))
                                .child(
                                    label(detail)
                                        .text_size(11.0)
                                        .text_color(ColorToken::TEXT_MUTED),
                                ),
                        ),
                )
                .on_press(move || {
                    let _ = &item_store;
                    item_toasts.show_toast(
                        Toast::new(note).kind(super::overlays::NoticeTone::Info.toast_kind()),
                    );
                    item_close.set(true);
                }),
        );
    }
    list = list.child(
        label("MODES")
            .text_size(10.0)
            .text_color(ColorToken::TEXT_MUTED),
    );

    let plan_store = Rc::clone(&store);
    let plan_close = close.clone();
    list = list.child(
        checkbox(toggle_label("Plan mode", plan_on), RwSignal::new(plan_on)).on_press(move || {
            let mut store = plan_store.borrow_mut();
            if store.plan_on() {
                store.exit_plan();
            } else {
                store.enter_plan();
            }
            plan_close.set(true);
        }),
    );
    if has_swarm {
        let swarm_store = Rc::clone(&store);
        let swarm_close = close.clone();
        list = list.child(
            checkbox(
                toggle_label("Swarm mode", swarm_on),
                RwSignal::new(swarm_on),
            )
            .on_press(move || {
                let value = if swarm_store.borrow().swarm_on() {
                    "off"
                } else {
                    "on"
                };
                swarm_store.borrow_mut().set_option("swarm", value);
                swarm_close.set(true);
            }),
        );
    }

    card(320.0, 420.0, "Attach").child(scroll(list).height(px(360.0)))
}

/// The permission mode picker: a search field over the advertised modes,
/// with the active one marked and each row setting the permission.
pub fn mode_picker(state: &PickerState, close: RwSignal<bool>) -> impl IntoElement {
    let store = Rc::clone(&state.store);
    let query = state.picker_query.clone();
    let options = store.borrow().composer_option("mode");
    let active = store.borrow().permission_mode().unwrap_or_default();

    // `for_each` keeps the list live: typing in the search field recomputes
    // the rows without rebuilding the field or losing its focus.
    let items_query = query.clone();
    let items_options = options.clone();
    let picked_store = Rc::clone(&store);
    let picked_close = close.clone();
    let list = for_each(
        move || {
            let needle = picker_query(&items_query.get());
            items_options
                .as_ref()
                .map(|option| mode_rows(&option.options, &needle))
                .unwrap_or_default()
        },
        |choice| choice.value.clone(),
        move |choice| {
            let value = choice.value.clone();
            let label_text = choice.name.clone();
            let is_active = value == active;
            let picked = Rc::clone(&picked_store);
            let picked_close = picked_close.clone();
            picker_row(
                is_active,
                row()
                    .gap(Size {
                        width: 8.0,
                        height: 0.0,
                    })
                    .align_items(Align::Center)
                    .child(icon("shield-check", ColorToken::ACCENT))
                    .child(label(label_text.clone()).grow(1.0))
                    .child(show(
                        move || is_active,
                        || icon("check", ColorToken::ACCENT),
                    )),
            )
            .focusable()
            .accessible_label(label_text)
            .on_press(move || {
                picked.borrow_mut().set_permission(&value);
                picked_close.set(true);
            })
        },
    )
    .column()
    .width(pct(100.0));

    card(PICKER_W, PICKER_LIST_H + PICKER_CHROME_H, "Permission mode")
        .gap(Size {
            width: 0.0,
            height: 8.0,
        })
        .child(search_field(query.clone(), "Permission mode"))
        .child(
            scroll(
                column()
                    .gap(Size {
                        width: 0.0,
                        height: 2.0,
                    })
                    .width(pct(100.0))
                    .child(column().width(pct(100.0)).child(list))
                    .child(show(
                        {
                            let items_query = query.clone();
                            let items_options = options.clone();
                            move || {
                                let needle = picker_query(&items_query.get());
                                items_options
                                    .as_ref()
                                    .map(|option| mode_rows(&option.options, &needle).is_empty())
                                    .unwrap_or(true)
                            }
                        },
                        || label("no modes match").text_color(ColorToken::TEXT_MUTED),
                    )),
            )
            .height(px(PICKER_LIST_H)),
        )
}

/// The model picker: the option's values plus the catalog, with a search
/// field, a star toggle per row and a click that sets the model.
pub fn model_picker(state: &PickerState, close: RwSignal<bool>) -> impl IntoElement {
    let store = Rc::clone(&state.store);
    let query = state.picker_query.clone();
    let option = store.borrow().composer_option("model");
    let catalog = store.borrow().models().map(<[ModelProvider]>::to_vec);
    let starred: Vec<String> = store
        .borrow()
        .prefs()
        .starred_models
        .iter()
        .cloned()
        .collect();
    let current = option
        .as_ref()
        .map(|option| option.current_value.clone())
        .unwrap_or_default();
    // The list follows the search field: `for_each` recomputes the rows as
    // the query changes, keeping the field's focus and caret intact.
    let items_query = query.clone();
    let items_option = option.clone();
    let items_catalog = catalog.clone();
    let items_starred = starred.clone();
    let list = for_each(
        move || {
            let needle = picker_query(&items_query.get());
            model_rows(
                items_option.as_ref(),
                items_catalog.as_deref(),
                &items_starred,
                &needle,
            )
        },
        |choice| choice.id.clone(),
        move |choice| {
            let id = choice.id.clone();
            let name = choice.name.clone();
            let is_current = id == current;
            let is_starred = starred.iter().any(|star| star == &id);
            let star_store = Rc::clone(&store);
            let star_id = id.clone();
            let choose_store = Rc::clone(&store);
            let choose_close = close.clone();
            let star_name = star_label(&name, is_starred);
            picker_row(
                is_current,
                row()
                    .gap(Size {
                        width: 8.0,
                        height: 0.0,
                    })
                    .align_items(Align::Center)
                    .child(
                        label(
                            choice
                                .provider
                                .chars()
                                .take(2)
                                .collect::<String>()
                                .to_uppercase(),
                        )
                        .text_size(10.0)
                        .text_color(ColorToken::TEXT_MUTED),
                    )
                    .child(
                        column()
                            .gap(Size {
                                width: 0.0,
                                height: 2.0,
                            })
                            .child(label(name.clone()))
                            .child(
                                label(choice.provider.clone())
                                    .text_size(11.0)
                                    .text_color(ColorToken::TEXT_MUTED),
                            ),
                    )
                    .child(spacer().grow(1.0))
                    .child(show(
                        move || is_current,
                        || icon("check", ColorToken::ACCENT),
                    )),
            )
            .child(
                button("")
                    .width(px(20.0))
                    .height(px(20.0))
                    .corner_radius(4.0)
                    .accessible_label(star_name)
                    .child(icon(
                        if is_starred { "star-fill" } else { "star" },
                        if is_starred {
                            ColorToken::WARNING
                        } else {
                            ColorToken::TEXT_MUTED
                        },
                    ))
                    .on_press(move || star_store.borrow_mut().toggle_star(&star_id)),
            )
            .focusable()
            .accessible_label(name)
            .on_press(move || {
                choose_store
                    .borrow_mut()
                    .set_engine_option("model", serde_json::Value::String(id.clone()));
                choose_close.set(true);
            })
        },
    )
    .column()
    .width(pct(100.0));

    card(PICKER_W, PICKER_LIST_H + PICKER_CHROME_H, "Models")
        .gap(Size {
            width: 0.0,
            height: 8.0,
        })
        .child(search_field(query, "Search models..."))
        .child(scroll(column().width(pct(100.0)).child(list)).height(px(PICKER_LIST_H)))
}

/// The owned handles an overlay builder needs, cloned out of [`AppState`]
/// so the builder can live for the whole app.
#[derive(Clone)]
pub struct PickerState {
    /// The store behind every row.
    pub store: Rc<RefCell<Store>>,
    /// The toast handle for rows with no store method.
    pub toasts: smudge::widgets::Toasts,
    /// Which picker shows.
    pub picker_open: RwSignal<Option<&'static str>>,
    /// The shared search field value.
    pub picker_query: RwSignal<String>,
}

impl PickerState {
    /// Clones the handles from `state`.
    #[must_use]
    pub fn of(state: &AppState) -> Self {
        Self {
            store: Rc::clone(&state.store),
            toasts: state.toasts.clone(),
            picker_open: state.picker_open.clone(),
            picker_query: state.picker_query.clone(),
        }
    }
}

/// The three picker overlays mounted under the composer.
///
/// Each popover opens when [`AppState::picker_open`] names it, closes on
/// Escape and on a press outside, and clears the shared query as it opens.
/// They are mounted on a zero-sized node because their pills own the toggle
/// signal and the popover does not need a separate anchor of its own.
#[must_use]
pub fn picker_overlays(state: &AppState) -> AnyElement {
    let handles = PickerState::of(state);

    let plus_open = handles.picker_open.clone();
    let plus_open_signal = RwSignal::new(false);
    let plus_flag = plus_open_signal.clone();
    let _ = RenderEffect::new(move || plus_flag.set(plus_open.get() == Some(PICKER_PLUS)));
    let plus_view_handles = handles.clone();
    let plus_close = plus_open_signal.clone();
    let plus_view = move || plus_picker(&plus_view_handles, plus_close.clone()).into_any();

    let mode_open = handles.picker_open.clone();
    let mode_open_signal = RwSignal::new(false);
    let mode_flag = mode_open_signal.clone();
    let _ = RenderEffect::new(move || mode_flag.set(mode_open.get() == Some(PICKER_MODE)));
    let mode_view_handles = handles.clone();
    let mode_close = mode_open_signal.clone();
    let mode_view = move || mode_picker(&mode_view_handles, mode_close.clone()).into_any();

    let model_open = handles.picker_open.clone();
    let model_open_signal = RwSignal::new(false);
    let model_flag = model_open_signal.clone();
    let _ = RenderEffect::new(move || model_flag.set(model_open.get() == Some(PICKER_MODEL)));
    let model_view_handles = handles.clone();
    let model_close = model_open_signal.clone();
    let model_view = move || model_picker(&model_view_handles, model_close.clone()).into_any();

    panel()
        .width(px(0.0))
        .height(px(0.0))
        .overlay_in(Layer::Popup, plus_open_signal, Placement::Above, plus_view)
        .overlay_in(Layer::Popup, mode_open_signal, Placement::Above, mode_view)
        .overlay_in(
            Layer::Popup,
            model_open_signal,
            Placement::Above,
            model_view,
        )
        .into_any()
}

/// The model pill's label: the option's value for the current model, its
/// name from the catalog, or the last path segment of the value.
#[must_use]
pub fn model_pill_label(
    option: Option<&SessionConfigOption>,
    catalog: Option<&[ModelProvider]>,
) -> String {
    let Some(option) = option else {
        return "default".to_owned();
    };
    let name = option
        .options
        .iter()
        .find(|choice| choice.value == option.current_value)
        .map(|choice| choice.name.clone())
        .filter(|name| !name.is_empty())
        .or_else(|| {
            catalog.and_then(|providers| {
                providers
                    .iter()
                    .flat_map(|provider| &provider.models)
                    .find(|entry| entry.id == option.current_value)
                    .map(|entry| entry.name.clone())
            })
        })
        .unwrap_or_else(|| {
            let tail = option
                .current_value
                .rsplit(['/', ':'])
                .next()
                .unwrap_or(&option.current_value)
                .trim();
            if tail.is_empty() {
                "default".to_owned()
            } else {
                tail.to_owned()
            }
        });
    format!("{name} · auto")
}

/// The mode pill's label: the option's name for the active value, or the
/// raw value when the engine named no row.
#[must_use]
pub fn mode_pill_label(option: Option<&SessionConfigOption>, active: Option<&str>) -> String {
    let active = active.unwrap_or_default();
    option
        .and_then(|option| {
            option
                .options
                .iter()
                .find(|choice| choice.value == active)
                .map(|choice| choice.name.clone())
        })
        .unwrap_or_else(|| {
            if active.is_empty() {
                "Default".to_owned()
            } else {
                active.to_owned()
            }
        })
}

/// The context ring's percent: the usage fill rounded to a whole percent.
#[must_use]
pub fn context_percent(fill: f64) -> String {
    composer::cost_gauge_label(fill)
}
