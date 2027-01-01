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
use kage_core::permissions::PermissionMode;
use smudge::core::element::Value;
use smudge::core::geometry::{Corners, Rect};
use smudge::core::input::{Handled, Key, KeyEvent};
use smudge::core::semantics::Role;
use smudge::core::window::Cursor;
use smudge::prelude::*;

use super::StoreCell;
use super::brand;
use super::bridge::AppState;
use super::composer;
use super::kage_palette::{
    KAGE_ACCENT, KAGE_ACCENT_SOFT, KAGE_BG, KAGE_FAINT, KAGE_FILL, KAGE_GHOST, KAGE_INK_STRONG,
    KAGE_MENU, KAGE_MUTED, KAGE_RAISED, KAGE_SUBTLE, KAGE_WARN,
};
use crate::package_dialog::SelectChoice;

/// The name of the plus menu, as [`AppState::picker_open`] stores it.
pub const PICKER_PLUS: &str = "plus";
/// The name of the permission mode picker.
pub const PICKER_MODE: &str = "mode";
/// The name of the model picker.
pub const PICKER_MODEL: &str = "model";

/// The mode picker's surface width, as the reference card draws it.
const MODE_W: f32 = 440.0;
/// The model picker's surface width.
const MODEL_W: f32 = 380.0;
/// The plus menu's surface width.
const PLUS_W: f32 = 440.0;
/// A picker's scrolling list height.
const PICKER_LIST_H: f32 = 360.0;
/// The mode list shows its five rows without scrolling.
const MODE_LIST_H: f32 = MODE_ROW_H * 5.0;
/// The search row's height.
const SEARCH_H: f32 = 40.0;
/// A permission mode row's height.
const MODE_ROW_H: f32 = 53.6;
/// A model row's height.
const MODEL_ROW_H: f32 = 50.0;
/// A plus row's height.
const PLUS_ROW_H: f32 = 52.0;
/// The side padding a row keeps from its card edge.
const ROW_PAD: f32 = 9.0;
/// The list's inset from its card edge, as the egui list frame keeps.
const LIST_PAD: f32 = 5.0;
/// The radius of a highlighted list row.
const ROW_RADIUS: f32 = 8.0;
/// The radius of a picker card's corners.
const CARD_RADIUS: f32 = 12.0;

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
#[must_use]
pub fn mode_rows(
    options: &[SessionConfigSelectOption],
    query: &str,
) -> Vec<SessionConfigSelectOption> {
    let needle = picker_query(query);
    options
        .iter()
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
    match PermissionMode::parse(mode) {
        Ok(PermissionMode::Ask) => "hand",
        Ok(PermissionMode::Plan) => "pen-line",
        Ok(PermissionMode::DontAsk) => "eye",
        Ok(PermissionMode::Bypass) => "shield-alert",
        Ok(PermissionMode::AcceptEdits) | Err(_) => "shield",
    }
}

/// The tone a permission mode's name and icon paint in, the same as in
/// the terminal. `None` leaves the name in the default ink.
#[must_use]
pub fn mode_ink(mode: &str) -> Option<ColorToken> {
    match PermissionMode::parse(mode) {
        Ok(PermissionMode::AcceptEdits) => Some(ColorToken::SUCCESS),
        Ok(PermissionMode::Plan) => Some(ColorToken::ACCENT),
        Ok(PermissionMode::DontAsk) => Some(ColorToken::WARNING),
        Ok(PermissionMode::Bypass) => Some(ColorToken::ERROR),
        Ok(PermissionMode::Ask) | Err(_) => None,
    }
}

/// One kind of tool call and the six dots' verdict words, in the order the
/// reference grid draws them. The tuple is the uppercase column header, the
/// small verdict word and the word's theme token.
#[must_use]
pub fn policy_grid(mode: &str) -> Vec<(&'static str, &'static str, ColorToken)> {
    let words: [&str; 6] = match PermissionMode::parse(mode) {
        Ok(PermissionMode::Ask) => [
            "runs",
            "asks first",
            "asks first",
            "runs",
            "runs",
            "asks first",
        ],
        Ok(PermissionMode::AcceptEdits) => {
            ["runs", "runs", "asks first", "runs", "runs", "asks first"]
        }
        Ok(PermissionMode::Plan) => [
            "runs",
            "refused",
            "asks first",
            "runs",
            "asks first",
            "asks first",
        ],
        Ok(PermissionMode::DontAsk) => ["runs", "runs", "refused", "runs", "runs", "refused"],
        Ok(PermissionMode::Bypass) => ["runs"; 6],
        Err(_) => return Vec::new(),
    };
    let tint = |word: &str| match word {
        "refused" => ColorToken::ERROR,
        "runs" => ColorToken::SUCCESS,
        _ => ColorToken::WARNING,
    };
    [
        "READ AND SEARCH",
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
    "Rules in kage.config.stav still apply on top, and a configured deny refuses in every mode.";

/// The note under the thinking level, shared by every model list.
pub const CACHE_NOTE: &str =
    "Switching the model or thinking level mid-session invalidates the prompt cache.";

/// One model row: the value to set and the label shown in the picker.
#[derive(Clone, Debug, PartialEq)]
pub struct ModelPickerRow {
    /// The `provider/model` value the engine takes.
    pub id: String,
    /// The display name.
    pub name: String,
    /// The provider's display name.
    pub provider: String,
    /// The section the row draws under: `Starred`, the catalog provider,
    /// or the option value's description.
    pub group: String,
    /// The context window in tokens, when the catalog knows it.
    pub context: Option<u64>,
    /// USD per million input and output tokens, when known.
    pub cost: Option<(f64, f64)>,
    /// The thinking levels the model accepts; empty when it does not think.
    pub thinking: Vec<String>,
    /// Whether the model reads images.
    pub images: bool,
}

impl ModelPickerRow {
    /// Whether the row matches `needle`, already normalized.
    #[must_use]
    pub fn matches(&self, needle: &str) -> bool {
        needle.is_empty()
            || format!("{} {} {} {}", self.id, self.name, self.provider, self.group)
                .to_lowercase()
                .contains(needle)
    }
}

/// The section label of the starred rows.
pub const STARRED_GROUP: &str = "Starred";

/// The model rows for `query`, in sections.
///
/// The catalog's rows come first, grouped by provider, followed by the
/// external agents the model option advertises and by its current value
/// when the catalog lacks it. The option's other values are left out
/// then, because they name models of a provider that is gone. Before the
/// catalog arrives, the option's values group by their description, or
/// by their provider prefix when they have none. While the query is
/// empty, starred rows move into a leading `Starred` section. Rows of a
/// section are always contiguous.
#[must_use]
pub fn model_rows(
    option: Option<&SessionConfigOption>,
    catalog: Option<&[ModelProvider]>,
    starred: &[String],
    query: &str,
) -> Vec<ModelPickerRow> {
    let needle = picker_query(query);
    let mut rows: Vec<ModelPickerRow> = Vec::new();
    for provider in catalog.unwrap_or_default() {
        for entry in &provider.models {
            rows.push(ModelPickerRow {
                id: entry.id.clone(),
                name: entry.name.clone(),
                provider: provider.name.clone(),
                group: provider.name.clone(),
                context: entry.context,
                cost: entry.input_cost.zip(entry.output_cost),
                thinking: entry.thinking.clone(),
                images: entry.images,
            });
        }
    }
    for choice in option.map_or(&[][..], |option| &option.options) {
        let gone = catalog.is_some()
            && !choice.value.starts_with("acp:")
            && option.is_some_and(|option| option.current_value != choice.value);
        if gone || choice.value == "plan" || rows.iter().any(|row| row.id == choice.value) {
            continue;
        }
        let provider = choice
            .value
            .find(['/', ':'])
            .map_or(choice.value.as_str(), |at| &choice.value[..at])
            .to_owned();
        rows.push(ModelPickerRow {
            id: choice.value.clone(),
            name: choice.name.clone(),
            group: choice
                .description
                .clone()
                .unwrap_or_else(|| provider.clone()),
            provider,
            context: None,
            cost: None,
            thinking: Vec::new(),
            images: false,
        });
    }
    rows.retain(|row| row.matches(&needle));
    if needle.is_empty() {
        for row in &mut rows {
            if starred.iter().any(|id| id == &row.id) {
                row.group = STARRED_GROUP.to_owned();
            }
        }
    }
    let mut order: Vec<String> = Vec::new();
    if rows.iter().any(|row| row.group == STARRED_GROUP) {
        order.push(STARRED_GROUP.to_owned());
    }
    for row in &rows {
        if !order.contains(&row.group) {
            order.push(row.group.clone());
        }
    }
    rows.sort_by_key(|row| order.iter().position(|group| *group == row.group));
    rows
}

/// A context window in the short form the picker uses: 200k, 1M.
#[must_use]
pub fn window_size(tokens: u64) -> String {
    if tokens >= 1_000_000 {
        let millions = tokens as f64 / 1_000_000.0;
        if (millions - millions.round()).abs() < 0.05 {
            format!("{}M", millions.round() as i64)
        } else {
            format!("{millions:.1}M")
        }
    } else if tokens >= 1_000 {
        format!("{}k", tokens / 1_000)
    } else {
        tokens.to_string()
    }
}

/// The metadata chips a model row trails: price, context window and
/// image support.
#[must_use]
pub fn model_meta(row: &ModelPickerRow) -> Vec<String> {
    let mut chips = Vec::new();
    if let Some((input, output)) = row.cost {
        chips.push(format!("${input:.1}/${output:.1}"));
    }
    if let Some(context) = row.context {
        chips.push(window_size(context));
    }
    if row.images {
        chips.push("images".to_owned());
    }
    chips
}

/// Whether `model` accepts the thinking level `level`. A row the catalog
/// does not know, or a model that lists no levels, accepts every level the
/// option offers.
#[must_use]
pub fn level_accepted(rows: &[ModelPickerRow], model: &str, level: &str) -> bool {
    rows.iter()
        .find(|row| row.id == model)
        .is_none_or(|row| row.thinking.is_empty() || row.thinking.iter().any(|l| l == level))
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
        .shrink(0.0)
        .align_items(Align::Center)
        .justify_content(Justify::Center)
        .background(KAGE_FILL)
        .corner_radius(7.0)
        .child(icon(name, tint, 14.0))
}

/// The surface every popover draws on: a hairline-bordered card of
/// `fill`, like the egui picker card. The padding is the caller's, so
/// the mode card can sit flush on its border as the reference does.
fn card(fill: ColorToken, width: f32, accessible: impl Into<Value<String>>) -> Element<Panel> {
    panel()
        .column()
        .width(px(width))
        .max_height(px(680.0))
        .background(fill)
        .border(1.0)
        .border_color(ColorToken::BORDER)
        .corner_radius(CARD_RADIUS)
        .role(Role::Dialog)
        .accessible_label(accessible)
}

/// The search field's hint, shared by the mode and model pickers.
fn search_field_with_tail(
    query: RwSignal<String>,
    hint: &'static str,
    tail: impl IntoElement,
    on_key: impl FnMut(&KeyEvent) -> Handled + 'static,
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
            width: 12.0,
            height: 0.0,
        })
        .child(icon("search", KAGE_FAINT, 14.0))
        .child(
            text_input(query)
                .placeholder(hint)
                .grow(1.0)
                .background(Color::TRANSPARENT)
                .autofocus()
                .on_key_first(on_key),
        )
        .child(tail)
}

/// A small key cap, as the search row and plus rows draw it.
fn keycap(text: impl Into<Value<String>>) -> Element<Panel> {
    panel()
        .padding_xy(Size {
            width: 5.0,
            height: 2.0,
        })
        .border(1.0)
        .border_color(ColorToken::BORDER)
        .corner_radius(5.0)
        .child(
            label(text)
                .font_size(10.0)
                .font_family(FontFamily::Monospace)
                .text_color(KAGE_FAINT),
        )
}

/// The on/off pill a plus-menu toggle carries: accent when on, plain
/// fill when off.
fn onoff_chip(on: bool) -> Element<Panel> {
    panel()
        .padding_xy(Size {
            width: 8.0,
            height: 3.0,
        })
        .background(if on { KAGE_ACCENT_SOFT } else { KAGE_FILL })
        .corner_radius(999.0)
        .child(
            label(if on { "on" } else { "off" })
                .font_size(11.0)
                .font_family(FontFamily::Monospace)
                .text_color(if on { KAGE_ACCENT } else { KAGE_FAINT }),
        )
}

/// A small muted section header, in uppercase, inset to line up with the
/// rows' content.
fn section_label(text: impl Into<Value<String>>) -> Element<smudge::text::Label> {
    label(text)
        .font_size(11.0)
        .font_weight(600)
        .text_color(KAGE_FAINT)
        .padding_edges(smudge::core::style::Edges {
            top: 8.0,
            right: 9.0,
            bottom: 4.0,
            left: 9.0,
        })
}

/// The fixed metrics one list row draws with: its height, its side
/// padding and the tint of its name, plain ink when `None`.
struct RowMetrics {
    /// The row's height in logical pixels.
    height: f32,
    /// The padding between the row's edge and its content.
    pad_x: f32,
    /// The name's tint, when the row paints it in a mode's tone.
    name_tint: Option<ColorToken>,
}

/// One icon-and-text list row: a circular glyph, a label over its
/// muted description, and a trailing element (key cap, star or dots).
fn list_row(
    icon_name: &'static str,
    tint: ColorToken,
    label_text: impl Into<Value<String>>,
    description: impl Into<Value<String>>,
    highlighted: impl Fn() -> bool + 'static,
    metrics: RowMetrics,
    tail: impl IntoElement,
) -> Element<Panel> {
    let mut name = label(label_text).font_size(13.0);
    if let Some(tint) = metrics.name_tint {
        name = name.text_color(tint);
    }
    panel()
        .row()
        .width(pct(100.0))
        .height(px(metrics.height))
        .gap(Size {
            width: 10.0,
            height: 0.0,
        })
        .align_items(Align::Center)
        .padding_xy(Size {
            width: metrics.pad_x,
            height: 0.0,
        })
        .background(move || picker_row_fill(highlighted()))
        .hover(|style| style.background(ColorToken::SURFACE_HOVER))
        .corner_radius(ROW_RADIUS)
        .child(icon_circle(icon_name, tint, 26.0))
        .child(
            column()
                .grow(1.0)
                .shrink(1.0)
                .min_width(px(0.0))
                .gap(Size {
                    width: 0.0,
                    height: 2.0,
                })
                .child(name)
                .child(label(description).font_size(11.5).text_color(KAGE_FAINT)),
        )
        .child(tail)
}

/// The fill distinguishes the keyboard selection from the checked value;
/// every other row stays clear so the card shows through.
fn picker_row_fill(highlighted: bool) -> smudge::core::theme::ColorValue {
    if highlighted {
        ColorToken::SURFACE_HOVER.into()
    } else {
        Color::TRANSPARENT.into()
    }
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
/// Rows with a store method behind them write through. Files draws
/// faint and takes no press, because the store has no
/// equivalent of the egui event yet.
pub fn plus_picker(state: &PickerState, close: RwSignal<bool>) -> impl IntoElement {
    let store = Rc::clone(&state.store);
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
            height: 0.0,
        })
        .width(pct(100.0))
        .child(section_label("ATTACH"));
    for item in attachment_rows() {
        let item_close = close.clone();
        let item_text = state.composer_text.clone();
        let item_focus = state.composer_focus.clone();
        let seed = match item.label {
            "Mention" => Some("@"),
            "Commands" => Some("/"),
            _ => None,
        };
        // Files has no store behind it yet, so its row draws faint the
        // way the reference dims a row it cannot answer. It takes no
        // press, like the reference's dead row.
        let metrics = if item.label == "Files" {
            RowMetrics {
                height: PLUS_ROW_H,
                pad_x: 7.0,
                name_tint: Some(KAGE_FAINT),
            }
        } else {
            RowMetrics {
                height: PLUS_ROW_H,
                pad_x: 7.0,
                name_tint: None,
            }
        };
        let mut item_row = panel()
            .width(pct(100.0))
            .height(px(PLUS_ROW_H))
            .padding(px(0.0))
            .role(Role::Button)
            .accessible_label(item.label)
            .activate_on_keys()
            .corner_radius(ROW_RADIUS)
            .child(list_row(
                item.icon,
                ColorToken::TEXT_MUTED,
                item.label,
                item.description,
                || false,
                metrics,
                keycap(item.keycap),
            ));
        if let Some(token) = seed {
            item_row = item_row.cursor(Cursor::Pointer).on_press(move || {
                // Append the token to the draft and put the
                // caret's field in front, as the egui shell
                // seeded its mention and slash rows.
                let mut text = item_text.get().to_string();
                if !text.is_empty() && !text.ends_with(char::is_whitespace) {
                    text.push(' ');
                }
                text.push_str(token);
                item_text.set(smudge::text::TextDocument::from(text.as_str()));
                item_focus.request_focus(None);
                item_close.set(false);
            });
        }
        list = list.child(item_row);
    }
    list = list.child(section_label("MODES"));

    for item in plus_mode_rows(goal_set, plan_on, swarm_on, has_swarm) {
        let store = Rc::clone(&store);
        let close = close.clone();
        let goal_open = state.goal_dialog_open.clone();
        let swarm_open = state.swarm_dialog_open.clone();
        let label = item.label;
        let on = match label {
            "Plan" => plan_on,
            "Swarm" => swarm_on,
            _ => false,
        };
        let tail = if item.keycap.is_empty() {
            row().into_any()
        } else if item.keycap == "on" || item.keycap == "off" {
            onoff_chip(on).into_any()
        } else {
            keycap(item.keycap).into_any()
        };
        let inert = label == "Swarm" && !has_swarm;
        let mut mode_row = panel()
            .width(pct(100.0))
            .height(px(PLUS_ROW_H))
            .padding(px(0.0))
            .role(Role::Button)
            .accessible_label(label)
            .activate_on_keys()
            .disabled(inert)
            .corner_radius(ROW_RADIUS)
            .child(list_row(
                item.icon,
                ColorToken::TEXT_MUTED,
                item.label,
                item.description,
                || false,
                RowMetrics {
                    height: PLUS_ROW_H,
                    pad_x: 7.0,
                    name_tint: inert.then_some(KAGE_FAINT),
                },
                tail,
            ));
        if !inert {
            mode_row = mode_row.cursor(Cursor::Pointer).on_press(move || {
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
                        let mut data = store.borrow_mut();
                        if data.swarm_on() {
                            data.set_option("swarm", "off");
                        } else if data.prefs().confirm_swarm {
                            drop(data);
                            swarm_open.set(true);
                        } else {
                            data.set_option("swarm", "on");
                        }
                    }
                    _ => {}
                }
                close.set(false);
            });
        }
        list = list.child(mode_row);
    }

    card(KAGE_MENU, PLUS_W, "Attach")
        .padding(px(LIST_PAD))
        .gap(Size {
            width: 0.0,
            height: 0.0,
        })
        .child(list)
}

/// The permission mode picker: a search field over the advertised modes,
/// with the active one marked and each row setting the permission.
pub fn mode_picker(state: &PickerState, close: RwSignal<bool>) -> impl IntoElement {
    let store = Rc::clone(&state.store);
    let query = state.picker_query.clone();
    let options = store.borrow().composer_option("mode");
    let active = store.borrow().permission_mode().unwrap_or_default();
    // The highlighted row, moved by the arrow keys and described by the
    // policy grid, so a mode can be previewed before it is applied. It
    // starts on the active mode and follows the first match of a query.
    let hovered = RwSignal::new(0usize);
    let reset_query = query.clone();
    let reset_highlight = hovered.clone();
    let open_on = options
        .as_ref()
        .and_then(|option| option.options.iter().position(|row| row.value == active))
        .unwrap_or_default();
    RenderEffect::new(move || {
        let typed = !picker_query(&reset_query.get()).is_empty();
        reset_highlight.set(if typed { 0 } else { open_on });
    });
    let grid_mode = {
        let hovered = hovered.clone();
        let active = active.clone();
        let options = options.clone();
        let query = query.clone();
        move || {
            let rows = options
                .as_ref()
                .map(|option| mode_rows(&option.options, &picker_query(&query.get())))
                .unwrap_or_default();
            rows.get(hovered.get())
                .map(|row| row.value.clone())
                .unwrap_or_else(|| active.clone())
        }
    };

    // `for_each` keeps the list live: typing in the search field recomputes
    // the rows without rebuilding the field or losing its focus. The list
    // is a column of full-width rows, so they stack vertically. Each row is
    // keyed by its index, so a hover or an arrow key can name the row the
    // policy grid should describe.
    let items_query = query.clone();
    let items_options = options.clone();
    let picked_store = Rc::clone(&store);
    let picked_close = close.clone();
    let picked_focus = state.composer_focus.clone();
    let row_hovered = hovered.clone();
    let list = for_each(
        move || {
            let needle = picker_query(&items_query.get());
            items_options
                .as_ref()
                .map(|option| mode_rows(&option.options, &needle))
                .unwrap_or_default()
                .into_iter()
                .enumerate()
                .collect::<Vec<_>>()
        },
        |(index, choice)| (*index, choice.value.clone()),
        move |(index, choice)| {
            let value = choice.value.clone();
            let name = choice.name.clone();
            let description = choice.description.clone().unwrap_or_default();
            let is_active = value == active;
            let ink = mode_ink(&value);
            let picked = Rc::clone(&picked_store);
            let picked_close = picked_close.clone();
            let picked_focus = picked_focus.clone();
            let icon_name = mode_icon_name(&value);
            let dots_mode = value.clone();
            let row_hover = row_hovered.clone();
            let row_highlight = row_hovered.clone();
            let row_reveal = row_hovered.clone();
            panel()
                .width(pct(100.0))
                .height(px(MODE_ROW_H))
                .padding(px(0.0))
                .role(Role::Button)
                .accessible_label(name.clone())
                .activate_on_keys()
                .corner_radius(ROW_RADIUS)
                .reveal(move || {
                    (row_reveal.get() == index).then(|| Rect::new(0.0, 0.0, 1.0, MODE_ROW_H))
                })
                .child(list_row(
                    icon_name,
                    ink.unwrap_or(ColorToken::TEXT_MUTED),
                    name.clone(),
                    description,
                    move || row_highlight.get() == index,
                    RowMetrics {
                        height: MODE_ROW_H,
                        pad_x: ROW_PAD,
                        name_tint: ink,
                    },
                    row()
                        .gap(Size {
                            width: 10.0,
                            height: 0.0,
                        })
                        .shrink(0.0)
                        .align_items(Align::Center)
                        .child(policy_dots(&dots_mode))
                        .child(panel().width(px(14.0)).child(show(
                            move || is_active,
                            || icon("check", ColorToken::ACCENT, 14.0),
                        ))),
                ))
                .on_hover(move |over| {
                    if over {
                        row_hover.set(index);
                    }
                })
                .cursor(Cursor::Pointer)
                .on_press(move || {
                    picked.borrow_mut().set_permission(&value);
                    picked_close.set(false);
                    picked_focus.request_focus(None);
                })
        },
    )
    .column()
    .gap(Size {
        width: 0.0,
        height: 0.0,
    })
    .width(pct(100.0));

    // The keys the picker answers while its query holds the keyboard: the
    // highlight steps, Enter applies the highlighted row, Escape closes.
    let key_rows = options.clone();
    let key_query = query.clone();
    let key_hovered = hovered.clone();
    let key_store = Rc::clone(&store);
    let key_close = close.clone();
    let key_focus = state.composer_focus.clone();
    let on_key = move |event: &KeyEvent| {
        if !event.pressed {
            return Handled::No;
        }
        if !matches!(
            event.key,
            Key::ArrowUp | Key::ArrowDown | Key::Enter | Key::Escape
        ) {
            return Handled::No;
        }
        let rows = key_rows
            .as_ref()
            .map(|option| mode_rows(&option.options, &picker_query(&key_query.get())))
            .unwrap_or_default();
        match event.key {
            Key::ArrowUp | Key::ArrowDown => {
                let delta = if event.key == Key::ArrowUp { -1 } else { 1 };
                key_hovered.set(step_highlight(key_hovered.get(), rows.len(), delta));
                Handled::Yes
            }
            Key::Enter => {
                if !event.repeat
                    && let Some(row) = rows.get(key_hovered.get())
                {
                    key_store.borrow_mut().set_permission(&row.value);
                    key_close.set(false);
                    key_focus.request_focus(None);
                }
                Handled::Yes
            }
            Key::Escape => {
                key_close.set(false);
                key_focus.request_focus(None);
                Handled::Yes
            }
            _ => Handled::No,
        }
    };

    let policy = for_each(
        move || vec![grid_mode()],
        String::clone,
        move |mode| {
            let mut grid = grid([Track::Fr(1.0), Track::Fr(1.0), Track::Fr(1.0)])
                .width(pct(100.0))
                .gap(Size {
                    width: 8.0,
                    height: 10.0,
                });
            for (kind, word, tint) in policy_grid(&mode) {
                grid = grid.child(
                    column()
                        .gap(Size {
                            width: 0.0,
                            height: 2.0,
                        })
                        .child(label(kind).font_size(10.5).text_color(KAGE_FAINT))
                        .child(
                            label(word)
                                .font_size(12.0)
                                .font_family(FontFamily::Monospace)
                                .text_color(tint),
                        ),
                );
            }
            grid
        },
    )
    .width(pct(100.0));

    card(KAGE_BG, MODE_W, "Permission mode")
        .font_size(13.0)
        .gap(Size {
            width: 0.0,
            height: 0.0,
        })
        .child(search_field_with_tail(
            query.clone(),
            "Permission mode",
            keycap("Shift Tab"),
            on_key,
        ))
        .child(separator().background(KAGE_SUBTLE))
        .child(
            scroll(
                column()
                    .gap(Size {
                        width: 0.0,
                        height: 0.0,
                    })
                    .width(pct(100.0))
                    .padding_xy(Size {
                        width: LIST_PAD,
                        height: 0.0,
                    })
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
                        || {
                            label("No modes match")
                                .font_size(12.0)
                                .padding_xy(Size {
                                    width: ROW_PAD,
                                    height: 12.0,
                                })
                                .text_color(KAGE_FAINT)
                        },
                    )),
            )
            .max_height(px(MODE_LIST_H)),
        )
        .child(separator().background(KAGE_SUBTLE))
        .child(
            column()
                .gap(Size {
                    width: 0.0,
                    height: 8.0,
                })
                .padding(px(12.0))
                .background(KAGE_FILL)
                .corner_radii(Corners {
                    top_left: 0.0,
                    top_right: 0.0,
                    bottom_right: CARD_RADIUS,
                    bottom_left: CARD_RADIUS,
                })
                .child(policy)
                .child(label(POLICY_NOTE).font_size(11.5).text_color(KAGE_MUTED)),
        )
}

/// One thinking level of the picker's foot.
#[derive(Clone, PartialEq, Eq, Hash)]
struct ThinkingLevel {
    value: String,
    label: String,
    on: bool,
    /// Whether the current model accepts the level.
    enabled: bool,
}

/// The segment that picks `level`.
fn thinking_segment(store: &Rc<StoreCell>, level: ThinkingLevel) -> impl IntoElement + use<> {
    let ink = if level.on {
        KAGE_INK_STRONG
    } else if level.enabled {
        KAGE_MUTED
    } else {
        KAGE_FAINT
    };
    let segment = button("")
        .grow(1.0)
        .height(px(24.0))
        .padding(px(0.0))
        .justify_content(Justify::Center)
        .align_items(Align::Center)
        .background(if level.on { KAGE_RAISED } else { KAGE_FILL })
        .corner_radius(6.0)
        .accessible_label(level.label.clone())
        .accessible_selected(move || level.on)
        .child(label(level.label).font_size(12.0).text_color(ink));
    if !level.enabled || level.on {
        return segment;
    }
    let store = Rc::clone(store);
    segment.cursor(Cursor::Pointer).on_press(move || {
        store.borrow_mut().set_option("thinking", &level.value);
    })
}

/// One row of the model list with what the store says about it now.
struct ModelLine {
    choice: ModelPickerRow,
    header: bool,
    current: bool,
    starred: bool,
}

/// The current value of the composer option `id`, or nothing without one.
fn current_value(store: &crate::store::Store, id: &str) -> String {
    store
        .composer_option(id)
        .map(|option| option.current_value)
        .unwrap_or_default()
}

/// The model picker: the option's values plus the catalog, with a search
/// field, a provider tile, a star toggle per row and a thinking foot. It
/// follows the store while it is open, so a star, a thinking level and a
/// provider added elsewhere show at once.
pub fn model_picker(state: &PickerState, close: RwSignal<bool>) -> impl IntoElement {
    let store = Rc::clone(&state.store);
    let query = state.picker_query.clone();

    let model_choices = {
        let query = query.clone();
        let store = Rc::clone(&store);
        let tick = state.tick.clone();
        move || {
            tick.get();
            let data = store.borrow();
            let catalog = if data.active_external_agent().is_some() {
                None
            } else {
                data.models()
            };
            let starred: Vec<String> = data.prefs().starred_models.iter().cloned().collect();
            model_rows(
                data.composer_option("model").as_ref(),
                catalog,
                &starred,
                &picker_query(&query.get()),
            )
        }
    };
    let highlight = RwSignal::new(0usize);
    {
        let query = query.clone();
        let choices = model_choices.clone();
        let store = Rc::clone(&store);
        let highlight = highlight.clone();
        let shown = Memo::new(move || {
            let ids: Vec<String> = choices().into_iter().map(|row| row.id).collect();
            (query.get(), ids)
        });
        RenderEffect::new(move || {
            let (query, ids) = shown.get();
            let current = current_value(&store.borrow(), "model");
            let at = if query.is_empty() {
                ids.iter().position(|id| *id == current).unwrap_or(0)
            } else {
                0
            };
            highlight.set(at);
        });
    }
    let on_key = {
        let choices = model_choices.clone();
        let highlight = highlight.clone();
        let store = Rc::clone(&store);
        let close = close.clone();
        let focus = state.composer_focus.clone();
        move |event: &KeyEvent| {
            if !event.pressed {
                return Handled::No;
            }
            match event.key {
                Key::ArrowUp | Key::ArrowDown => {
                    let delta = if event.key == Key::ArrowUp { -1 } else { 1 };
                    highlight.set(step_highlight(highlight.get(), choices().len(), delta));
                }
                Key::Enter => {
                    if !event.repeat
                        && let Some(row) = choices().get(highlight.get())
                    {
                        store.borrow_mut().set_option("model", &row.id);
                        close.set(false);
                        focus.request_focus(None);
                    }
                }
                Key::Escape => {
                    close.set(false);
                    focus.request_focus(None);
                }
                _ => return Handled::No,
            }
            Handled::Yes
        }
    };

    let choose_store = Rc::clone(&store);
    let rows_store = Rc::clone(&store);
    let rows_close = close.clone();
    let rows_focus = state.composer_focus.clone();
    let empty_choices = model_choices.clone();
    let foot_choices = model_choices.clone();
    let line_store = Rc::clone(&store);
    let list = for_each(
        move || {
            let mut seen = std::collections::HashSet::new();
            let choices = model_choices();
            let data = line_store.borrow();
            let current = current_value(&data, "model");
            let starred = &data.prefs().starred_models;
            choices
                .into_iter()
                .enumerate()
                .map(|(index, choice)| {
                    let line = ModelLine {
                        header: seen.insert(choice.group.clone()),
                        current: choice.id == current,
                        starred: starred.contains(&choice.id),
                        choice,
                    };
                    (index, line)
                })
                .collect::<Vec<_>>()
        },
        |(index, line)| {
            (
                *index,
                line.choice.id.clone(),
                line.choice.context,
                (line.header, line.current, line.starred),
            )
        },
        move |(index, line)| {
            let ModelLine {
                choice,
                header,
                current: is_current,
                starred: is_starred,
            } = line;
            let id = choice.id.clone();
            let name = choice.name.clone();
            let mut detail = model_short_id(&id).to_owned();
            if choice.images {
                detail.push_str(" \u{b7} reads images");
            }
            let tile = provider_tile(&choice.provider);
            let provider_header = choice.group.to_uppercase();
            let cost = choice
                .cost
                .map(|(input, output)| format!("${input:.1}/${output:.1}"));
            let window = choice.context.map(window_size);
            let star_store = Rc::clone(&rows_store);
            let star_id = id.clone();
            let choose_store = Rc::clone(&choose_store);
            let choose_close = rows_close.clone();
            let choose_focus = rows_focus.clone();
            let row_highlight = highlight.clone();
            let row_reveal = highlight.clone();
            let hover_highlight = highlight.clone();
            let star_name = star_label(&name, is_starred);
            let row = panel()
                .width(pct(100.0))
                .height(px(MODEL_ROW_H))
                .padding(px(0.0))
                .role(Role::Button)
                .accessible_label(name.clone())
                .activate_on_keys()
                .corner_radius(ROW_RADIUS)
                .reveal(move || {
                    (row_reveal.get() == index).then(|| Rect::new(0.0, 0.0, 1.0, MODEL_ROW_H))
                })
                .on_hover(move |over| {
                    if over {
                        hover_highlight.set(index);
                    }
                })
                .child(
                    panel()
                        .row()
                        .width(pct(100.0))
                        .height(px(MODEL_ROW_H))
                        .gap(Size {
                            width: 10.0,
                            height: 0.0,
                        })
                        .align_items(Align::Center)
                        .padding_xy(Size {
                            width: ROW_PAD,
                            height: 0.0,
                        })
                        .background(move || picker_row_fill(row_highlight.get() == index))
                        .hover(|style| style.background(ColorToken::SURFACE_HOVER))
                        .corner_radius(ROW_RADIUS)
                        .child(
                            panel()
                                .width(px(22.0))
                                .height(px(22.0))
                                .align_items(Align::Center)
                                .justify_content(Justify::Center)
                                .background(KAGE_FILL)
                                .corner_radius(6.0)
                                .child(
                                    label(tile)
                                        .font_size(10.0)
                                        .font_family(FontFamily::Monospace)
                                        .text_color(KAGE_MUTED),
                                ),
                        )
                        .child(
                            column()
                                .grow(1.0)
                                .shrink(1.0)
                                .min_width(px(0.0))
                                .gap(Size {
                                    width: 0.0,
                                    height: 2.0,
                                })
                                .child(
                                    row()
                                        .gap(Size {
                                            width: 4.0,
                                            height: 0.0,
                                        })
                                        .align_items(Align::Center)
                                        .child(
                                            label(name.clone())
                                                .font_size(13.0)
                                                .max_lines(Some(1))
                                                .shrink(1.0),
                                        )
                                        .child(show(
                                            move || is_current,
                                            || icon("check", ColorToken::ACCENT, 13.0),
                                        )),
                                )
                                .child(
                                    label(detail)
                                        .font_size(11.0)
                                        .font_family(FontFamily::Monospace)
                                        .text_color(KAGE_FAINT)
                                        .max_lines(Some(1)),
                                ),
                        )
                        .child(
                            panel()
                                .width(px(20.0))
                                .height(px(20.0))
                                .shrink(0.0)
                                .align_items(Align::Center)
                                .justify_content(Justify::Center)
                                .padding(px(0.0))
                                .background(Color::TRANSPARENT)
                                .role(Role::Button)
                                .accessible_label(star_name)
                                .child(icon(
                                    if is_starred { "star-fill" } else { "star" },
                                    if is_starred { KAGE_WARN } else { KAGE_GHOST },
                                    12.0,
                                ))
                                .cursor(Cursor::Pointer)
                                .on_press(move || star_store.borrow_mut().toggle_star(&star_id)),
                        )
                        .children(cost.map(|cost| {
                            label(cost)
                                .shrink(0.0)
                                .max_lines(Some(1))
                                .font_size(11.0)
                                .font_family(FontFamily::Monospace)
                                .text_color(KAGE_FAINT)
                        }))
                        .children(window.map(|window| {
                            panel()
                                .padding_xy(Size {
                                    width: 6.0,
                                    height: 3.0,
                                })
                                .background(KAGE_FILL)
                                .corner_radius(5.0)
                                .child(
                                    label(window)
                                        .font_size(10.5)
                                        .font_family(FontFamily::Monospace)
                                        .text_color(KAGE_MUTED),
                                )
                        })),
                )
                .cursor(Cursor::Pointer)
                .on_press(move || {
                    choose_store.borrow_mut().set_option("model", &id);
                    choose_close.set(false);
                    choose_focus.request_focus(None);
                });
            column()
                .gap(Size {
                    width: 0.0,
                    height: 0.0,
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
    .gap(Size {
        width: 0.0,
        height: 0.0,
    })
    .width(pct(100.0));

    let loading_store = Rc::clone(&store);
    let empty = show(
        move || empty_choices().is_empty(),
        move || {
            let data = loading_store.borrow();
            let option = data.composer_option("model");
            let none = option
                .as_ref()
                .is_some_and(|option| option.options.is_empty())
                && data.models().is_none_or(<[_]>::is_empty);
            label(if none {
                "There is no model yet. Add a provider to get one."
            } else if data.models().is_none() && option.is_none() {
                "Loading models..."
            } else {
                "No models match"
            })
            .font_size(13.0)
            .text_color(KAGE_FAINT)
            .padding(px(14.0))
        },
    );

    // The thinking foot: two side-by-side segments, a note and a button.
    let levels_store = Rc::clone(&store);
    let think_row = for_each(
        move || {
            let choices = foot_choices();
            let data = levels_store.borrow();
            let model = current_value(&data, "model");
            let Some(option) = data.composer_option("thinking") else {
                return Vec::new();
            };
            option
                .options
                .iter()
                .map(|choice| ThinkingLevel {
                    on: choice.value == option.current_value,
                    enabled: choice.value == "default"
                        || level_accepted(&choices, &model, &choice.value),
                    label: level_label(choice),
                    value: choice.value.clone(),
                })
                .collect()
        },
        ThinkingLevel::clone,
        move |level| thinking_segment(&store, level),
    )
    .row()
    .width(pct(100.0))
    .gap(Size {
        width: 2.0,
        height: 0.0,
    });
    let manage_close = close.clone();
    let manage_settings = state.settings_open.clone();
    let manage_section = state.settings_section.clone();
    let manage = button("")
        .align_self(Align::Start)
        .padding_xy(Size {
            width: 9.0,
            height: 5.0,
        })
        .background(KAGE_FILL)
        .corner_radius(8.0)
        .accessible_label("Manage providers")
        .child(
            row()
                .gap(Size {
                    width: 6.0,
                    height: 0.0,
                })
                .align_items(Align::Center)
                .child(icon("settings", KAGE_MUTED, 12.0))
                .child(label("Manage providers").font_size(12.0)),
        )
        .cursor(Cursor::Pointer)
        .on_press(move || {
            manage_close.set(false);
            // The provider rows and their forms live on the Providers page.
            manage_section.set(2);
            manage_settings.set(true);
        });

    card(KAGE_BG, MODEL_W, "Models")
        .padding(px(LIST_PAD))
        .gap(Size {
            width: 0.0,
            height: 0.0,
        })
        .child(search_field_with_tail(
            query,
            "Search models...",
            row(),
            on_key,
        ))
        .child(separator().background(KAGE_SUBTLE))
        .child(
            scroll(
                column()
                    .gap(Size {
                        width: 0.0,
                        height: 0.0,
                    })
                    .width(pct(100.0))
                    .padding_xy(Size {
                        width: LIST_PAD,
                        height: 0.0,
                    })
                    .child(list)
                    .child(empty),
            )
            .max_height(px(PICKER_LIST_H)),
        )
        .child(separator().background(KAGE_SUBTLE))
        .child(
            column()
                .gap(Size {
                    width: 0.0,
                    height: 8.0,
                })
                .padding(px(12.0))
                .child(
                    row()
                        .gap(Size {
                            width: 8.0,
                            height: 0.0,
                        })
                        .align_items(Align::Center)
                        .child(icon("lightbulb", KAGE_MUTED, 12.0))
                        .child(
                            label("Thinking level")
                                .font_size(12.0)
                                .text_color(KAGE_MUTED),
                        ),
                )
                .child(think_row)
                .child(label(CACHE_NOTE).font_size(11.0).text_color(KAGE_FAINT))
                .child(manage),
        )
}

/// The rows of `choices` whose label or detail match `query`, each with its
/// place among the matches and its place in `choices`.
fn matching_choices(choices: &[SelectChoice], query: &str) -> Vec<(usize, usize, SelectChoice)> {
    let needle = picker_query(query);
    choices
        .iter()
        .enumerate()
        .filter(|(_, choice)| {
            choice.label.to_lowercase().contains(&needle)
                || choice.detail.to_lowercase().contains(&needle)
        })
        .enumerate()
        .map(|(position, (index, choice))| (position, index, choice.clone()))
        .collect()
}

/// The card of a package's select dialog: the title over a search field and
/// the matching rows. Picking one hands its value to `answer`.
pub(super) fn choice_picker(
    title: &str,
    choices: Vec<SelectChoice>,
    answer: impl Fn(serde_json::Value) + Clone + 'static,
) -> Element<Panel> {
    let query = RwSignal::new(String::new());
    let highlighted = RwSignal::new(0usize);
    let matches = {
        let query = query.clone();
        move || matching_choices(&choices, &query.get())
    };
    let reset_query = query.clone();
    let reset_highlight = highlighted.clone();
    RenderEffect::new(move || {
        let _ = reset_query.get();
        reset_highlight.set(0);
    });

    let on_key = {
        let matches = matches.clone();
        let highlighted = highlighted.clone();
        let answer = answer.clone();
        move |event: &KeyEvent| {
            if !event.pressed {
                return Handled::No;
            }
            let delta = match event.key {
                Key::ArrowUp => -1,
                Key::ArrowDown => 1,
                Key::Enter => {
                    if !event.repeat
                        && let Some((_, _, choice)) = matches().get(highlighted.get())
                    {
                        answer(choice.value.clone());
                    }
                    return Handled::Yes;
                }
                _ => return Handled::No,
            };
            highlighted.set(step_highlight(highlighted.get(), matches().len(), delta));
            Handled::Yes
        }
    };

    let empty = {
        let matches = matches.clone();
        show(
            move || matches().is_empty(),
            || {
                label("Nothing matches")
                    .font_size(13.0)
                    .text_color(KAGE_FAINT)
                    .padding(px(14.0))
            },
        )
    };
    let list = for_each(
        matches,
        |(position, index, _)| (*position, *index),
        move |(position, _, choice)| {
            let SelectChoice {
                label: name,
                detail,
                value,
            } = choice;
            let answer = answer.clone();
            let row_fill = highlighted.clone();
            let row_reveal = highlighted.clone();
            let height = if detail.is_empty() { 35.0 } else { 47.5 };
            let mut text = column()
                .grow(1.0)
                .min_width(px(0.0))
                .child(label(name.clone()).font_size(13.0).max_lines(Some(1)));
            if !detail.is_empty() {
                text = text.child(
                    label(detail)
                        .font_size(12.0)
                        .text_color(ColorToken::TEXT_MUTED)
                        .max_lines(Some(1)),
                );
            }
            row()
                .width(pct(100.0))
                .height(px(height))
                .align_items(Align::Center)
                .padding_xy(Size {
                    width: ROW_PAD,
                    height: 0.0,
                })
                .corner_radius(ROW_RADIUS)
                .background(move || picker_row_fill(row_fill.get() == position))
                .hover(|style| style.background(ColorToken::SURFACE_HOVER))
                .reveal(move || {
                    (row_reveal.get() == position).then(|| Rect::new(0.0, 0.0, 1.0, height))
                })
                .role(Role::Button)
                .accessible_label(name)
                .child(text)
                .cursor(Cursor::Pointer)
                .on_press(move || answer(value.clone()))
        },
    )
    .column()
    .width(pct(100.0));

    card(KAGE_BG, MODE_W, title.to_owned())
        .font_size(13.0)
        .max_width(pct(94.0))
        .child(
            label(title.to_owned())
                .font_size(13.0)
                .font_weight(600)
                .text_color(KAGE_INK_STRONG)
                .padding_edges(smudge::core::style::Edges {
                    top: 12.0,
                    right: 14.0,
                    bottom: 2.0,
                    left: 14.0,
                }),
        )
        .child(search_field_with_tail(
            query,
            "Search...",
            keycap("Esc"),
            on_key,
        ))
        .child(separator().background(KAGE_SUBTLE))
        .child(
            scroll(
                column()
                    .width(pct(100.0))
                    .padding(px(LIST_PAD))
                    .child(list)
                    .child(empty),
            )
            .max_height(px(PICKER_LIST_H)),
        )
}

/// The owned handles an overlay builder needs, cloned out of [`AppState`]
/// so the builder can live for the whole app.
#[derive(Clone)]
pub struct PickerState {
    /// The store behind every row.
    pub store: Rc<StoreCell>,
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
    /// The composer draft, seeded by the Mention and Commands rows.
    pub composer_text: RwSignal<smudge::text::TextDocument>,
    /// The composer's focus destination, so a seeded token lands in it.
    pub composer_focus: smudge::core::element::FocusTarget,
    /// The settings dialog's visibility, opened by Manage providers.
    pub settings_open: RwSignal<bool>,
    /// The settings section it opens on.
    pub settings_section: RwSignal<usize>,
    /// Moves whenever the store does, so an open picker follows it.
    pub tick: RwSignal<u64>,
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
            composer_text: state.composer_text.clone(),
            composer_focus: state.composer_focus.clone(),
            settings_open: state.settings_open.clone(),
            settings_section: state.settings_section.clone(),
            tick: state.engine_tick.clone(),
        }
    }
}

/// What the model pill says before any provider gives kage a model.
const NO_MODEL: &str = "No model";

/// The model pill's label: the option's value for the current model, its
/// name from the catalog, or the last path segment of the value.
#[must_use]
pub fn model_pill_label(
    option: Option<&SessionConfigOption>,
    catalog: Option<&[ModelProvider]>,
    thinking: Option<&str>,
) -> String {
    let Some(option) = option else {
        return NO_MODEL.to_owned();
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
                NO_MODEL.to_owned()
            } else {
                tail.to_owned()
            }
        });
    match thinking {
        Some(level) if !level.is_empty() => {
            let shown = if level == "default" { "auto" } else { level };
            format!("{name} \u{b7} {shown}")
        }
        _ => name,
    }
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
                PermissionMode::default().label().to_owned()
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
