//! Composer pickers built from smudge widgets.
//!
//! The three popovers over the composer's pills mirror the egui pickers: a
//! plus menu with attach and mode rows, a permission mode list with policy
//! dots and a tool grid, and a model list with a thinking foot. Each keeps a
//! search field and a highlighted row. The rows come from pure helpers, so
//! a headless test can pin their labels without a window. The store is
//! borrowed only in a handler or when an overlay rebuilds, so no borrow
//! survives a frame.

use std::cell::RefCell;
use std::rc::Rc;

use kage_client::wire::{ModelProvider, SessionConfigOption, SessionConfigSelectOption};
use smudge::core::element::{Layer, Placement, Value};
use smudge::prelude::*;
use smudge::widgets::Toast;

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

/// The mode picker's surface width, as the reference card draws it.
const MODE_W: f32 = 430.0;
/// The model picker's surface width.
const MODEL_W: f32 = 400.0;
/// The plus menu's surface width.
const PLUS_W: f32 = 450.0;
/// A picker's scrolling list height.
const PICKER_LIST_H: f32 = 150.0;
/// The mode list only holds four rows, so its scroll is shorter.
const MODE_LIST_H: f32 = 216.0;
/// The search row's height.
const SEARCH_H: f32 = 40.0;
/// A permission mode row's height.
const MODE_ROW_H: f32 = 48.0;
/// A model or plus row's height.
const LIST_ROW_H: f32 = 44.0;
/// The side padding a row keeps from its card edge.
const ROW_PAD: f32 = 9.0;

/// One row of the plus menu: its icon, label, description and key cap.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct AttachmentRow {
    /// The Lucide icon name.
    pub icon: &'static str,
    /// The row's label.
    pub label: &'static str,
    /// The one-line description under the label.
    pub description: &'static str,
    /// The key cap at the row's right end, empty when the row has none.
    pub keycap: &'static str,
}

/// The rows the plus popover draws under the ATTACH header.
#[must_use]
pub fn attachment_rows() -> Vec<AttachmentRow> {
    vec![
        AttachmentRow {
            icon: "paperclip",
            label: "Files",
            description: "Upload files or images",
            keycap: "drop",
        },
        AttachmentRow {
            icon: "at-sign",
            label: "Mention",
            description: "Project files from the session workdir",
            keycap: "@",
        },
        AttachmentRow {
            icon: "slash",
            label: "Commands",
            description: "The commands the agent sent",
            keycap: "/",
        },
    ]
}

/// The rows the plus popover draws under the MODES header.
///
/// `goal_set` names whether a goal is set, `plan_on` and `swarm_on` the two
/// toggles. `swarm_known` is false when the agent sent no swarm option: the
/// row still shows, with no key cap and a description that says why.
#[must_use]
pub fn plus_mode_rows(
    goal_set: bool,
    plan_on: bool,
    swarm_on: bool,
    swarm_known: bool,
) -> Vec<AttachmentRow> {
    let onoff = |on: bool| if on { "on" } else { "off" };
    vec![
        AttachmentRow {
            icon: "target",
            label: "Goal",
            description: "Set a goal to keep pursuing",
            keycap: if goal_set { "set" } else { "none" },
        },
        AttachmentRow {
            icon: "pen-line",
            label: "Plan",
            description: if plan_on {
                "Turn plan mode off"
            } else {
                "Turn plan mode on"
            },
            keycap: onoff(plan_on),
        },
        AttachmentRow {
            icon: "waypoints",
            label: "Swarm",
            description: if swarm_known {
                if swarm_on {
                    "Turn swarm mode off"
                } else {
                    "Turn swarm mode on"
                }
            } else {
                "The agent sent no swarm option"
            },
            keycap: if swarm_known { onoff(swarm_on) } else { "" },
        },
    ]
}

/// The labels of the plus menu's attach rows, in the order they draw.
#[must_use]
pub fn attachment_labels() -> Vec<&'static str> {
    attachment_rows().iter().map(|row| row.label).collect()
}

/// The labels of the plus menu's mode rows, in the order they draw.
#[must_use]
pub fn plus_mode_labels() -> Vec<&'static str> {
    plus_mode_rows(false, false, false, false)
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

/// The Lucide icon name a permission mode's row leads with.
#[must_use]
pub fn mode_icon_name(mode: &str) -> &'static str {
    if mode.contains("allow") {
        "shield-check"
    } else if mode.contains("deny") || mode.contains("read") {
        "eye"
    } else if mode.contains("ask") {
        "hand"
    } else if mode.contains("plan") {
        "pen-line"
    } else {
        "shield"
    }
}

/// The theme token a permission mode's icon, name and status dots paint in.
#[must_use]
pub fn mode_token(mode: &str) -> ColorToken {
    if mode.contains("allow") {
        ColorToken::SUCCESS
    } else if mode.contains("deny") || mode.contains("read") {
        ColorToken::ERROR
    } else if mode.contains("ask") || mode.contains("plan") {
        ColorToken::WARNING
    } else {
        ColorToken::SUCCESS
    }
}

/// One kind of tool call and the six dots' verdict words, in the order the
/// reference grid draws them. The tuple is the uppercase column header, the
/// small verdict word and the word's theme token.
#[must_use]
pub fn policy_grid(mode: &str) -> Vec<(&'static str, &'static str, ColorToken)> {
    let words: [&str; 6] = match mode {
        "default" => ["runs", "runs", "your rules", "runs", "runs", "asks first"],
        "ask" => [
            "asks first",
            "asks first",
            "asks first",
            "asks first",
            "asks first",
            "asks first",
        ],
        "allow" => ["runs", "runs", "runs", "runs", "runs", "runs"],
        "deny" => ["runs", "refused", "refused", "runs", "refused", "refused"],
        _ => return Vec::new(),
    };
    let tint = |word: &str| match word {
        "refused" => ColorToken::ERROR,
        "runs" => ColorToken::SUCCESS,
        _ => ColorToken::WARNING,
    };
    [
        "RUNS AND SEARCH",
        "EDITS AND WRITES",
        "SHELL COMMANDS",
        "WEB FETCH",
        "AGENTS AND SWARMS",
        "MCP TOOLS",
    ]
    .into_iter()
    .zip(words)
    .map(|(kind, word)| (kind, word, tint(word)))
    .collect()
}

/// The note under the policy grid, shared by every mode.
pub const POLICY_NOTE: &str =
    "Rules in config.toml still apply on top, and a configured deny refuses in every mode.";

/// The note under the thinking level, shared by every model list.
pub const CACHE_NOTE: &str =
    "Switching the model or thinking level mid-session invalidates the prompt cache.";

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

/// The two-letter provider tile a row leads with, from its display name.
#[must_use]
pub fn provider_tile(provider: &str) -> String {
    provider
        .chars()
        .filter(char::is_ascii_alphabetic)
        .take(2)
        .collect::<String>()
        .to_uppercase()
}

/// The short id a model row prints under its name: the part after the
/// provider prefix, so `zai-coding-plan/glm-4.7` reads `glm-4.7`.
#[must_use]
pub fn model_short_id(id: &str) -> &str {
    id.rsplit(['/', ':']).next().unwrap_or(id)
}

/// A thinking level's segment label: the engine's `default` reads `Auto`,
/// `xhigh` reads `XHigh`, else the option's name capitalized.
#[must_use]
pub fn level_label(value: &SessionConfigSelectOption) -> String {
    match value.value.as_str() {
        "default" => "Auto".to_owned(),
        "xhigh" => "XHigh".to_owned(),
        _ => {
            let mut chars = value.name.chars();
            chars.next().map_or_else(String::new, |first| {
                first.to_uppercase().chain(chars).collect()
            })
        }
    }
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

/// The Lucide icon in a `side`-pixel square, tinted with a theme token.
fn icon(name: &'static str, tint: ColorToken, side: f32) -> impl IntoElement {
    let source: Rc<RefCell<Option<smudge::image::ImageSource>>> = Rc::new(RefCell::new(None));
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

/// An icon inside a filled circle, like the reference row's glyph tile.
fn icon_circle(name: &'static str, tint: ColorToken, side: f32) -> Element<Panel> {
    panel()
        .width(px(side))
        .height(px(side))
        .align_items(Align::Center)
        .justify_content(Justify::Center)
        .background(ColorToken::SURFACE_HOVER)
        .corner_radius(side / 2.0)
        .child(icon(name, tint, side * 0.55))
}

/// The surface every popover draws on: a raised panel with a hairline
/// border, like the egui card the pickers used.
fn card(width: f32, accessible: &'static str) -> Element<Panel> {
    panel()
        .column()
        .width(px(width))
        .max_height(px(680.0))
        .padding(px(5.0))
        .background(ColorToken::SURFACE)
        .border(1.0)
        .border_color(ColorToken::BORDER)
        .corner_radius(12.0)
        .accessible_label(accessible)
}

/// The search field's hint, shared by the mode and model pickers.
fn search_field_with_tail(
    query: RwSignal<String>,
    hint: &'static str,
    tail: impl IntoElement,
) -> Element<Panel> {
    row()
        .width(pct(100.0))
        .height(px(SEARCH_H))
        .gap(Size {
            width: 8.0,
            height: 0.0,
        })
        .align_items(Align::Center)
        .padding_xy(Size {
            width: 8.0,
            height: 0.0,
        })
        .background(ColorToken::SURFACE_HOVER)
        .corner_radius(6.0)
        .child(icon("search", ColorToken::TEXT_MUTED, 14.0))
        .child(
            text_input(query)
                .placeholder(hint)
                .grow(1.0)
                .height(px(28.0))
                .background(Color::TRANSPARENT)
                .autofocus(),
        )
        .child(tail)
}

/// The search field's hint, shared by the mode and model pickers.
fn search_field(query: RwSignal<String>, hint: &'static str) -> Element<Panel> {
    search_field_with_tail(query, hint, row())
}

/// A small key cap, as the search row and plus rows draw it.
fn keycap(text: impl Into<Value<String>>) -> Element<Panel> {
    panel()
        .padding_xy(Size {
            width: 6.0,
            height: 2.0,
        })
        .border(1.0)
        .border_color(ColorToken::BORDER)
        .corner_radius(5.0)
        .child(
            label(text)
                .text_size(10.0)
                .text_color(ColorToken::TEXT_MUTED),
        )
}

/// A small muted section header, in uppercase.
fn section_label(text: impl Into<Value<String>>) -> Element<smudge::text::Label> {
    label(text)
        .text_size(10.0)
        .weight(FontWeight::SEMI_BOLD)
        .text_color(ColorToken::TEXT_MUTED)
}

/// One icon-and-text list row: a circular glyph, a bold label over its
/// muted description, and a trailing element (key cap, star or dots).
fn list_row(
    icon_name: &'static str,
    tint: ColorToken,
    label_text: impl Into<Value<String>>,
    description: impl Into<Value<String>>,
    active: bool,
    height: f32,
    tail: impl IntoElement,
) -> Element<Panel> {
    panel()
        .row()
        .width(pct(100.0))
        .height(px(height))
        .gap(Size {
            width: 10.0,
            height: 0.0,
        })
        .align_items(Align::Center)
        .padding_xy(Size {
            width: ROW_PAD,
            height: 0.0,
        })
        .background(if active {
            ColorToken::SURFACE_HOVER
        } else {
            ColorToken::SURFACE
        })
        .hover(|style| style.background(ColorToken::SURFACE_HOVER))
        .corner_radius(7.0)
        .child(icon_circle(icon_name, tint, 26.0))
        .child(
            column()
                .gap(Size {
                    width: 0.0,
                    height: 2.0,
                })
                .child(
                    label(label_text)
                        .weight(FontWeight::SEMI_BOLD)
                        .text_size(12.0),
                )
                .child(
                    label(description)
                        .text_size(10.5)
                        .text_color(ColorToken::TEXT_MUTED),
                ),
        )
        .child(spacer().grow(1.0))
        .child(tail)
}

/// The six small policy dots a permission mode row carries.
fn policy_dots(mode: &str) -> Element<Panel> {
    let mut dots = row().gap(Size {
        width: 3.0,
        height: 0.0,
    });
    for (_, _, tint) in policy_grid(mode) {
        dots = dots.child(
            panel()
                .width(px(7.0))
                .height(px(7.0))
                .background(tint)
                .corner_radius(2.0),
        );
    }
    dots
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
    let goal_set = store
        .borrow()
        .composer_option("goal")
        .is_some_and(|option| !option.current_value.trim().is_empty());

    let mut list = column()
        .gap(Size {
            width: 0.0,
            height: 4.0,
        })
        .width(pct(100.0))
        .child(section_label("ATTACH"));
    for item in attachment_rows() {
        let item_store = Rc::clone(&store);
        let item_toasts = toasts.clone();
        let item_close = close.clone();
        let note = if item.label == "Files" {
            "File attachments are not wired to this store"
        } else if item.label == "Mention" {
            "Type @ in the composer to mention a file"
        } else {
            "Type / in the composer for commands"
        };
        list = list.child(
            panel()
                .width(pct(100.0))
                .height(px(LIST_ROW_H))
                .padding(px(0.0))
                .accessible_label(item.label)
                .focusable()
                .corner_radius(7.0)
                .child(list_row(
                    item.icon,
                    ColorToken::TEXT_MUTED,
                    item.label,
                    item.description,
                    false,
                    LIST_ROW_H,
                    keycap(item.keycap),
                ))
                .on_press(move || {
                    let _ = &item_store;
                    item_toasts.show_toast(
                        Toast::new(note).kind(super::overlays::NoticeTone::Info.toast_kind()),
                    );
                    item_close.set(false);
                }),
        );
    }
    list = list.child(section_label("MODES"));

    for item in plus_mode_rows(goal_set, plan_on, swarm_on, has_swarm) {
        let store = Rc::clone(&store);
        let close = close.clone();
        let goal_open = state.goal_dialog_open.clone();
        let swarm_open = state.swarm_dialog_open.clone();
        let label = item.label;
        list = list.child(
            panel()
                .width(pct(100.0))
                .height(px(LIST_ROW_H))
                .padding(px(0.0))
                .accessible_label(label)
                .focusable()
                .corner_radius(7.0)
                .child(list_row(
                    item.icon,
                    ColorToken::TEXT_MUTED,
                    item.label,
                    item.description,
                    false,
                    LIST_ROW_H,
                    if item.keycap.is_empty() {
                        row().into_any()
                    } else {
                        keycap(item.keycap).into_any()
                    },
                ))
                .on_press(move || {
                    match label {
                        "Goal" => goal_open.set(true),
                        "Plan" => {
                            let mut store = store.borrow_mut();
                            if store.plan_on() {
                                store.exit_plan();
                            } else {
                                store.enter_plan();
                            }
                        }
                        "Swarm" => {
                            if store.borrow().swarm_on() {
                                store.borrow_mut().set_option("swarm", "off");
                            } else {
                                swarm_open.set(true);
                            }
                        }
                        _ => {}
                    }
                    close.set(false);
                }),
        );
    }

    card(PLUS_W, "Attach").child(list)
}

/// The permission mode picker: a search field over the advertised modes,
/// with the active one marked and each row setting the permission.
pub fn mode_picker(state: &PickerState, close: RwSignal<bool>) -> impl IntoElement {
    let store = Rc::clone(&state.store);
    let query = state.picker_query.clone();
    let options = store.borrow().composer_option("mode");
    let active = store.borrow().permission_mode().unwrap_or_default();
    let grid_mode = active.clone();

    // `for_each` keeps the list live: typing in the search field recomputes
    // the rows without rebuilding the field or losing its focus. The list
    // is a column of full-width rows, so they stack vertically.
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
            let name = choice.name.clone();
            let description = choice.description.clone().unwrap_or_default();
            let is_active = value == active;
            let tint = mode_token(&value);
            let picked = Rc::clone(&picked_store);
            let picked_close = picked_close.clone();
            let icon_name = mode_icon_name(&value);
            let dots_mode = value.clone();
            panel()
                .width(pct(100.0))
                .height(px(MODE_ROW_H))
                .padding(px(0.0))
                .accessible_label(name.clone())
                .focusable()
                .corner_radius(7.0)
                .child(list_row(
                    icon_name,
                    tint,
                    name.clone(),
                    description,
                    is_active,
                    MODE_ROW_H,
                    row()
                        .gap(Size {
                            width: 10.0,
                            height: 0.0,
                        })
                        .align_items(Align::Center)
                        .child(policy_dots(&dots_mode))
                        .child(show(
                            move || is_active,
                            || icon("check", ColorToken::ACCENT, 14.0),
                        )),
                ))
                .on_press(move || {
                    picked.borrow_mut().set_permission(&value);
                    picked_close.set(false);
                })
        },
    )
    .column()
    .width(pct(100.0));

    // The policy grid describes the active mode in three columns of two
    // rows. The words share the mode's verdict table with the dots.
    let mut grid = grid([Track::Fr(1.0), Track::Fr(1.0), Track::Fr(1.0)])
        .width(pct(100.0))
        .gap(Size {
            width: 6.0,
            height: 4.0,
        });
    for (kind, word, tint) in policy_grid(&grid_mode) {
        grid = grid.child(
            column()
                .gap(Size {
                    width: 0.0,
                    height: 1.0,
                })
                .child(
                    label(kind)
                        .text_size(9.0)
                        .text_color(ColorToken::TEXT_MUTED),
                )
                .child(label(word).text_size(10.5).text_color(tint)),
        );
    }

    card(MODE_W, "Permission mode")
        .gap(Size {
            width: 0.0,
            height: 4.0,
        })
        .child(search_field_with_tail(
            query.clone(),
            "Permission mode",
            keycap("Shift Tab"),
        ))
        .child(separator())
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
            .height(px(MODE_LIST_H)),
        )
        .child(separator())
        .child(
            column()
                .gap(Size {
                    width: 0.0,
                    height: 6.0,
                })
                .padding_xy(Size {
                    width: 12.0,
                    height: 0.0,
                })
                .child(grid)
                .child(
                    label(POLICY_NOTE)
                        .text_size(10.5)
                        .text_color(ColorToken::TEXT_MUTED),
                ),
        )
}

/// The model picker: the option's values plus the catalog, with a search
/// field, a provider tile, a star toggle per row and a thinking foot.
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
    let thinking = store.borrow().composer_option("thinking");
    let level = thinking
        .as_ref()
        .map(|option| option.current_value.clone())
        .unwrap_or_default();

    // The list follows the search field, and each row is keyed by its id,
    // so typing neither rebuilds the field nor loses its focus.
    let items_query = query.clone();
    let items_option = option.clone();
    let items_catalog = catalog.clone();
    let items_starred = starred.clone();
    let choose_store = Rc::clone(&store);
    let rows_store = Rc::clone(&store);
    let rows_close = close.clone();
    let list = for_each(
        move || {
            let needle = picker_query(&items_query.get());
            let rows = model_rows(
                items_option.as_ref(),
                items_catalog.as_deref(),
                &items_starred,
                &needle,
            );
            let mut seen = std::collections::HashSet::new();
            rows.into_iter()
                .map(|row| {
                    let header = seen.insert(row.provider.clone());
                    (row, header)
                })
                .collect::<Vec<_>>()
        },
        |(row, _)| row.id.clone(),
        move |(choice, header)| {
            let id = choice.id.clone();
            let name = choice.name.clone();
            let short_id = model_short_id(&id).to_owned();
            let tile = provider_tile(&choice.provider);
            let provider_header = choice.provider.to_uppercase();
            let is_current = id == current;
            let is_starred = starred.iter().any(|star| star == &id);
            let star_store = Rc::clone(&rows_store);
            let star_id = id.clone();
            let choose_store = Rc::clone(&choose_store);
            let choose_close = rows_close.clone();
            let star_name = star_label(&name, is_starred);
            let row = panel()
                .width(pct(100.0))
                .height(px(LIST_ROW_H))
                .padding(px(0.0))
                .accessible_label(name.clone())
                .focusable()
                .corner_radius(7.0)
                .child(
                    panel()
                        .row()
                        .width(pct(100.0))
                        .height(px(LIST_ROW_H))
                        .gap(Size {
                            width: 10.0,
                            height: 0.0,
                        })
                        .align_items(Align::Center)
                        .padding_xy(Size {
                            width: ROW_PAD,
                            height: 0.0,
                        })
                        .background(if is_current {
                            ColorToken::SURFACE_HOVER
                        } else {
                            ColorToken::SURFACE
                        })
                        .hover(|style| style.background(ColorToken::SURFACE_HOVER))
                        .corner_radius(7.0)
                        .child(
                            panel()
                                .width(px(24.0))
                                .height(px(24.0))
                                .align_items(Align::Center)
                                .justify_content(Justify::Center)
                                .background(ColorToken::SURFACE_HOVER)
                                .border(1.0)
                                .border_color(ColorToken::BORDER)
                                .corner_radius(4.0)
                                .child(
                                    label(tile)
                                        .text_size(10.0)
                                        .weight(FontWeight::SEMI_BOLD)
                                        .text_color(ColorToken::TEXT_MUTED),
                                ),
                        )
                        .child(
                            column()
                                .gap(Size {
                                    width: 0.0,
                                    height: 2.0,
                                })
                                .child(
                                    row()
                                        .gap(Size {
                                            width: 5.0,
                                            height: 0.0,
                                        })
                                        .align_items(Align::Center)
                                        .child(
                                            label(name.clone())
                                                .weight(FontWeight::SEMI_BOLD)
                                                .text_size(12.0),
                                        )
                                        .child(show(
                                            move || is_current,
                                            || icon("check", ColorToken::ACCENT, 12.0),
                                        )),
                                )
                                .child(
                                    label(short_id)
                                        .text_size(10.5)
                                        .text_color(ColorToken::TEXT_MUTED),
                                ),
                        )
                        .child(spacer().grow(1.0))
                        .child(
                            panel()
                                .width(px(20.0))
                                .height(px(20.0))
                                .padding(px(0.0))
                                .background(Color::TRANSPARENT)
                                .accessible_label(star_name)
                                .child(icon(
                                    if is_starred { "star-fill" } else { "star" },
                                    if is_starred {
                                        ColorToken::WARNING
                                    } else {
                                        ColorToken::TEXT_MUTED
                                    },
                                    14.0,
                                ))
                                .on_press(move || star_store.borrow_mut().toggle_star(&star_id)),
                        ),
                )
                .on_press(move || {
                    choose_store.borrow_mut().set_option("model", &id);
                    choose_close.set(false);
                });
            column()
                .gap(Size {
                    width: 0.0,
                    height: 2.0,
                })
                .width(pct(100.0))
                .child(show(
                    move || header,
                    move || section_label(provider_header.clone()),
                ))
                .child(row)
        },
    )
    .column()
    .width(pct(100.0));

    // The thinking foot: two side-by-side segments, a note and a button.
    let thinking_store = Rc::clone(&store);
    let think_close = close.clone();
    let mut think_row = row().width(pct(100.0)).gap(Size {
        width: 6.0,
        height: 0.0,
    });
    if let Some(option) = &thinking {
        for choice in &option.options {
            let value = choice.value.clone();
            let on = value == level;
            let label_text = level_label(choice);
            let store = Rc::clone(&thinking_store);
            let close = think_close.clone();
            let value_for_press = value.clone();
            think_row = think_row.child(
                button("")
                    .grow(1.0)
                    .height(px(28.0))
                    .padding(px(0.0))
                    .background(if on {
                        ColorToken::SURFACE_HOVER
                    } else {
                        ColorToken::SURFACE
                    })
                    .corner_radius(6.0)
                    .accessible_label(label_text.clone())
                    .child(
                        label(label_text)
                            .weight(if on {
                                FontWeight::SEMI_BOLD
                            } else {
                                FontWeight::NORMAL
                            })
                            .text_size(11.0),
                    )
                    .on_press(move || {
                        store.borrow_mut().set_option("thinking", &value_for_press);
                        close.set(false);
                    }),
            );
        }
    }
    let manage_close = close.clone();
    let manage = button("")
        .height(px(28.0))
        .align_self(Align::Start)
        .gap(Size {
            width: 6.0,
            height: 0.0,
        })
        .align_items(Align::Center)
        .background(ColorToken::SURFACE_HOVER)
        .corner_radius(6.0)
        .accessible_label("Manage providers")
        .child(icon("settings", ColorToken::TEXT_MUTED, 14.0))
        .child(label("Manage providers").text_size(11.0))
        .on_press(move || manage_close.set(false));

    card(MODEL_W, "Models")
        .gap(Size {
            width: 0.0,
            height: 4.0,
        })
        .child(search_field(query, "Search models..."))
        .child(separator())
        .child(scroll(list).height(px(PICKER_LIST_H)))
        .child(separator())
        .child(
            column()
                .gap(Size {
                    width: 0.0,
                    height: 6.0,
                })
                .padding_xy(Size {
                    width: 10.0,
                    height: 0.0,
                })
                .child(
                    row()
                        .gap(Size {
                            width: 6.0,
                            height: 0.0,
                        })
                        .align_items(Align::Center)
                        .child(icon("lightbulb", ColorToken::TEXT_MUTED, 14.0))
                        .child(label("Thinking level").text_size(11.0)),
                )
                .child(think_row)
                .child(
                    label(CACHE_NOTE)
                        .text_size(10.0)
                        .text_color(ColorToken::TEXT_MUTED),
                )
                .child(manage),
        )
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
    /// The goal dialog's visibility, opened by the Goal row.
    pub goal_dialog_open: RwSignal<bool>,
    /// The swarm confirmation's visibility, opened by the Swarm row.
    pub swarm_dialog_open: RwSignal<bool>,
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
            goal_dialog_open: state.goal_dialog_open.clone(),
            swarm_dialog_open: state.swarm_dialog_open.clone(),
        }
    }
}

/// The three picker overlays mounted under the composer.
///
/// Each popover opens when [`AppState::picker_open`] names it, closes on
/// Escape and on a press outside, and clears the shared query as it opens.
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
    format!("{name} \u{b7} auto")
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
