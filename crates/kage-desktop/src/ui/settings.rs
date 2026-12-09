//! The settings dialog: a nav column of ten sections and one page at a time.
//!
//! The dialog reads and writes the store through the same APIs the shell
//! uses elsewhere. Client-only choices live in [`crate::prefs`] and are
//! written to disk on change; everything about the engine is read from the
//! store's snapshots and says "unknown" where the engine reported nothing.
//!
//! The dialog's pages are pure views. A press borrows the store, calls one
//! method and updates the signals the page reads, so no borrow survives a
//! frame.

use std::cell::{Cell, RefCell};
use std::collections::HashMap;
use std::rc::Rc;
use std::time::Duration;

use smudge::core::element::{Placement, Value};
use smudge::core::input::{Drag, Handled, Key, PointerButton};
use smudge::core::path::Dash;
use smudge::core::semantics::{Checked, Role, ValueRange};
use smudge::core::style::{Edges, Length};
use smudge::core::theme::ColorValue;
use smudge::core::timer::{TimerHandle, after_cancellable, every};
use smudge::core::window::Cursor;
use smudge::prelude::*;
use smudge::text::{FontFamily, GenericFamily, TextAlign};
use smudge::widgets::ImageExt;

use super::StoreCell;
use super::kage_palette::{
    KAGE_ACCENT, KAGE_ACCENT_SOFT, KAGE_BG, KAGE_DANGER, KAGE_DANGER_BD, KAGE_DANGER_SOFT,
    KAGE_FAINT, KAGE_FILL, KAGE_FILL_HOVER, KAGE_INK, KAGE_INK_STRONG, KAGE_LINE, KAGE_LINE_STRONG,
    KAGE_MUTED, KAGE_OK, KAGE_OK_BD, KAGE_OK_SOFT, KAGE_RAISED, KAGE_SELECTED, KAGE_SIDEBAR,
    KAGE_SUBTLE, KAGE_SUNKEN, KAGE_WARN, KAGE_WARN_BD, KAGE_WARN_SOFT,
};
use crate::prefs::Prefs;
use crate::theme::ThemeChoice;
#[cfg(not(target_arch = "wasm32"))]
use crate::transport::stdio::engine_program;

mod directory;

use super::brand;
use super::bridge::{AppState, McpRow, OptionRow, PluginRow, ProviderRow, ToolRuleRow};
#[cfg(not(target_arch = "wasm32"))]
use super::images;

/// One provider logo slot: loading, fetched, or known missing.
#[derive(Clone)]
pub enum ProviderLogo {
    /// A fetch is running.
    Loading,
    /// The catalog's SVG, decoded and ready to draw.
    Ready(smudge::image::ImageSource),
    /// The catalog answered with nothing usable.
    Failed,
}

/// The ten sections, in nav order.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Section {
    /// Theme and input behavior.
    General,
    /// The engine's agent and session options.
    Agents,
    /// The providers and their models.
    Providers,
    /// The MCP servers and their status.
    Mcp,
    /// The permission mode and the tool rules.
    Permissions,
    /// The plugin directory and grants.
    Plugins,
    /// The link to the engine.
    Connection,
    /// The shortcut table.
    Keyboard,
    /// Sessions taken out of the sidebar.
    Archived,
    /// The engine and protocol versions.
    About,
}

impl Section {
    /// Every section, in nav order.
    pub const ALL: [Section; 10] = [
        Section::General,
        Section::Agents,
        Section::Providers,
        Section::Mcp,
        Section::Permissions,
        Section::Plugins,
        Section::Connection,
        Section::Keyboard,
        Section::Archived,
        Section::About,
    ];

    /// The nav label and page title.
    #[must_use]
    pub fn label(self) -> &'static str {
        match self {
            Section::General => "General",
            Section::Agents => "Agent & Sessions",
            Section::Providers => "Model Providers",
            Section::Mcp => "MCP Servers",
            Section::Permissions => "Permissions",
            Section::Plugins => "Plugins",
            Section::Connection => "Connection",
            Section::Keyboard => "Keyboard",
            Section::Archived => "Archived Sessions",
            Section::About => "About",
        }
    }

    fn icon(self) -> &'static str {
        match self {
            Section::General => include_str!("../../assets/icons/settings-2.svg"),
            Section::Agents => include_str!("../../assets/icons/bot.svg"),
            Section::Providers => include_str!("../../assets/icons/zap.svg"),
            Section::Mcp => include_str!("../../assets/icons/server.svg"),
            Section::Permissions => include_str!("../../assets/icons/shield-check.svg"),
            Section::Plugins => include_str!("../../assets/icons/layout-dashboard.svg"),
            Section::Connection => include_str!("../../assets/icons/network.svg"),
            Section::Keyboard => include_str!("../../assets/icons/command.svg"),
            Section::Archived => include_str!("../../assets/icons/archive.svg"),
            Section::About => include_str!("../../assets/icons/info.svg"),
        }
    }

    /// The section at a nav index, clamped to the list.
    #[must_use]
    pub fn at(index: usize) -> Self {
        Self::ALL[index.min(Self::ALL.len() - 1)]
    }

    /// Whether opening this section asks the engine for a fresh snapshot.
    #[must_use]
    pub fn reads_config(self) -> bool {
        matches!(
            self,
            Section::Agents
                | Section::Providers
                | Section::Mcp
                | Section::Permissions
                | Section::Plugins
        )
    }
}

/// One theme card on the General page.
///
/// The colors are the preview's, not the live palette: a card shows the
/// theme it offers even while another theme is drawing the dialog.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ThemeSwatch {
    /// The stored theme name, or "system".
    pub name: &'static str,
    /// The label under the card.
    pub label: &'static str,
    /// Whether the preview is a dark surface.
    pub dark: bool,
    /// Whether the preview combines a dark rail and a light canvas, as System
    /// does.
    pub split: bool,
    /// The preview's main surface.
    pub bg: Color,
    /// The preview's sidebar strip.
    pub sidebar: Color,
    /// The preview's accent bar: orange for kage, blue for Kimi.
    pub accent: Color,
}

/// The five theme cards, in the order the General page draws them.
pub const THEME_SWATCHES: [ThemeSwatch; 5] = [
    ThemeSwatch {
        name: "system",
        label: "System",
        dark: true,
        split: true,
        bg: Color::rgb(247, 245, 249),
        sidebar: Color::rgb(15, 14, 19),
        accent: Color::rgb(242, 166, 90),
    },
    ThemeSwatch {
        name: "kage-shadow",
        label: "kage shadow",
        dark: true,
        split: false,
        bg: Color::rgb(23, 21, 29),
        sidebar: Color::rgb(15, 14, 19),
        accent: Color::rgb(242, 166, 90),
    },
    ThemeSwatch {
        name: "kage-dawn",
        label: "kage dawn",
        dark: false,
        split: false,
        bg: Color::rgb(239, 236, 243),
        sidebar: Color::rgb(247, 245, 249),
        accent: Color::rgb(168, 88, 15),
    },
    ThemeSwatch {
        name: "kimi-dark",
        label: "Kimi dark",
        dark: true,
        split: false,
        bg: Color::rgb(31, 31, 31),
        sidebar: Color::rgb(18, 18, 18),
        accent: Color::rgb(26, 136, 255),
    },
    ThemeSwatch {
        name: "kimi-light",
        label: "Kimi light",
        dark: false,
        split: false,
        bg: Color::rgb(245, 245, 245),
        sidebar: Color::rgb(255, 255, 255),
        accent: Color::rgb(23, 131, 255),
    },
];

/// The choices the System picks offer, in menu order.
pub const SYSTEM_THEME_CHOICES: [&str; 4] = ["kage shadow", "kage dawn", "Kimi dark", "Kimi light"];

/// The stored names of [`SYSTEM_THEME_CHOICES`], in the same order.
pub const SYSTEM_THEME_NAMES: [&str; 4] = ["kage-shadow", "kage-dawn", "kimi-dark", "kimi-light"];

/// The swatch behind the choice at `index`, for the select's trigger.
#[must_use]
pub fn system_theme_swatch(index: usize) -> ThemeSwatch {
    THEME_SWATCHES[(index + 1).min(THEME_SWATCHES.len() - 1)]
}

/// The name a pick of `index` stores for the mode `dark`: the empty
/// string when it is the mode's own kage theme, which clears the pick,
/// else the theme's stored name.
#[must_use]
pub fn system_theme_pick(dark: bool, index: usize) -> String {
    let name = SYSTEM_THEME_NAMES[index.min(SYSTEM_THEME_NAMES.len() - 1)];
    if name == if dark { "kage-shadow" } else { "kage-dawn" } {
        String::new()
    } else {
        name.to_owned()
    }
}

/// The index the stored `ui.theme_dark` or `ui.theme_light` value starts
/// the pick on: the mode's own kage theme for the empty string or for
/// nothing stored, else the named theme.
#[must_use]
pub fn system_theme_index(dark: bool, stored: Option<&str>) -> usize {
    let fallback = usize::from(!dark);
    match stored {
        Some("") | None => fallback,
        Some(name) => SYSTEM_THEME_NAMES
            .iter()
            .position(|known| *known == name)
            .unwrap_or(fallback),
    }
}

/// The trigger and menu of one System theme pick: the trigger leads with
/// the picked theme's swatch and the menu rows lead with their own, with
/// a check on the picked row, as the reference's select drew them.
fn theme_select_control(name: &'static str, selected: RwSignal<usize>) -> AnyElement {
    let labels = SYSTEM_THEME_CHOICES.map(str::to_owned).to_vec();
    select_control(name, labels, selected, Some(system_theme_swatch))
}

/// A dropdown over `labels` that writes the picked index into `selected`.
/// With `swatch`, the trigger and each menu row lead with that index's
/// theme swatch. The menu marks the picked row with a check.
fn select_control(
    name: &str,
    labels: Vec<String>,
    selected: RwSignal<usize>,
    swatch: Option<fn(usize) -> ThemeSwatch>,
) -> AnyElement {
    let labels: Rc<[String]> = labels.into();
    let open = RwSignal::new(false);
    let trigger_open = open.clone();
    let toggle = move || trigger_open.update(|shown| *shown = !*shown);
    let trigger_label = selected.clone();
    let trigger_labels = Rc::clone(&labels);
    let menu_open = open.clone();
    let menu_selected = selected.clone();
    let menu_close = open.clone();
    let border_open = open.clone();
    let mut trigger = panel()
        .width(px(SELECT_WIDTH))
        .height(px(32.0))
        .shrink(0.0)
        .padding_xy(Size {
            width: 10.0,
            height: 0.0,
        })
        .align_items(Align::Center)
        .gap(Size {
            width: 8.0,
            height: 0.0,
        })
        .background(ColorToken::SURFACE)
        .border(1.0)
        .border_color(move || {
            ColorValue::from(if border_open.get() {
                KAGE_ACCENT
            } else {
                KAGE_LINE
            })
        })
        .corner_radius(8.0)
        .role(Role::ComboBox)
        .accessible_label(name.to_owned())
        .accessible_expanded(move || open.get())
        .cursor(Cursor::Pointer)
        .on_press(toggle);
    if let Some(swatch) = swatch {
        let picked = selected.clone();
        trigger = trigger.child(theme_chip(move || swatch(picked.get())));
    }
    trigger
        .child(
            label(move || {
                let index = trigger_label.get();
                trigger_labels.get(index).cloned().unwrap_or_default()
            })
            .text_size(12.5)
            .text_color(ColorToken::TEXT),
        )
        .child(spacer().grow(1.0))
        .child(
            image(brand::icon_image("chevron-down"))
                .tint(ColorToken::TEXT_MUTED)
                .width(px(12.0))
                .height(px(12.0)),
        )
        .overlay(menu_open, Placement::Below, move || {
            let close = menu_close.clone();
            let menu_selected = menu_selected.clone();
            let labels = Rc::clone(&labels);
            let count = labels.len();
            column()
                .width(px(SELECT_WIDTH))
                .padding(px(4.0))
                .background(ColorToken::SURFACE)
                .border(1.0)
                .border_color(KAGE_LINE)
                .corner_radius(10.0)
                .child(
                    for_each(
                        move || (0..count).collect::<Vec<_>>(),
                        |index: &usize| index.to_string(),
                        move |index: usize| {
                            let close = close.clone();
                            let picked = menu_selected.clone();
                            let shown = menu_selected.clone();
                            let checked = menu_selected.clone();
                            let fill = menu_selected.clone();
                            let text = labels[index].clone();
                            let mut item = panel()
                                .width(pct(100.0))
                                .height(px(32.0))
                                .padding_xy(Size {
                                    width: 8.0,
                                    height: 0.0,
                                })
                                .align_items(Align::Center)
                                .gap(Size {
                                    width: 8.0,
                                    height: 0.0,
                                })
                                .corner_radius(6.0)
                                .background(move || {
                                    if fill.get() == index {
                                        ColorValue::from(KAGE_SELECTED)
                                    } else {
                                        ColorValue::Literal(Color::TRANSPARENT)
                                    }
                                })
                                .hover(|patch| patch.background(ColorToken::SURFACE_HOVER))
                                .role(Role::ListBoxOption)
                                .accessible_label(text.clone())
                                .accessible_selected(move || checked.get() == index)
                                .cursor(Cursor::Pointer)
                                .on_press(move || {
                                    picked.set(index);
                                    close.set(false);
                                });
                            if let Some(swatch) = swatch {
                                item = item.child(theme_chip(move || swatch(index)));
                            }
                            item.child(label(text).text_size(12.5).text_color(ColorToken::TEXT))
                                .child(spacer().grow(1.0))
                                .child(show(
                                    move || shown.get() == index,
                                    || {
                                        image(brand::icon_image("check"))
                                            .tint(ColorToken::ACCENT)
                                            .width(px(13.0))
                                            .height(px(13.0))
                                    },
                                ))
                        },
                    )
                    .column()
                    .gap(Size {
                        width: 0.0,
                        height: 0.0,
                    }),
                )
        })
        .into_any()
}

/// The width of a [`select_control`]'s trigger and menu.
const SELECT_WIDTH: f32 = 220.0;

/// The most choices an engine option shows as segments. Longer lists
/// take a [`select_control`], so the row keeps room for its description.
const MAX_SEGMENTS: usize = 4;

/// The fixed width of a [`number_stepper`], wide enough for a value with
/// its unit, such as `131072 tokens`, so every stepper lines up.
const STEPPER_WIDTH: f32 = 150.0;

/// The 26x16 swatch of one theme: its sidebar strip beside its background
/// with a dot of its accent, as the reference painted its swatches.
fn theme_chip(swatch: impl Fn() -> ThemeSwatch + Clone + 'static) -> Element<Panel> {
    let bg = {
        let swatch = swatch.clone();
        move || ColorValue::from(swatch().bg)
    };
    let rail = {
        let swatch = swatch.clone();
        move || ColorValue::from(swatch().sidebar)
    };
    let accent = move || ColorValue::from(swatch().accent);
    panel()
        .shrink(0.0)
        .width(px(26.0))
        .height(px(16.0))
        .corner_radius(4.0)
        .clip(true)
        .background(bg)
        .border(1.0)
        .border_color(ColorToken::BORDER)
        .child(
            row()
                .width(pct(100.0))
                .height(pct(100.0))
                .child(panel().width(px(9.0)).height(pct(100.0)).background(rail))
                .child(
                    panel()
                        .grow(1.0)
                        .height(pct(100.0))
                        .align_items(Align::Center)
                        .justify_content(Justify::Center)
                        .child(
                            panel()
                                .width(px(6.0))
                                .height(px(6.0))
                                .corner_radius(3.0)
                                .background(accent),
                        ),
                ),
        )
}

/// The theme choices the General page offers, in card order.
#[must_use]
pub fn theme_choices() -> [String; 5] {
    THEME_SWATCHES.map(|swatch| swatch.label.to_owned())
}

/// The stored names of the theme choices, in the same order.
#[must_use]
pub fn theme_names() -> [String; 5] {
    THEME_SWATCHES.map(|swatch| swatch.name.to_owned())
}

/// The stored theme choice for a card or stored name.
#[must_use]
pub fn theme_choice_for_name(name: &str) -> ThemeChoice {
    if name == "system" {
        ThemeChoice::System
    } else {
        ThemeChoice::Named(name.to_owned())
    }
}

/// The selected theme's index, so a stored name maps onto the cards.
#[must_use]
pub fn theme_index(choice: &ThemeChoice) -> usize {
    match choice {
        ThemeChoice::System => 0,
        ThemeChoice::Named(name) => THEME_SWATCHES
            .iter()
            .position(|swatch| swatch.name == name)
            .unwrap_or(1),
    }
}

/// The stored theme choice for a card index.
#[must_use]
pub fn theme_choice(index: usize) -> ThemeChoice {
    let swatch = THEME_SWATCHES[index.min(THEME_SWATCHES.len() - 1)];
    theme_choice_for_name(swatch.name)
}

/// The width of one permission mode card, as the reference draws it.
pub const MODE_CARD_WIDTH: f32 = 200.0;

/// The corner radius of a key cap.
pub const KEY_CAP_RADIUS: f32 = 4.0;

/// The diameter of the connection status lamp's dot.
pub const LAMP_DOT_SIZE: f32 = 8.0;

/// The text size of a 12px subgroup line, as the reference draws it.
pub const SUBGROUP_TEXT_SIZE: f32 = 12.0;

/// The height of a segmented choice or a number stepper.
pub const OPTION_CONTROL_HEIGHT: f32 = 28.0;

/// The edge of a number stepper's step button.
const STEP_BUTTON_SIZE: f32 = 26.0;

/// How long a step button stays held before it starts repeating its step.
pub const STEP_HOLD_DELAY: Duration = Duration::from_millis(400);

/// How fast a step button repeats its step once the hold is going.
pub const STEP_REPEAT_PERIOD: Duration = Duration::from_millis(75);

/// The Agent & Sessions page's option groups: the heading, then each
/// option's wire name and the label its row shows, in reference order.
pub const ENGINE_OPTION_GROUPS: [(&str, &[(&str, &str)]); 3] = [
    (
        "Session defaults",
        &[
            ("thinking_level", "Thinking by default"),
            ("compaction_threshold", "Compact at"),
            ("compaction_reserve_tokens", "Compaction reserve"),
            ("max_provider_retries", "Provider retries"),
        ],
    ),
    (
        "Subagents",
        &[
            ("agent_max_depth", "Max depth"),
            ("agent_max_running", "Max running"),
            ("agent_thinking", "Thinking"),
            ("agent_max_turns", "Turn limit"),
            ("agent_timeout", "Run timeout"),
            ("agent_budget", "Token budget"),
        ],
    ),
    (
        "Swarm",
        &[
            ("swarm_max_items", "Max items per swarm"),
            ("swarm_timeout_ms", "Worker timeout"),
        ],
    ),
];

/// The label of the engine option named `name`: its entry in
/// [`ENGINE_OPTION_GROUPS`], or the name in sentence case for an option
/// the page does not list.
#[must_use]
pub fn option_label(name: &str) -> String {
    ENGINE_OPTION_GROUPS
        .iter()
        .flat_map(|(_, rows)| rows.iter())
        .find(|(known, _)| *known == name)
        .map_or_else(
            || {
                let words = name.replace('_', " ");
                let mut chars = words.chars();
                chars.next().map_or_else(String::new, |first| {
                    first.to_uppercase().chain(chars).collect()
                })
            },
            |(_, label)| (*label).to_owned(),
        )
}

/// Whether the engine option named `name` reads as a fraction of one.
#[must_use]
pub fn stepper_is_fraction(name: &str) -> bool {
    name == "compaction_threshold"
}

/// The step the stepper of the engine option named `name` takes.
#[must_use]
pub fn stepper_step(name: &str) -> f64 {
    match name {
        "compaction_threshold" => 0.05,
        "compaction_reserve_tokens" => 1_024.0,
        "swarm_timeout_ms" => 60_000.0,
        "agent_max_turns" => 10.0,
        "agent_timeout" => 60.0,
        "agent_budget" => 100_000.0,
        _ => 1.0,
    }
}

/// The text the stepper of the option named `name` shows at `value`.
#[must_use]
pub fn stepper_display(name: &str, value: f64) -> String {
    let off_or = |text: String| {
        if value == 0.0 { "Off".to_owned() } else { text }
    };
    match name {
        "compaction_threshold" => format!("{}%", (value * 100.0).round() as i64),
        "compaction_reserve_tokens" => off_or(format!("{} tokens", value as i64)),
        "swarm_timeout_ms" => format!("{} min", value as i64 / 60_000),
        "agent_max_turns" => off_or((value as i64).to_string()),
        "agent_timeout" => off_or(format!("{} min", value as i64 / 60)),
        "agent_budget" => off_or(format!("{}k", value as i64 / 1000)),
        _ => (value as i64).to_string(),
    }
}

/// The value an engine option write carries for the option named `name`
/// at the stepper's `value`.
#[must_use]
pub fn stepper_json(name: &str, value: f64) -> serde_json::Value {
    if stepper_is_fraction(name) {
        serde_json::Value::from((value * 100.0).round() / 100.0)
    } else {
        serde_json::Value::from(value as i64)
    }
}

/// The text a stepper's field shows while the option named `name` is
/// edited at `value`: the plain number, without the label's unit, so the
/// typed text reads back as the option's own value.
#[must_use]
pub fn stepper_edit_text(name: &str, value: f64) -> String {
    if stepper_is_fraction(name) {
        format!("{value:.2}")
    } else {
        format!("{}", value as i64)
    }
}

/// The scaling a unit suffix applies to a typed value for the option
/// named `name`, or `None` when the suffix belongs to no option. The
/// percent divides, so a label read back as text lands on the same value
/// it started from.
fn stepper_unit(name: &str, suffix: &str) -> Option<fn(f64) -> f64> {
    match (name, suffix) {
        ("compaction_threshold", "%") => Some(|value| value / 100.0),
        ("compaction_reserve_tokens", "tokens") => Some(|value| value),
        ("agent_timeout", "min") => Some(|value| value * 60.0),
        ("swarm_timeout_ms", "min") => Some(|value| value * 60_000.0),
        ("agent_budget", "k") => Some(|value| value * 1_000.0),
        _ => None,
    }
}

/// Reads the number a stepper's typed text carries for the option named
/// `name`: a plain number is the option's own value, a display suffix
/// scales as the label does, and `off` reads as zero. Text that is no
/// number the option accepts reads as nothing.
#[must_use]
pub fn stepper_parse(name: &str, text: &str) -> Option<f64> {
    let text = text.trim();
    if text.eq_ignore_ascii_case("off") {
        return Some(0.0);
    }
    let (number, unit) = if let Some(number) = text.strip_suffix('%') {
        (number, stepper_unit(name, "%")?)
    } else if let Some(number) = text.strip_suffix("tokens") {
        (number, stepper_unit(name, "tokens")?)
    } else if let Some(number) = text.strip_suffix("min") {
        (number, stepper_unit(name, "min")?)
    } else if let Some(number) = text.strip_suffix('k') {
        (number, stepper_unit(name, "k")?)
    } else {
        (text, (|value| value) as fn(f64) -> f64)
    };
    let number = number.trim().parse::<f64>().ok()?;
    number.is_finite().then_some(unit(number))
}

/// The label a choice value reads as in its segment.
#[must_use]
pub fn choice_label(value: &str) -> String {
    match value {
        "" => "Auto".to_owned(),
        "xhigh" => "XHigh".to_owned(),
        other => {
            let mut word = other.to_owned();
            if let Some(first) = word.get_mut(0..1) {
                first.make_ascii_uppercase();
            }
            word
        }
    }
}

/// Whether every word of `filter`, case-insensitively, appears in the
/// package's name, description or tags. An empty filter matches all.
#[must_use]
pub fn registry_filter_matches(
    filter: &str,
    name: &str,
    description: &str,
    tags: &[String],
) -> bool {
    let haystack = format!("{name} {description} {}", tags.join(" ")).to_lowercase();
    filter
        .split_whitespace()
        .map(str::to_lowercase)
        .all(|word| haystack.contains(&word))
}

/// One toggle on the General page, with the description the reference
/// shows beneath its label.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct GeneralToggle {
    /// The switch's label.
    pub label: &'static str,
    /// The muted line under it.
    pub description: &'static str,
}

/// The General page's toggles, in reference order.
pub const GENERAL_TOGGLES: [GeneralToggle; 8] = [
    GeneralToggle {
        label: "Vim mode",
        description: "Normal-mode motions over the transcript (j k gg G za / n), a : command line and a modeline. Esc leaves the composer.",
    },
    GeneralToggle {
        label: "Enter sends",
        description: "Off: Enter adds a newline and Ctrl+Enter sends",
    },
    GeneralToggle {
        label: "Smooth streaming",
        description: "Show a reply that arrives in bursts at a steady pace, a moment behind",
    },
    GeneralToggle {
        label: "Turn timeline rail",
        description: "A minimap beside the transcript with ticks for turns, edits, approvals, failures and swarms",
    },
    GeneralToggle {
        label: "Context gauge",
        description: "The context ring opens a gauge with Compact now",
    },
    GeneralToggle {
        label: "Swarm constellation",
        description: "Swarm cards draw one star per worker, lit by state",
    },
    GeneralToggle {
        label: "Group sessions by project",
        description: "Show sessions under their project folder in the sidebar",
    },
    GeneralToggle {
        label: "Ask before enabling swarm",
        description: "Confirm when turning swarm mode on",
    },
];

/// The description of the toggle named `label`.
#[must_use]
pub fn toggle_description(label: &str) -> Option<&'static str> {
    GENERAL_TOGGLES
        .iter()
        .find(|toggle| toggle.label == label)
        .map(|toggle| toggle.description)
}

/// Whether `prefs` has the toggle named `label` on.
#[must_use]
pub fn toggle_value(prefs: &Prefs, label: &str) -> bool {
    match label {
        "Enter sends" => prefs.enter_sends,
        "Smooth streaming" => prefs.smooth_stream,
        "Turn timeline rail" => prefs.rail,
        "Context gauge" => prefs.fuel,
        "Swarm constellation" => prefs.constellation,
        "Group sessions by project" => prefs.group_by_project,
        "Ask before enabling swarm" => prefs.confirm_swarm,
        "Vim mode" => prefs.vim,
        _ => false,
    }
}

/// Writes the toggle named `label`.
pub fn set_toggle_value(prefs: &mut Prefs, label: &str, on: bool) {
    match label {
        "Enter sends" => prefs.enter_sends = on,
        "Smooth streaming" => prefs.smooth_stream = on,
        "Turn timeline rail" => prefs.rail = on,
        "Context gauge" => prefs.fuel = on,
        "Swarm constellation" => prefs.constellation = on,
        "Group sessions by project" => prefs.group_by_project = on,
        "Ask before enabling swarm" => prefs.confirm_swarm = on,
        "Vim mode" => prefs.vim = on,
        _ => {}
    }
}

/// One row of the shortcut table.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Shortcut {
    /// What the keys do.
    pub label: &'static str,
    /// The keys, as the key caps read.
    pub keys: &'static str,
}

/// The shortcuts this shell actually binds, in nav order.
pub const SHORTCUTS: [Shortcut; 9] = [
    Shortcut {
        label: "New session",
        keys: "Ctrl N",
    },
    Shortcut {
        label: "Find in chat",
        keys: "Ctrl F",
    },
    Shortcut {
        label: "Settings",
        keys: "Ctrl ,",
    },
    Shortcut {
        label: "Close the dialog",
        keys: "Esc",
    },
    Shortcut {
        label: "Send, or steer the running turn",
        keys: "Enter",
    },
    Shortcut {
        label: "Newline",
        keys: "Shift Enter",
    },
    Shortcut {
        label: "Interrupt",
        keys: "Esc Esc",
    },
    Shortcut {
        label: "Answer an approval",
        keys: "1 2 3",
    },
    Shortcut {
        label: "Clean Vim exit",
        keys: ":q",
    },
];

/// The Vim bindings listed on the Keyboard page.
pub const VIM_SHORTCUTS: [Shortcut; 6] = [
    Shortcut {
        label: "Leave the composer",
        keys: "Esc",
    },
    Shortcut {
        label: "Move between rows",
        keys: "j k",
    },
    Shortcut {
        label: "First or last row",
        keys: "g g / Shift G",
    },
    Shortcut {
        label: "Open or close a row",
        keys: "z a",
    },
    Shortcut {
        label: "Find, next, previous",
        keys: "/ n N",
    },
    Shortcut {
        label: "Command line",
        keys: ":",
    },
];

/// The settings modal over the shell: a nav column and one scrolling page.
///
/// The dialog reads `settings_open`; pressing Close writes `false`, which
/// unmounts it on the next frame. Pressing a nav entry writes the section's
/// index to `settings_section`, which swaps the page without rebuilding the
/// nav.
#[must_use]
pub fn settings_modal(state: &AppState) -> impl IntoElement {
    let open = state.settings_open.clone();
    let close = open.clone();
    let handles = state.settings_handles();
    let section = state.settings_section.clone();

    modal(open, move || {
        let close = close.clone();
        let handles = handles.clone();
        let section = section.clone();
        row()
            .width(px(960.0))
            .height(px(720.0))
            .max_width(pct(96.0))
            .max_height(pct(92.0))
            .background(KAGE_BG)
            .corner_radius(12.0)
            .clip(true)
            .accessible_label("Settings")
            .border(1.0)
            .border_color(ColorToken::BORDER)
            .child(nav(&section, &handles))
            .child(page(&section, &handles))
            .child(
                row()
                    .absolute()
                    .inset(Edges {
                        top: Length::Px(12.0),
                        right: Length::Px(12.0),
                        bottom: Length::Auto,
                        left: Length::Auto,
                    })
                    .width(px(28.0))
                    .height(px(28.0))
                    .align_items(Align::Center)
                    .justify_content(Justify::Center)
                    .corner_radius(8.0)
                    .hover(|patch| patch.background(ColorToken::SURFACE_HOVER))
                    .role(Role::Button)
                    .cursor(Some(Cursor::Pointer))
                    .accessible_label("Close")
                    .focusable()
                    .cursor(Cursor::Pointer)
                    .on_press(move || close.set(false))
                    .child(settings_icon(
                        include_str!("../../assets/icons/x.svg"),
                        ColorToken::TEXT_MUTED,
                    )),
            )
    })
}

/// A 14px Lucide mark. White strokes allow its tint to follow selection.
fn settings_icon(svg: &'static str, tint: impl Into<Value<ColorValue>>) -> impl IntoElement {
    icon_at(svg, 14.0, tint)
}

/// A tinted Lucide mark at `size`. White strokes allow its tint to follow
/// selection.
fn icon_at(svg: &'static str, size: f32, tint: impl Into<Value<ColorValue>>) -> impl IntoElement {
    let source =
        smudge::image::load_svg_bytes(svg.replace("currentColor", "#FFFFFF").into_bytes(), size);
    image(move || source.image())
        .tint(tint)
        .width(px(size))
        .height(px(size))
        .shrink(0.0)
}

/// The colors a badge paints in: its text, its fill and its border.
#[derive(Debug, Clone, Copy)]
struct Tone {
    fg: ColorToken,
    bg: ColorToken,
    line: ColorToken,
}

impl Tone {
    /// The neutral badge: muted text over the soft fill.
    fn plain() -> Self {
        Self {
            fg: KAGE_MUTED,
            bg: KAGE_FILL,
            line: KAGE_LINE,
        }
    }

    fn ok() -> Self {
        Self {
            fg: KAGE_OK,
            bg: KAGE_OK_SOFT,
            line: KAGE_OK_BD,
        }
    }

    fn warn() -> Self {
        Self {
            fg: KAGE_WARN,
            bg: KAGE_WARN_SOFT,
            line: KAGE_WARN_BD,
        }
    }

    fn danger() -> Self {
        Self {
            fg: KAGE_DANGER,
            bg: KAGE_DANGER_SOFT,
            line: KAGE_DANGER_BD,
        }
    }

    fn faint() -> Self {
        Self {
            fg: KAGE_FAINT,
            bg: KAGE_FILL,
            line: KAGE_LINE,
        }
    }

    /// The badge tone for a provider's key state, as the egui form paints it.
    fn key(row: &super::settings_data::ProviderRow) -> Self {
        match row.key_source.as_deref() {
            Some("env" | "auth") => Self::ok(),
            Some("unneeded") => Self::plain(),
            Some("missing") => Self::faint(),
            Some(_) => Self::warn(),
            None => Self::faint(),
        }
    }
}

/// A rounded badge: 8px and a 1px border either side of one 10.5px line,
/// in one tone.
fn small_badge(text: impl Into<String>, tone: Tone) -> Element<Panel> {
    panel()
        .shrink(0.0)
        .padding_xy(Size {
            width: 8.0,
            height: 1.0,
        })
        .background(tone.bg)
        .border(1.0)
        .border_color(tone.line)
        .corner_radius(9.0)
        .child(label(text.into()).text_size(10.5).text_color(tone.fg))
}

/// The two-letter tile a name without a mark leads with.
fn initials_tile(text: &str, size: f32) -> Element<Panel> {
    let letters: String = text
        .chars()
        .filter(char::is_ascii_alphabetic)
        .take(2)
        .collect::<String>()
        .to_uppercase();
    panel()
        .shrink(0.0)
        .width(px(size))
        .height(px(size))
        .align_items(Align::Center)
        .justify_content(Justify::Center)
        .background(KAGE_FILL)
        .corner_radius(size * 0.28)
        .child(
            label(letters)
                .text_size(size * 0.375)
                .weight(FontWeight::BOLD)
                .text_color(KAGE_MUTED),
        )
}

/// A faint 12px count line over one boxed list, such as `Ready (3)`.
fn subgroup(text: impl Into<String>) -> Element<Panel> {
    column()
        .padding_edges(Edges {
            top: 4.0,
            right: 0.0,
            bottom: 0.0,
            left: 0.0,
        })
        .child(
            label(text.into())
                .text_size(SUBGROUP_TEXT_SIZE)
                .text_color(KAGE_FAINT),
        )
}

/// A titled group whose heading carries a small action at its right, as
/// the config pages draw theirs. The content follows in the caller.
fn settings_action_group(
    title: &str,
    action: &str,
    on_press: impl Fn() + 'static,
) -> Element<Panel> {
    let glyph = match action {
        "Cancel" => include_str!("../../assets/icons/x.svg"),
        "Refresh" => include_str!("../../assets/icons/refresh-cw.svg"),
        _ => include_str!("../../assets/icons/plus.svg"),
    };
    column()
        .width(pct(100.0))
        .padding_edges(Edges {
            top: 22.0,
            right: 0.0,
            bottom: 0.0,
            left: 0.0,
        })
        .gap(Size {
            width: 0.0,
            height: 8.0,
        })
        .child(
            row()
                .width(pct(100.0))
                .height(px(26.0))
                .align_items(Align::Center)
                .child(
                    label(title)
                        .text_size(13.0)
                        .weight(FontWeight::SEMI_BOLD)
                        .text_color(KAGE_INK_STRONG)
                        .grow(1.0),
                )
                .child(
                    panel()
                        .row()
                        .shrink(0.0)
                        .height(px(26.0))
                        .padding_xy(Size {
                            width: 9.0,
                            height: 0.0,
                        })
                        .gap(Size {
                            width: 6.0,
                            height: 0.0,
                        })
                        .align_items(Align::Center)
                        .corner_radius(8.0)
                        .border(1.0)
                        .border_color(KAGE_LINE)
                        .hover(|patch| patch.background(KAGE_FILL_HOVER))
                        .focusable()
                        .role(Role::Button)
                        .accessible_label(action.to_owned())
                        .cursor(Cursor::Pointer)
                        .on_press(on_press)
                        .child(settings_icon(glyph, ColorValue::from(KAGE_MUTED)))
                        .child(
                            label(action.to_owned())
                                .text_size(12.0)
                                .text_color(KAGE_INK),
                        ),
                ),
        )
}

/// The sidebar heading stays visible while the tabs scroll on short windows.
fn nav(section: &RwSignal<usize>, handles: &super::bridge::SettingsState) -> Element<Panel> {
    let mut tabs = column()
        .padding_xy(Size {
            width: 10.0,
            height: 0.0,
        })
        .gap(Size {
            width: 0.0,
            height: 2.0,
        });
    for (index, entry) in Section::ALL.into_iter().enumerate() {
        let picked = section.clone();
        let store = Rc::clone(&handles.store);
        let selected = section.clone();
        let is_selected = move || Section::at(selected.get()) == entry;
        let active = is_selected.clone();
        let ink = move || {
            ColorValue::from(if active() {
                KAGE_INK_STRONG
            } else {
                ColorToken::TEXT_MUTED
            })
        };
        let active = is_selected.clone();
        tabs = tabs.child(
            row()
                .height(px(36.0))
                .align_items(Align::Center)
                .padding_xy(Size {
                    width: 10.0,
                    height: 0.0,
                })
                .gap(Size {
                    width: 10.0,
                    height: 0.0,
                })
                .corner_radius(8.0)
                .background(move || {
                    if active() {
                        ColorValue::from(ColorToken::SURFACE_SELECTED)
                    } else {
                        ColorValue::from(Color::TRANSPARENT)
                    }
                })
                .hover(|patch| patch.background(ColorToken::SURFACE_HOVER))
                .role(Role::Button)
                .cursor(Some(Cursor::Pointer))
                .accessible_label(entry.label())
                .accessible_selected(is_selected)
                .focusable()
                .cursor(Cursor::Pointer)
                .on_press(move || {
                    if entry.reads_config() {
                        let mut store = store.borrow_mut();
                        store.ask_config();
                        store.ask_models();
                        store.ask_engine_options();
                    }
                    picked.set(index);
                })
                .child(settings_icon(entry.icon(), ink.clone()))
                .child(
                    label(entry.label())
                        .text_size(13.0)
                        .max_lines(Some(1))
                        .text_color(ink),
                ),
        );
    }
    column()
        .width(px(224.0))
        .max_width(pct(40.0))
        .shrink(0.0)
        .background(KAGE_SIDEBAR)
        .border_edges(Edges {
            top: 0.0,
            right: 1.0,
            bottom: 0.0,
            left: 0.0,
        })
        .border_color(ColorToken::BORDER)
        .child(
            row()
                .height(px(62.0))
                .shrink(0.0)
                .padding_edges(Edges {
                    top: 4.0,
                    right: 6.0,
                    bottom: 0.0,
                    left: 20.0,
                })
                .align_items(Align::Center)
                .child(
                    label("Settings")
                        .text_size(16.0)
                        .weight(FontWeight::BOLD)
                        .text_color(KAGE_INK_STRONG),
                ),
        )
        .child(scroll(tabs).grow(1.0).min_height(px(0.0)))
}

/// The page column: one section at a time, scrolling on its own.
///
/// Key the scroller by section so switching pages also starts at the top.
fn page(section: &RwSignal<usize>, handles: &super::bridge::SettingsState) -> impl IntoElement {
    let section = section.clone();
    let handles = handles.clone();
    for_each(
        move || vec![section.get()],
        |index| *index,
        move |index| {
            scroll(
                column()
                    .padding_edges(Edges {
                        top: 22.0,
                        right: 32.0,
                        bottom: 32.0,
                        left: 32.0,
                    })
                    .child(page_content(index, &handles)),
            )
            .grow(1.0)
            .min_height(px(0.0))
        },
    )
    .column()
    .grow(1.0)
    .min_width(px(0.0))
}

/// Builds the content of the selected section.
///
/// `index` is read at build time; a nav press rebuilds this child on the next
/// frame while the rest of the dialog stays mounted.
fn page_content(index: usize, handles: &super::bridge::SettingsState) -> AnyElement {
    let section = Section::at(index);
    let store = &handles.store;
    let content = match section {
        Section::General => general(
            store,
            &handles.system_dark_theme,
            &handles.system_light_theme,
        )
        .into_any(),
        Section::Agents => agents(
            store,
            &handles.engine_options,
            &handles.engine_options_error,
        )
        .into_any(),
        Section::Providers => {
            providers(store, &handles.providers, &handles.provider_logos).into_any()
        }
        Section::Mcp => mcp(store, &handles.config_ready, &handles.mcp_servers).into_any(),
        Section::Permissions => {
            permissions(store, &handles.permission_mode, &handles.tool_rules).into_any()
        }
        Section::Plugins => plugins(
            store,
            &handles.plugin_dir,
            &handles.plugins,
            &handles.engine_tick,
        )
        .into_any(),
        Section::Connection => connection(store).into_any(),
        Section::Keyboard => keyboard(store).into_any(),
        Section::Archived => {
            let tick = handles.engine_tick.clone();
            let key_store = Rc::clone(store);
            rebuild_on(
                move || format!("{}|{:?}", tick.get(), key_store.borrow().prefs().archived),
                {
                    let archived_store = Rc::clone(store);
                    move || archived(&archived_store)
                },
            )
            .into_any()
        }
        Section::About => about(store).into_any(),
    };
    column()
        .gap(Size {
            width: 0.0,
            height: 6.0,
        })
        .child(
            row().height(px(34.0)).align_items(Align::Center).child(
                label(section.label())
                    .text_size(17.0)
                    .weight(FontWeight::BOLD)
                    .text_color(KAGE_INK_STRONG),
            ),
        )
        .child(content)
        .into_any()
}

/// A faint hint line under a page section.
fn note(text: impl Into<String>) -> Element<Label> {
    label(text.into()).text_size(12.0).text_color(KAGE_FAINT)
}

/// Commits a signal's value through `write` whenever it changes after mount.
///
/// The first run records the mount value without writing it, so opening a page
/// never sends an edit the user did not make. The effect is owned by the
/// dialog's current owner and lives exactly as long as its control.
fn commit<T: Clone + PartialEq + 'static>(source: RwSignal<T>, write: impl Fn(T) + 'static) {
    let last = Rc::new(RefCell::new(Some(source.get())));
    let _effect = RenderEffect::new(move || {
        let value = source.get();
        let changed = {
            let mut last = last.borrow_mut();
            match last.as_ref() {
                Some(previous) if *previous == value => false,
                _ => {
                    *last = Some(value.clone());
                    true
                }
            }
        };
        if changed {
            write(value);
        }
    });
}

/// Closes a settings form once its write lands, leaving a refusal in the
/// form's own status line.
///
/// `ready` names the signals that change when the engine answers, so the
/// effect re-reads the outcome. The effect is owned by the form's current
/// owner and dies with it.
fn close_when_saved(
    close: impl Fn() + 'static,
    save: RwSignal<Option<u64>>,
    ready: impl Fn() + 'static,
    outcome: impl Fn(u64) -> Option<Result<(), String>> + 'static,
) {
    let _effect = RenderEffect::new(move || {
        let request = save.get();
        ready();
        if let Some(request) = request
            && outcome(request) == Some(Ok(()))
        {
            close();
        }
    });
}

/// A labeled row that stacks the control beneath its label on narrow pages.
fn settings_row(
    name: impl Into<String>,
    hint: impl Into<String>,
    control: impl IntoElement,
) -> Element<Panel> {
    row()
        .width(pct(100.0))
        .wrap(true)
        .align_items(Align::Center)
        .gap(Size {
            width: 16.0,
            height: 8.0,
        })
        .padding_xy(Size {
            width: 16.0,
            height: 12.0,
        })
        .border_edges(Edges {
            top: 1.0,
            right: 0.0,
            bottom: 0.0,
            left: 0.0,
        })
        .border_color(KAGE_SUBTLE)
        .child(
            column()
                .width(px(200.0))
                .max_width(pct(100.0))
                .gap(Size {
                    width: 0.0,
                    height: 2.0,
                })
                .child(label(name.into()).text_size(13.0).text_color(KAGE_INK))
                .child(note(hint).text_size(12.0)),
        )
        .child(
            column()
                .basis(px(160.0))
                .grow(1.0)
                .min_width(px(0.0))
                .align_items(Align::Start)
                .child(control),
        )
}

/// The Plugins page's summary of which installed plugins load.
fn loaded_line(snapshot: &super::settings_data::Snapshot) -> String {
    if !snapshot.plugins.enabled.is_empty() {
        format!(
            "Only these load: {} (a deprecated allowlist; switching a plugin moves the rest to the disabled list)",
            snapshot.plugins.enabled.join(", ")
        )
    } else if snapshot.plugins.disabled.is_empty() {
        "Every plugin in the directory loads".to_owned()
    } else {
        format!(
            "Every plugin loads but {}",
            snapshot.plugins.disabled.join(", ")
        )
    }
}

/// Builds `build` again each time `key` returns a new value. A view that
/// reads store data with no signal of its own keys on the signals and the
/// store values it shows, so it redraws when they move.
fn rebuild_on(
    key: impl Fn() -> String + 'static,
    build: impl Fn() -> AnyElement + 'static,
) -> Element<Slot> {
    for_each(move || vec![key()], String::clone, move |_| build())
        .column()
        .width(pct(100.0))
}

/// How a settings form button reads.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Press {
    /// A quiet outlined button.
    Plain,
    /// The form's main action, on the accent.
    Primary,
    /// A destructive action, in the danger tone.
    Danger,
}

/// A 28px pill button for the settings forms, painted in the kage palette
/// for its `kind`.
fn form_button(
    text: impl Into<String>,
    kind: Press,
    on_press: impl FnMut() + 'static,
) -> Element<Panel> {
    let text = text.into();
    let (ink, fill, line) = match kind {
        Press::Plain => (
            ColorValue::from(KAGE_INK),
            ColorValue::from(KAGE_FILL),
            ColorValue::from(KAGE_LINE),
        ),
        Press::Primary => (
            ColorValue::from(ColorToken::ACCENT_TEXT),
            ColorValue::from(KAGE_ACCENT),
            ColorValue::from(KAGE_ACCENT),
        ),
        Press::Danger => (
            ColorValue::from(KAGE_DANGER),
            ColorValue::from(KAGE_DANGER_SOFT),
            ColorValue::from(KAGE_DANGER_BD),
        ),
    };
    panel()
        .shrink(0.0)
        .height(px(28.0))
        .padding_xy(Size {
            width: 12.0,
            height: 0.0,
        })
        .align_items(Align::Center)
        .justify_content(Justify::Center)
        .corner_radius(8.0)
        .border(1.0)
        .border_color(line)
        .background(fill)
        .hover(|patch| patch.opacity(0.85))
        .focusable()
        .role(Role::Button)
        .accessible_label(text.clone())
        .cursor(Cursor::Pointer)
        .on_press(on_press)
        .child(label(text).text_size(12.5).text_color(ink))
}

/// Frames a settings text field: a sunken fill and a hairline that turns
/// to the accent while the field has focus.
fn framed<W: smudge::core::widget::Widget>(field: Element<W>) -> Element<W> {
    field
        .width(pct(100.0))
        .padding_xy(Size {
            width: 10.0,
            height: 6.0,
        })
        .background(KAGE_SUNKEN)
        .border(1.0)
        .border_color(KAGE_LINE)
        .corner_radius(8.0)
        .focused(|patch| patch.border_color(KAGE_ACCENT))
}

/// The asymmetric sidebar and canvas in each theme preview.
fn swatch_preview(swatch: ThemeSwatch) -> impl IntoElement {
    row()
        .width(pct(100.0))
        .height(px(58.0))
        .corner_radius(8.0)
        .clip(true)
        .child(panel().width(pct(28.0)).background(swatch.sidebar))
        .child(
            column()
                .grow(1.0)
                .padding_edges(Edges {
                    top: 0.0,
                    right: 0.0,
                    bottom: 8.0,
                    left: 8.0,
                })
                .align_items(Align::Start)
                .justify_content(Justify::End)
                .background(swatch.bg)
                .child(
                    panel()
                        .width(pct(40.0))
                        .height(px(8.0))
                        .background(swatch.accent)
                        .corner_radius(4.0),
                ),
        )
}

/// One theme card: a preview over its label, outlined in the accent while
/// it is the stored choice.
fn theme_card(swatch: ThemeSwatch, index: usize, theme: RwSignal<usize>) -> impl IntoElement {
    let picked = theme.clone();
    let selected = theme.clone();
    panel()
        .column()
        .width(px(150.0))
        .max_width(pct(100.0))
        .padding(px(8.0))
        .gap(Size {
            width: 0.0,
            height: 8.0,
        })
        .background(ColorToken::SURFACE)
        .border(1.0)
        .border_color(move || {
            ColorValue::from(if selected.get() == index {
                ColorToken::ACCENT
            } else {
                ColorToken::BORDER
            })
        })
        .corner_radius(12.0)
        .role(Role::RadioButton)
        .cursor(Some(Cursor::Pointer))
        .accessible_checked({
            let theme = theme.clone();
            move || Checked::from(theme.get() == index)
        })
        .focusable()
        .accessible_label(swatch.label)
        .cursor(Cursor::Pointer)
        .on_press(move || picked.set(index))
        .child(swatch_preview(swatch))
        .child(
            label(swatch.label)
                .min_height(px(18.0))
                .text_size(12.0)
                .text_color(ColorToken::TEXT),
        )
}

/// A titled group has space above it and keeps the heading close to its content.
fn settings_group(title: &str, content: impl IntoElement) -> Element<Panel> {
    column()
        .padding_edges(Edges {
            top: 22.0,
            right: 0.0,
            bottom: 0.0,
            left: 0.0,
        })
        .gap(Size {
            width: 0.0,
            height: 8.0,
        })
        .child(
            label(title)
                .min_height(px(20.0))
                .text_size(13.0)
                .weight(FontWeight::SEMI_BOLD)
                .text_color(KAGE_INK_STRONG),
        )
        .child(content)
}

/// A settings group surface, with the rows' hairlines clipped to its corners.
fn settings_box() -> Element<Panel> {
    column()
        .width(pct(100.0))
        .background(ColorToken::SURFACE)
        .border(1.0)
        .border_color(KAGE_SUBTLE)
        .corner_radius(12.0)
        .clip(true)
}

/// A bordered row, with the control taking its own space at the right.
fn preference_row(name: &str, hint: &str, control: impl IntoElement) -> Element<Panel> {
    preference_row_badged(name, None, hint, control)
}

/// A [`preference_row`] whose name can carry a trailing badge, as the
/// reference marks options set in `config.toml`.
fn preference_row_badged(
    name: &str,
    badge: Option<&str>,
    hint: &str,
    control: impl IntoElement,
) -> Element<Panel> {
    let mut name_line = row()
        .gap(Size {
            width: 6.0,
            height: 0.0,
        })
        .align_items(Align::Center)
        .child(label(name.to_owned()).text_size(13.0));
    if let Some(badge) = badge {
        name_line = name_line.child(small_badge(badge, Tone::plain()));
    }
    row()
        .min_height(px(58.0))
        .align_items(Align::Center)
        .padding_xy(Size {
            width: 16.0,
            height: 12.0,
        })
        .gap(Size {
            width: 16.0,
            height: 0.0,
        })
        .border_edges(Edges {
            top: 1.0,
            right: 0.0,
            bottom: 0.0,
            left: 0.0,
        })
        .border_color(KAGE_SUBTLE)
        .child(
            column()
                .grow(1.0)
                .basis(px(0.0))
                .min_width(px(0.0))
                .child(name_line)
                .child(note(hint).text_size(12.0)),
        )
        .child(control)
}

/// The 36x20 track and knob of a switch, on the accent while `value`
/// holds. It draws only; the caller owns the press.
fn switch_track(value: RwSignal<bool>) -> Element<Panel> {
    let side = value.clone();
    row()
        .width(px(36.0))
        .height(px(20.0))
        .shrink(0.0)
        .padding(px(2.0))
        .align_items(Align::Center)
        .justify_content(move || {
            if side.get() {
                Justify::End
            } else {
                Justify::Start
            }
        })
        .background(move || {
            ColorValue::from(if value.get() {
                ColorToken::ACCENT
            } else {
                KAGE_FILL_HOVER
            })
        })
        .corner_radius(10.0)
        .child(
            panel()
                .width(px(16.0))
                .height(px(16.0))
                .corner_radius(8.0)
                .background(Color::WHITE),
        )
}

/// A switch named `name` that flips `value` when pressed.
fn toggle_switch(name: &str, value: RwSignal<bool>) -> Element<Panel> {
    let checked = value.clone();
    let flip = value.clone();
    switch_track(value)
        .role(Role::Switch)
        .accessible_label(name.to_owned())
        .accessible_checked(move || Checked::from(checked.get()))
        .focusable()
        .cursor(Cursor::Pointer)
        .on_press(move || flip.update(|on| *on = !*on))
}

/// The whole preference row toggles its trailing switch.
fn preference_toggle(store: &Rc<StoreCell>, spec: GeneralToggle, prefs: &Prefs) -> Element<Panel> {
    let value = RwSignal::new(toggle_value(prefs, spec.label));
    let store = Rc::clone(store);
    commit(value.clone(), move |on| {
        let mut store = store.borrow_mut();
        store.update_prefs(|prefs| set_toggle_value(prefs, spec.label, on));
        crate::prefs::save(store.prefs());
    });
    let checked = value.clone();
    let indicator = switch_track(value.clone());
    preference_row(spec.label, spec.description, indicator)
        .role(Role::Switch)
        .accessible_label(spec.label)
        .accessible_description(spec.description)
        .accessible_checked(move || Checked::from(checked.get()))
        .focusable()
        .cursor(Some(Cursor::Pointer))
        .cursor(Cursor::Pointer)
        .on_press(move || value.update(|on| *on = !*on))
}

/// General: theme cards and the two System picks, then grouped app preferences.
fn general(
    store: &Rc<StoreCell>,
    system_dark: &RwSignal<usize>,
    system_light: &RwSignal<usize>,
) -> AnyElement {
    let prefs = store.borrow().prefs().clone();
    let theme = RwSignal::new(theme_index(&prefs.theme));
    let store_theme = Rc::clone(store);
    commit(theme.clone(), move |index| {
        let mut store = store_theme.borrow_mut();
        store.update_prefs(|prefs| prefs.theme = theme_choice(index));
        crate::prefs::save(store.prefs());
    });

    let mut cards = row().wrap(true).gap(Size {
        width: 10.0,
        height: 10.0,
    });
    for (index, swatch) in THEME_SWATCHES.iter().copied().enumerate() {
        cards = cards.child(theme_card(swatch, index, theme.clone()));
    }
    for (dark, pick) in [(true, system_dark), (false, system_light)] {
        let store = Rc::clone(store);
        commit(pick.clone(), move |index| {
            let name = system_theme_pick(dark, index);
            let name = (!name.is_empty()).then_some(name);
            let mut store = store.borrow_mut();
            let stored = store.system_theme(dark).filter(|stored| !stored.is_empty());
            if stored != name.as_deref() {
                store.set_system_theme(dark, name.as_deref());
            }
        });
    }
    let theme_select = |name: &'static str, hint, selected: RwSignal<usize>| {
        preference_row(name, hint, theme_select_control(name, selected))
    };
    let mut content = column()
        .child(settings_group("Appearance", cards))
        .child(panel().height(px(10.0)))
        .child(
            settings_box()
                .child(theme_select(
                    "System on a dark desktop",
                    "The theme System draws when the desktop is dark",
                    system_dark.clone(),
                ))
                .child(theme_select(
                    "System on a light desktop",
                    "The theme System draws when the desktop is light",
                    system_light.clone(),
                )),
        );
    for (title, specs) in [
        ("Input", &GENERAL_TOGGLES[..2]),
        ("Chat", &GENERAL_TOGGLES[2..6]),
        ("Sessions", &GENERAL_TOGGLES[6..]),
    ] {
        let mut rows = settings_box();
        for &spec in specs {
            rows = rows.child(preference_toggle(store, spec, &prefs));
        }
        content = content.child(settings_group(title, rows));
    }
    content.into_any()
}

/// Agent and Sessions: the engine's options, grouped as the reference
/// groups them, each written back on change.
///
/// The rows read the options signal, so a fresh answer from the engine
/// redraws the page. Each row is keyed by name so a value updates in place.
fn agents(
    store: &Rc<StoreCell>,
    options: &RwSignal<Vec<OptionRow>>,
    error: &RwSignal<Option<String>>,
) -> AnyElement {
    let waiting = options.clone();
    let waiting_error = error.clone();
    let build_condition = options.clone();
    let build_condition_error = error.clone();
    let retry_store = Rc::clone(store);
    let rows_condition = options.clone();
    let build_rows = options.clone();
    let failed_view = error.clone();
    let rows_store = Rc::clone(store);
    column()
        .child(show(
            move || {
                waiting.with(|options| options.is_empty())
                    && waiting_error.with(Option::is_none)
            },
            || note("Reading the engine's options\u{2026}"),
        ))
        .child(show(
            move || {
                let failed = build_condition_error.with(Option::is_some);
                failed && build_condition.with(|options| options.is_empty())
            },
            move || {
                let why = failed_view.get().unwrap_or_default();
                let retry_store = Rc::clone(&retry_store);
                panel()
                    .column()
                    .width(pct(100.0))
                    .padding_xy(Size {
                        width: 16.0,
                        height: 14.0,
                    })
                    .gap(Size {
                        width: 0.0,
                        height: 8.0,
                    })
                    .background(ColorToken::SURFACE)
                    .border(1.0)
                    .border_color(KAGE_SUBTLE)
                    .corner_radius(12.0)
                    .child(
                        label(format!("The engine refused the options ask: {why}"))
                            .text_size(12.5)
                            .text_color(ColorToken::TEXT),
                    )
                    .child(
                        form_button("Try again", Press::Plain, move || retry_store.borrow_mut().ask_engine_options()),
                    )
            },
        ))
        .child(show(
            move || !rows_condition.with(|options| options.is_empty()),
            move || {
                let list = build_rows.with(|options| options.clone());
                let find = |name: &str| {
                    list.iter()
                        .find(|option| option.name == name)
                        .cloned()
                };
                let mut page = column();
                for (title, names) in ENGINE_OPTION_GROUPS {
                    let mut rows = settings_box();
                    let mut found = false;
                    for (name, _) in names {
                        if let Some(option) = find(name) {
                            found = true;
                            rows = rows.child(option_row(&rows_store, option));
                        }
                    }
                    if found {
                        page = page.child(settings_group(title, rows));
                    }
                }
                page.child(
                    note(
                        "These live in the user config.toml. A project config that sets the same key still wins. Changes apply to sessions started afterwards.",
                    )
                    .padding_edges(Edges {
                        top: 12.0,
                        right: 0.0,
                        bottom: 24.0,
                        left: 0.0,
                    }),
                )
            },
        ))
        .into_any()
}

/// The control of one engine option: segments for a choice, a stepper for
/// a number, and the raw value for anything else.
fn option_row(store: &Rc<StoreCell>, option: OptionRow) -> Element<Panel> {
    let name = option.name.clone();
    let control = if !option.choices.is_empty() {
        let choices = option.choices.clone();
        let selected = RwSignal::new(
            choices
                .iter()
                .position(|choice| choice == &option.value)
                .unwrap_or(0),
        );
        let choices_write = choices.clone();
        let store = Rc::clone(store);
        let name_write = name.clone();
        commit(selected.clone(), move |index| {
            if let Some(choice) = choices_write.get(index) {
                store
                    .borrow_mut()
                    .set_engine_option(&name_write, serde_json::Value::from(choice.clone()));
            }
        });
        if choices.len() > MAX_SEGMENTS {
            let labels = choices.iter().map(|choice| choice_label(choice)).collect();
            select_control(&option.label, labels, selected, None)
        } else {
            choice_segments(&choices, selected).into_any()
        }
    } else if let Ok(number) = option.value.trim().parse::<f64>() {
        let value = RwSignal::new(number);
        let store = Rc::clone(store);
        let name_write = name.clone();
        commit(value.clone(), move |number| {
            store
                .borrow_mut()
                .set_engine_option(&name_write, stepper_json(&name_write, number));
        });
        let fraction = stepper_is_fraction(&name);
        let bounds = if fraction {
            (0.0, 1.0)
        } else {
            (
                option
                    .min
                    .map(|bound| bound as f64)
                    .unwrap_or(i64::MIN as f64),
                option
                    .max
                    .map(|bound| bound as f64)
                    .unwrap_or(i64::MAX as f64),
            )
        };
        number_stepper(&name, value, bounds).into_any()
    } else {
        small_badge(option.value.clone(), Tone::plain()).into_any()
    };
    preference_row_badged(
        &option.label,
        option.configured.then_some("set in config"),
        &option.doc,
        control,
    )
}

/// A segmented choice on the soft fill, the chosen segment raised. Pressing
/// a segment writes its index into `selected`.
fn choice_segments(choices: &[String], selected: RwSignal<usize>) -> Element<Panel> {
    let mut segments = row()
        .height(px(OPTION_CONTROL_HEIGHT))
        .shrink(0.0)
        .padding(px(2.0))
        .gap(Size {
            width: 2.0,
            height: 0.0,
        })
        .background(KAGE_FILL)
        .corner_radius(8.0);
    for (index, choice) in choices.iter().enumerate() {
        let name = choice_label(choice);
        let picked = selected.clone();
        let is_on = {
            let picked = picked.clone();
            move || picked.get() == index
        };
        let checked = is_on.clone();
        let ink = {
            let is_on = is_on.clone();
            move || ColorValue::from(if is_on() { KAGE_INK_STRONG } else { KAGE_MUTED })
        };
        segments = segments.child(
            panel()
                .height(px(24.0))
                .padding_xy(Size {
                    width: 9.0,
                    height: 0.0,
                })
                .align_items(Align::Center)
                .justify_content(Justify::Center)
                .corner_radius(6.0)
                .background(move || {
                    if is_on() {
                        ColorValue::from(KAGE_RAISED)
                    } else {
                        ColorValue::from(Color::TRANSPARENT)
                    }
                })
                .role(Role::RadioButton)
                .accessible_label(name.clone())
                .accessible_selected(checked)
                .focusable()
                .cursor(Cursor::Pointer)
                .on_press(move || picked.set(index))
                .child(
                    label(name)
                        .text_size(12.0)
                        .max_lines(Some(1))
                        .text_color(ink),
                ),
        );
    }
    segments
}

/// A number's stepper: minus and plus around an editable value, in a
/// hairline box. Pressing a button steps the option's value in `value`,
/// and holding it keeps stepping. The value itself is text, committed on
/// Enter and when the focus leaves; while the field holds the focus it
/// shows the plain number, and it reads the label's unit back.
fn number_stepper(name: &str, value: RwSignal<f64>, bounds: (f64, f64)) -> Element<Panel> {
    let step = stepper_step(name);
    let name = Rc::new(str::to_owned(name));
    let text = RwSignal::new(stepper_display(&name, value.get()));
    let commit_typed = Rc::new({
        let name = Rc::clone(&name);
        let text = text.clone();
        let value = value.clone();
        move || match stepper_parse(&name, &text.get()) {
            Some(number) => {
                let next = number.clamp(bounds.0, bounds.1);
                if value.get() != next {
                    value.set(next);
                }
                text.set(stepper_display(&name, next));
            }
            None => text.set(stepper_display(&name, value.get())),
        }
    });
    let step_to: Rc<dyn Fn(f64)> = Rc::new({
        let name = Rc::clone(&name);
        let text = text.clone();
        let value = value.clone();
        let commit_typed = Rc::clone(&commit_typed);
        move |amount: f64| {
            commit_typed();
            let next = (value.get() + amount).clamp(bounds.0, bounds.1);
            if value.get() != next {
                value.set(next);
            }
            // The text shows the step at once, so a hold reads the value
            // it just wrote rather than the number before.
            text.set(stepper_display(&name, value.get()));
        }
    });
    let field = {
        let name = Rc::clone(&name);
        let commit_typed = Rc::clone(&commit_typed);
        let (key_name, key_text) = (Rc::clone(&name), text.clone());
        let (range_value, key_value) = (value.clone(), value.clone());
        text_input(text.clone())
            .grow(1.0)
            .min_width(px(48.0))
            .height(px(26.0))
            .padding_xy(Size {
                width: 6.0,
                height: 0.0,
            })
            .text_align(TextAlign::Center)
            .role(Role::SpinButton)
            .accessible_label(option_label(&name))
            .accessible_range(move || ValueRange {
                value: range_value.get(),
                min: bounds.0,
                max: bounds.1,
            })
            .on_key_first(move |event| {
                if !event.pressed {
                    return Handled::No;
                }
                match event.key {
                    Key::Enter => {
                        commit_typed();
                        Handled::Yes
                    }
                    Key::Escape => {
                        key_text.set(stepper_display(&key_name, key_value.get()));
                        Handled::Yes
                    }
                    _ => Handled::No,
                }
            })
    };
    let value_box = panel()
        .grow(1.0)
        .min_width(px(48.0))
        .height(px(26.0))
        .clip(true)
        .on_focus_within({
            let name = Rc::clone(&name);
            let text = text.clone();
            let value = value.clone();
            let commit_typed = Rc::clone(&commit_typed);
            move |inside| {
                if inside {
                    text.set(stepper_edit_text(&name, value.get()));
                } else {
                    commit_typed();
                }
            }
        })
        .child(field);
    row()
        .width(px(STEPPER_WIDTH))
        .height(px(OPTION_CONTROL_HEIGHT))
        .shrink(0.0)
        .background(KAGE_BG)
        .border(1.0)
        .border_color(KAGE_LINE)
        .corner_radius(8.0)
        .clip(true)
        .child(step_button(
            "Less",
            value.clone(),
            -step,
            bounds,
            Rc::clone(&step_to),
        ))
        .child(value_box)
        .child(step_button("More", value, step, bounds, step_to))
}

/// One end of a [`number_stepper`]: a 26px icon button that asks `step_to`
/// for one step of `delta`, and keeps asking while the press is held.
/// Enter or Space asks once while the button holds the keyboard focus. A
/// press never moves the focus, so the value field keeps it. The icon dims
/// once the value sits on this button's bound, as the reference ghosted
/// its button.
fn step_button(
    label: &'static str,
    value: RwSignal<f64>,
    delta: f64,
    bounds: (f64, f64),
    step_to: Rc<dyn Fn(f64)>,
) -> Element<Panel> {
    let at_bound = {
        let value = value.clone();
        move || {
            let current = value.get();
            (delta < 0.0 && current <= bounds.0) || (delta > 0.0 && current >= bounds.1)
        }
    };
    // The timer that keeps a held press stepping, and whether the press on
    // the button is the pointer's, so the release that ends it runs no
    // second step.
    let held = Rc::new(RefCell::new(None::<TimerHandle>));
    let pointer_held = Rc::new(Cell::new(false));
    let stop: Rc<dyn Fn()> = Rc::new({
        let held = Rc::clone(&held);
        move || {
            *held.borrow_mut() = None;
        }
    });
    let start: Rc<dyn Fn()> = {
        let step_to = Rc::clone(&step_to);
        let held = Rc::clone(&held);
        Rc::new(move || {
            let repeat = Rc::clone(&step_to);
            let slot = Rc::clone(&held);
            *held.borrow_mut() = Some(after_cancellable(STEP_HOLD_DELAY, move || {
                repeat(delta);
                let tick = Rc::clone(&repeat);
                *slot.borrow_mut() = Some(every(STEP_REPEAT_PERIOD, move || {
                    tick(delta);
                }));
            }));
        })
    };
    panel()
        .width(px(STEP_BUTTON_SIZE))
        .height(px(STEP_BUTTON_SIZE))
        .shrink(0.0)
        .align_items(Align::Center)
        .justify_content(Justify::Center)
        .role(Role::Button)
        .accessible_label(label)
        .activate_on_keys()
        .keeps_focus()
        .cursor(Cursor::Pointer)
        .hover(|patch| patch.background(KAGE_FILL_HOVER))
        .pressed(|patch| patch.background(KAGE_RAISED))
        .on_button_down({
            let step_to = Rc::clone(&step_to);
            let start = Rc::clone(&start);
            let pointer_held = Rc::clone(&pointer_held);
            move |event| {
                if event.button != PointerButton::Primary {
                    return Handled::No;
                }
                pointer_held.set(true);
                step_to(delta);
                start();
                Handled::Yes
            }
        })
        .on_button_up({
            let stop = Rc::clone(&stop);
            let pointer_held = Rc::clone(&pointer_held);
            move |event| {
                stop();
                let inside = event.position.x >= 0.0
                    && event.position.x < STEP_BUTTON_SIZE
                    && event.position.y >= 0.0
                    && event.position.y < STEP_BUTTON_SIZE;
                if !inside {
                    pointer_held.set(false);
                }
            }
        })
        .on_drag({
            let stop = Rc::clone(&stop);
            move |step| match step {
                Drag::Ended => {
                    stop();
                    Handled::No
                }
                _ => Handled::No,
            }
        })
        .on_press({
            let step_to = Rc::clone(&step_to);
            let pointer_held = Rc::clone(&pointer_held);
            move || {
                if pointer_held.replace(false) {
                    return;
                }
                step_to(delta);
            }
        })
        .child(settings_icon(
            if delta < 0.0 {
                include_str!("../../assets/icons/minus.svg")
            } else {
                include_str!("../../assets/icons/plus.svg")
            },
            move || ColorValue::from(if at_bound() { KAGE_FAINT } else { KAGE_MUTED }),
        ))
}

/// A monospace value, as paths, keys and numbers read.
fn mono_text(text: impl Into<Value<String>>, size: f32) -> Element<Label> {
    label(text)
        .text_size(size)
        .family(FontFamily::from(GenericFamily::Monospace))
}

/// Model Providers: the configured providers with their key state, an
/// editor for each one, and the ACP agents the config lists.
///
/// A row shows what the snapshot knows and opens the form prefilled. A new
/// provider is added from the registered ones or as a custom entry. Every
/// write goes through `_kage/config/set`, and the page redraws from the
/// snapshot the engine answers with.
fn providers(
    store: &Rc<StoreCell>,
    providers: &RwSignal<Vec<ProviderRow>>,
    logos: &RwSignal<HashMap<String, ProviderLogo>>,
) -> AnyElement {
    ProviderPanel::new(Rc::clone(store), providers.clone(), logos.clone()).view()
}

/// The signals the providers page shares, cloned into each closure.
#[derive(Clone)]
struct ProviderPanel {
    store: Rc<StoreCell>,
    /// The bridge's provider list, read only as the refresh tick.
    providers: RwSignal<Vec<ProviderRow>>,
    /// The fetched catalog logos by provider id.
    logos: RwSignal<HashMap<String, ProviderLogo>>,
    editing: RwSignal<bool>,
    id: RwSignal<String>,
    /// The provider's display name, for the form's title.
    title: RwSignal<String>,
    /// The key variable kage reads for a registered provider, shown as the
    /// variable field's placeholder.
    env_hint: RwSignal<String>,
    registered: RwSignal<bool>,
    kind: RwSignal<String>,
    url: RwSignal<String>,
    key_from: RwSignal<String>,
    key_env: RwSignal<String>,
    key: RwSignal<String>,
    headers: RwSignal<String>,
    models: RwSignal<String>,
    error: RwSignal<Option<String>>,
    test: RwSignal<Option<u64>>,
    save: RwSignal<Option<u64>>,
    choosing: RwSignal<bool>,
    /// Whether the form adds a provider the config does not hold yet.
    fresh: RwSignal<bool>,
    /// The table a new provider starts from, as a directory import or the
    /// local server preset fills it.
    start: RwSignal<serde_json::Map<String, serde_json::Value>>,
    /// The provider directory picker.
    directory: directory::Picker,
    acp_open: RwSignal<Option<String>>,
    /// The name a new ACP agent is saved under.
    acp_name: RwSignal<String>,
    /// Why the ACP agent form cannot save.
    acp_error: RwSignal<Option<String>>,
    /// The ACP agent write in flight, to close the form once it lands.
    acp_save: RwSignal<Option<u64>>,
    acp_command: RwSignal<String>,
    acp_args: RwSignal<String>,
    acp_env: RwSignal<String>,
}

impl ProviderPanel {
    fn new(
        store: Rc<StoreCell>,
        providers: RwSignal<Vec<ProviderRow>>,
        logos: RwSignal<HashMap<String, ProviderLogo>>,
    ) -> Self {
        Self {
            store,
            providers,
            logos,
            editing: RwSignal::new(false),
            id: RwSignal::new(String::new()),
            title: RwSignal::new(String::new()),
            env_hint: RwSignal::new(String::new()),
            registered: RwSignal::new(false),
            kind: RwSignal::new("openai".to_owned()),
            url: RwSignal::new(String::new()),
            key_from: RwSignal::new("env".to_owned()),
            key_env: RwSignal::new(String::new()),
            key: RwSignal::new(String::new()),
            headers: RwSignal::new(String::new()),
            models: RwSignal::new(String::new()),
            error: RwSignal::new(None),
            test: RwSignal::new(None),
            save: RwSignal::new(None),
            choosing: RwSignal::new(false),
            fresh: RwSignal::new(false),
            start: RwSignal::new(serde_json::Map::new()),
            directory: directory::Picker::new(),
            acp_open: RwSignal::new(None),
            acp_name: RwSignal::new(String::new()),
            acp_error: RwSignal::new(None),
            acp_save: RwSignal::new(None),
            acp_command: RwSignal::new(String::new()),
            acp_args: RwSignal::new(String::new()),
            acp_env: RwSignal::new(String::new()),
        }
    }

    fn snapshot(&self) -> super::settings_data::Snapshot {
        self.store
            .borrow()
            .config()
            .map(super::settings_data::Snapshot::parse)
            .unwrap_or_default()
    }

    /// The rows to draw, after the bridge's list refreshes.
    fn detail_rows(&self) -> Vec<super::settings_data::ProviderRow> {
        self.providers.with(|_| ());
        super::settings_data::provider_rows(&self.snapshot(), None)
    }

    fn open(&self, row: super::settings_data::ProviderRow) {
        let snapshot = self.snapshot();
        let (kind, url, env, headers, models) = if row.custom {
            let custom = snapshot
                .providers
                .custom
                .get(&row.id)
                .cloned()
                .unwrap_or_default();
            (
                custom.kind.clone().unwrap_or_else(|| "openai".to_owned()),
                custom.base_url.clone(),
                custom.api_key_env.clone().unwrap_or_default(),
                custom
                    .headers
                    .iter()
                    .map(|(name, value)| format!("{name}: {value}"))
                    .collect::<Vec<_>>()
                    .join("\n"),
                custom
                    .models
                    .iter()
                    .map(|model| {
                        super::settings_data::model_line(
                            &model.id,
                            Some(model.name.as_str()),
                            model.context,
                        )
                    })
                    .collect::<Vec<_>>()
                    .join("\n"),
            )
        } else {
            let tuning = snapshot
                .providers
                .overrides
                .get(&row.id)
                .cloned()
                .unwrap_or_default();
            (
                "openai".to_owned(),
                tuning.base_url.clone().unwrap_or_default(),
                tuning.api_key_env.clone().unwrap_or_default(),
                tuning
                    .headers
                    .iter()
                    .map(|(name, value)| format!("{name}: {value}"))
                    .collect::<Vec<_>>()
                    .join("\n"),
                String::new(),
            )
        };
        self.registered.set(!row.custom);
        self.title.set(row.label.clone());
        self.env_hint.set(row.key_env.clone().unwrap_or_default());
        self.key_from.set(
            match row.key_source.as_deref() {
                Some("missing") if env.is_empty() => "paste",
                Some("unneeded") => "none",
                _ => "env",
            }
            .to_owned(),
        );
        self.id.set(row.id);
        self.kind.set(kind);
        self.url.set(url);
        self.key_env.set(env);
        self.headers.set(headers);
        self.models.set(models);
        self.fresh.set(false);
        self.start.set(serde_json::Map::new());
        self.key.set(String::new());
        self.error.set(None);
        self.test.set(None);
        self.save.set(None);
        self.editing.set(true);
    }

    /// Opens the form on a custom provider the config does not hold yet,
    /// named `id` and filled from `entry`, the `[providers.custom.<id>]`
    /// table it starts from. Saving keeps what the form does not show of
    /// `entry`, such as its display name and model prices.
    fn open_new(&self, id: &str, entry: serde_json::Map<String, serde_json::Value>) {
        let text = |key: &str| {
            entry
                .get(key)
                .and_then(serde_json::Value::as_str)
                .unwrap_or_default()
                .to_owned()
        };
        let env = entry.get("api_key_env").and_then(serde_json::Value::as_str);
        self.registered.set(false);
        self.fresh.set(true);
        self.title.set(text("display_name"));
        self.env_hint.set(String::new());
        self.key_from
            .set(if env == Some("") { "none" } else { "env" }.to_owned());
        self.key_env.set(env.unwrap_or_default().to_owned());
        self.id.set(id.to_owned());
        self.kind.set(
            entry
                .get("kind")
                .and_then(serde_json::Value::as_str)
                .unwrap_or("openai")
                .to_owned(),
        );
        self.url.set(text("base_url"));
        self.headers.set(String::new());
        self.models.set(super::settings_data::model_lines(
            entry
                .get("models")
                .and_then(serde_json::Value::as_array)
                .map_or(&[], Vec::as_slice),
        ));
        self.start.set(entry);
        self.key.set(String::new());
        self.error.set(None);
        self.test.set(None);
        self.save.set(None);
        self.choosing.set(false);
        self.editing.set(true);
    }

    /// Opens the ACP agent form on agent `name`, a new one when empty,
    /// filled with its command, arguments and environment lines.
    fn open_agent(&self, name: &str, command: &str, args: &str, env: &str) {
        self.acp_name.set(String::new());
        self.acp_command.set(command.to_owned());
        self.acp_args.set(args.to_owned());
        self.acp_env.set(env.to_owned());
        self.acp_error.set(None);
        self.acp_save.set(None);
        self.choosing.set(false);
        self.acp_open.set(Some(name.to_owned()));
    }

    /// The model lines a successful connection test found, when it found
    /// any, for a custom provider to take instead of typing them.
    fn tested_models(&self) -> Option<String> {
        self.providers.with(|_| ());
        let request = self.test.get()?;
        let store = self.store.borrow();
        let result = store.test_result(request).filter(|result| result.ok)?;
        let lines: Vec<String> = result
            .models
            .iter()
            .map(|model| {
                super::settings_data::model_line(&model.id, model.name.as_deref(), model.context)
            })
            .collect();
        (!lines.is_empty()).then(|| lines.join("\n"))
    }

    fn parsed_headers(&self) -> std::collections::BTreeMap<String, String> {
        self.headers
            .get()
            .lines()
            .filter_map(|line| line.split_once(':'))
            .map(|(name, value)| (name.trim().to_owned(), value.trim().to_owned()))
            .filter(|(name, _)| !name.is_empty())
            .collect()
    }

    fn test_connection(&self) {
        let request = self
            .store
            .borrow_mut()
            .config_test(kage_client::wire::ProviderProbe {
                id: self.id.get(),
                kind: Some(self.kind.get()),
                base_url: Some(self.url.get()).filter(|url| !url.is_empty()),
                api_key_env: Some(self.key_env.get()).filter(|env| !env.is_empty()),
                api_key: Some(self.key.get()).filter(|key| !key.trim().is_empty()),
                models_url: None,
                headers: self.parsed_headers(),
            });
        self.test.set(Some(request));
    }

    fn save_form(&self) {
        self.error.set(None);
        let id = self.id.get();
        let registered = self.registered.get();
        let url = self.url.get();
        if !registered
            && (id.is_empty()
                || !id
                    .chars()
                    .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-'))
        {
            self.error.set(Some(
                "Name the provider with lowercase letters, digits or dashes.".to_owned(),
            ));
            return;
        }
        if !url.is_empty() && !url.starts_with("http://") && !url.starts_with("https://") {
            self.error.set(Some(
                "The base URL must start with http:// or https://.".to_owned(),
            ));
            return;
        }
        let path = super::settings_data::provider_path(&id, registered);
        let saved = self
            .store
            .borrow()
            .config()
            .and_then(|config| path.iter().try_fold(config, |at, part| at.get(part)))
            .and_then(|existing| existing.as_object().cloned());
        let fresh = self.fresh.get();
        if fresh && !registered && saved.is_some() {
            self.error.set(Some(format!(
                "A provider named {id} already exists. Pick another name, or edit that one."
            )));
            return;
        }
        if self.key_from.get() == "paste"
            && self.key.get().trim().is_empty()
            && self
                .snapshot()
                .key_state(&id)
                .map(|key| key.source.as_str())
                != Some("auth")
        {
            self.error.set(Some(
                "Paste the API key, or pick another key source.".to_owned(),
            ));
            return;
        }
        let mut entry = if fresh {
            self.start.get()
        } else {
            saved.unwrap_or_default()
        };
        fn put(
            entry: &mut serde_json::Map<String, serde_json::Value>,
            name: &str,
            value: Option<serde_json::Value>,
        ) {
            match value {
                Some(value) => {
                    entry.insert(name.to_owned(), value);
                }
                None => {
                    entry.remove(name);
                }
            }
        }
        put(
            &mut entry,
            "base_url",
            (!url.is_empty()).then(|| serde_json::json!(url)),
        );
        let env = self.key_env.get();
        put(
            &mut entry,
            "api_key_env",
            match self.key_from.get().as_str() {
                "none" => Some(serde_json::json!("")),
                "env" if !env.is_empty() => Some(serde_json::json!(env)),
                _ => None,
            },
        );
        let header_map = self.parsed_headers();
        put(
            &mut entry,
            "headers",
            (!header_map.is_empty()).then(|| serde_json::json!(header_map)),
        );
        if !registered {
            put(&mut entry, "kind", Some(serde_json::json!(self.kind.get())));
            let parsed = super::settings_data::model_entries(
                &self.models.get(),
                entry
                    .get("models")
                    .and_then(serde_json::Value::as_array)
                    .map_or(&[], Vec::as_slice),
            );
            put(&mut entry, "models", Some(serde_json::json!(parsed)));
        }
        super::settings_data::drop_snapshot_defaults(&mut entry);
        let value = if entry.is_empty() {
            None
        } else {
            Some(serde_json::Value::Object(entry))
        };
        let path_refs: Vec<&str> = path.iter().map(String::as_str).collect();
        let request = self.store.borrow_mut().config_set(&path_refs, value);
        let pasted = self.key.get();
        if !pasted.trim().is_empty() {
            self.store.borrow_mut().save_key(&id, Some(pasted));
        }
        self.save.set(Some(request));
    }

    fn delete(&self) {
        let id = self.id.get();
        let path = super::settings_data::provider_path(&id, self.registered.get());
        let path_refs: Vec<&str> = path.iter().map(String::as_str).collect();
        let request = self.store.borrow_mut().config_set(&path_refs, None);
        self.store.borrow_mut().save_key(&id, None);
        self.save.set(Some(request));
    }

    fn view(&self) -> AnyElement {
        close_when_saved(
            {
                let editing = self.editing.clone();
                move || editing.set(false)
            },
            self.save.clone(),
            {
                let providers = self.providers.clone();
                move || providers.with(|_| ())
            },
            {
                let store = Rc::clone(&self.store);
                move |request| store.borrow().write_outcome(request).cloned()
            },
        );
        let this = self.clone();
        column()
            .width(pct(100.0))
            .gap(Size {
                width: 0.0,
                height: 10.0,
            })
            .child(
                show(
                    {
                        let editing = self.editing.clone();
                        let picking = self.directory.open.clone();
                        let agent = self.acp_open.clone();
                        move || !editing.get() && picking.get().is_none() && agent.get().is_none()
                    },
                    {
                        let this = this.clone();
                        move || this.list()
                    },
                )
                .width(pct(100.0)),
            )
            .child(
                show(
                    {
                        let editing = self.editing.clone();
                        let picking = self.directory.open.clone();
                        move || !editing.get() && picking.get().is_some()
                    },
                    {
                        let this = this.clone();
                        move || this.picker()
                    },
                )
                .width(pct(100.0)),
            )
            .child(
                show(
                    {
                        let agent = self.acp_open.clone();
                        move || agent.get().is_some()
                    },
                    {
                        let this = this.clone();
                        move || this.acp_form()
                    },
                )
                .width(pct(100.0)),
            )
            .child(
                show(
                    {
                        let editing = self.editing.clone();
                        move || editing.get()
                    },
                    {
                        let this = this.clone();
                        move || this.form()
                    },
                )
                .width(pct(100.0)),
            )
            .into_any()
    }

    fn list(&self) -> AnyElement {
        let this = self.clone();
        column()
            .width(pct(100.0))
            .gap(Size {
                width: 0.0,
                height: 8.0,
            })
            .child(show(
                {
                    let choosing = self.choosing.clone();
                    move || !choosing.get()
                },
                {
                    let this = this.clone();
                    move || {
                        settings_action_group("Providers", "Add provider", {
                            let choosing = this.choosing.clone();
                            move || choosing.set(true)
                        })
                    }
                },
            ))
            .child(show(
                {
                    let choosing = self.choosing.clone();
                    move || choosing.get()
                },
                {
                    let this = this.clone();
                    move || this.chooser()
                },
            ))
            .child(show(
                {
                    let choosing = self.choosing.clone();
                    move || !choosing.get()
                },
                {
                    let this = this.clone();
                    move || {
                        column()
                            .width(pct(100.0))
                            .gap(Size {
                                width: 0.0,
                                height: 8.0,
                            })
                            .child(this.groups())
                            .child(this.empty_note())
                            .child(this.acp_section())
                            .child(note("Providers kage registers itself become usable with a key; edits to them are saved as overrides. Custom providers are saved whole under [providers.custom] in config.toml. Keys stay with the engine."))
                    }
                },
            ))
            .into_any()
    }

    fn groups(&self) -> AnyElement {
        let this = self.clone();
        let mut list = column().width(pct(100.0)).gap(Size {
            width: 0.0,
            height: 8.0,
        });
        for (title, needs) in [("Ready", false), ("Needs a key", true)] {
            list = list.child(
                show(
                    {
                        let this = this.clone();
                        move || {
                            this.detail_rows()
                                .iter()
                                .any(|row| row.needs_key() == needs)
                        }
                    },
                    {
                        let this = this.clone();
                        move || {
                            let count = {
                                let this = this.clone();
                                move || {
                                    this.detail_rows()
                                        .iter()
                                        .filter(|row| row.needs_key() == needs)
                                        .count()
                                }
                            };
                            let rows = {
                                let this = this.clone();
                                move || {
                                    this.detail_rows()
                                        .into_iter()
                                        .filter(|row| row.needs_key() == needs)
                                        .collect::<Vec<_>>()
                                }
                            };
                            column()
                                .width(pct(100.0))
                                .child(subgroup(format!("{title} \u{b7} {}", count())))
                                .child(
                                    settings_box().child(
                                        for_each(rows, |row| row.id.clone(), {
                                            let this = this.clone();
                                            move |entry| this.row(entry)
                                        })
                                        .column(),
                                    ),
                                )
                                .child(panel().height(px(6.0)))
                        }
                    },
                )
                .width(pct(100.0)),
            );
        }
        list.into_any()
    }

    fn row(&self, entry: super::settings_data::ProviderRow) -> AnyElement {
        let this = self.clone();
        let protocol = entry.protocol.clone().unwrap_or_default();
        let has_protocol = entry.protocol.is_some();
        let needs_key = entry.needs_key();
        let runnable = self
            .store
            .borrow()
            .models()
            .and_then(|catalog| catalog.iter().find(|provider| provider.id == entry.id))
            .map_or(entry.models.len(), |provider| provider.models.len());
        let meta = {
            let mut parts = Vec::new();
            if needs_key {
                parts.push(
                    entry
                        .key_env
                        .clone()
                        .unwrap_or_else(|| "API key".to_owned()),
                );
            }
            if let Some(url) = &entry.base_url {
                parts.push(url.clone());
            }
            match runnable {
                0 => {}
                1 => parts.push("1 model".to_owned()),
                n => parts.push(format!("{n} models")),
            }
            if !entry.headers.is_empty() {
                parts.push(format!("headers: {}", entry.headers.join(", ")));
            }
            parts.join(" \u{b7} ")
        };
        let has_meta = !meta.is_empty();
        let key_line = entry.key_line();
        let key_tone = Tone::key(&entry);
        let label_text = entry.label.clone();
        let custom = entry.custom;
        let tile = logo_tile(&entry.id, &self.logos, 28.0);
        row()
            .width(pct(100.0))
            .padding_xy(Size {
                width: 16.0,
                height: 10.0,
            })
            .gap(Size {
                width: 12.0,
                height: 0.0,
            })
            .align_items(Align::Center)
            .border_edges(Edges {
                top: 1.0,
                right: 0.0,
                bottom: 0.0,
                left: 0.0,
            })
            .border_color(KAGE_SUBTLE)
            .hover(|patch| patch.background(ColorToken::SURFACE_HOVER))
            .focusable()
            .accessible_label(label_text.clone())
            .cursor(Cursor::Pointer)
            .on_press(move || this.open(entry.clone()))
            .child(tile)
            .child(
                column()
                    .grow(1.0)
                    .min_width(px(0.0))
                    .child(
                        row()
                            .gap(Size {
                                width: 6.0,
                                height: 0.0,
                            })
                            .align_items(Align::Center)
                            .child(
                                label(label_text)
                                    .text_size(13.0)
                                    .max_lines(Some(1))
                                    .text_color(KAGE_INK),
                            )
                            .child(show(move || has_protocol, {
                                let protocol = protocol.clone();
                                move || small_badge(protocol.clone(), Tone::plain())
                            }))
                            .child(show(
                                move || custom,
                                || small_badge("config.toml".to_owned(), Tone::plain()),
                            )),
                    )
                    .child(show(
                        move || has_meta,
                        move || {
                            mono_text(meta.clone(), 11.5)
                                .max_lines(Some(1))
                                .text_color(KAGE_FAINT)
                        },
                    )),
            )
            .child(if needs_key {
                row()
                    .shrink(0.0)
                    .gap(Size {
                        width: 4.0,
                        height: 0.0,
                    })
                    .align_items(Align::Center)
                    .child(label("Add key").text_size(12.0).text_color(KAGE_MUTED))
                    .child(settings_icon(
                        include_str!("../../assets/icons/chevron-right.svg"),
                        ColorValue::from(KAGE_FAINT),
                    ))
                    .into_any()
            } else {
                small_badge(key_line, key_tone).into_any()
            })
            .into_any()
    }

    /// The note shown while no provider is set up and no agent listed.
    fn empty_note(&self) -> AnyElement {
        let this = self.clone();
        show(
            move || this.detail_rows().is_empty() && this.snapshot().acp.agents.is_empty(),
            || note("No providers set up yet."),
        )
        .into_any()
    }

    /// What a new provider can start from: a registered provider not set
    /// up yet, a directory to import from, or an endpoint of the user's.
    fn chooser(&self) -> AnyElement {
        let snapshot = self.snapshot();
        let known: Vec<String> = self.detail_rows().into_iter().map(|row| row.id).collect();
        let mut registered = chip_row();
        for (id, key) in &snapshot.provider_keys {
            if known.contains(id) || snapshot.providers.custom.contains_key(id) {
                continue;
            }
            let row = super::settings_data::ProviderRow {
                id: id.clone(),
                label: key.name.clone().unwrap_or_else(|| id.clone()),
                protocol: None,
                base_url: None,
                key_env: Some(key.env.clone()).filter(|env| !env.is_empty()),
                key_source: Some(key.source.clone()),
                headers: Vec::new(),
                models: Vec::new(),
                custom: false,
            };
            let this = self.clone();
            let name = row.label.clone();
            registered = registered.child(pick_chip(
                Some(logo_tile(id, &self.logos, 20.0)),
                name,
                move || {
                    this.open(row.clone());
                    this.fresh.set(true);
                    this.choosing.set(false);
                },
            ));
        }
        let models_dev = self.clone();
        let api_json = self.clone();
        let local = self.clone();
        let custom = self.clone();
        let agent = self.clone();
        let cancel = self.choosing.clone();
        let icon = |svg: &'static str| Some(settings_icon(svg, KAGE_MUTED).into_any());
        column()
            .width(pct(100.0))
            .gap(Size {
                width: 0.0,
                height: 8.0,
            })
            .child(settings_action_group("Add provider", "Cancel", move || {
                cancel.set(false)
            }))
            .child(note("A provider kage knows: give it a key."))
            .child(registered)
            .child(note("Or import one from a directory."))
            .child(
                chip_row()
                    .child(pick_chip(
                        icon(include_str!("../../assets/icons/globe.svg")),
                        "From models.dev",
                        move || {
                            models_dev.choosing.set(false);
                            models_dev.open_directory(false);
                        },
                    ))
                    .child(pick_chip(
                        icon(include_str!("../../assets/icons/file.svg")),
                        "api.json",
                        move || {
                            api_json.choosing.set(false);
                            api_json.open_directory(true);
                        },
                    )),
            )
            .child(note("Or an endpoint of your own."))
            .child(
                chip_row()
                    .child(pick_chip(None, "Local server (Ollama)", move || {
                        let mut entry = serde_json::Map::new();
                        entry.insert(
                            "base_url".to_owned(),
                            serde_json::json!("http://localhost:11434/v1"),
                        );
                        entry.insert("api_key_env".to_owned(), serde_json::json!(""));
                        local.open_new("local", entry);
                    }))
                    .child(pick_chip(None, "Custom", move || {
                        custom.open_new("", serde_json::Map::new());
                    }))
                    .child(pick_chip(
                        icon(include_str!("../../assets/icons/bot.svg")),
                        "ACP agent",
                        move || agent.open_agent("", "", "", ""),
                    )),
            )
            .into_any()
    }

    fn form(&self) -> AnyElement {
        let this = self.clone();
        let new = self.fresh.get();
        let registered = self.registered.get();
        let test = {
            let this = self.clone();
            move || {
                let this = this.clone();
                let tone = this.clone();
                label(move || {
                    let request = this.test.get();
                    this.providers.with(|_| ());
                    let Some(request) = request else {
                        return String::new();
                    };
                    match this.store.borrow().test_result(request) {
                        None => "Testing the connection\u{2026}".to_owned(),
                        Some(result) if result.ok => {
                            format!("Connected: {} models", result.models.len())
                        }
                        Some(result) => format!("Failed: {}", result.message),
                    }
                })
                .width(pct(100.0))
                .text_size(11.5)
                .text_color({
                    move || {
                        tone.providers.with(|_| ());
                        let outcome = tone.test.get().and_then(|request| {
                            tone.store
                                .borrow()
                                .test_result(request)
                                .map(|result| result.ok)
                        });
                        ColorValue::from(match outcome {
                            Some(true) => KAGE_OK,
                            Some(false) => KAGE_DANGER,
                            None => KAGE_MUTED,
                        })
                    }
                })
            }
        };
        let saved = {
            let this = self.clone();
            move || {
                let this = this.clone();
                label(move || {
                    let request = this.save.get();
                    this.providers.with(|_| ());
                    let Some(request) = request else {
                        return String::new();
                    };
                    match this.store.borrow().write_outcome(request) {
                        None => "Saving\u{2026}".to_owned(),
                        Some(Ok(())) => "Saved.".to_owned(),
                        Some(Err(why)) => format!("Not saved: {why}"),
                    }
                })
                .width(pct(100.0))
                .text_size(11.5)
                .text_color(KAGE_MUTED)
            }
        };
        let back = self.editing.clone();
        let do_test = {
            let this = self.clone();
            move || this.test_connection()
        };
        let do_save = {
            let this = self.clone();
            move || this.save_form()
        };
        let do_delete = {
            let this = self.clone();
            move || this.delete()
        };
        let error = self.error.clone();
        let key_from = self.key_from.clone();
        let title_this = self.clone();

        column()
            .width(pct(100.0))
            .gap(Size {
                width: 0.0,
                height: 8.0,
            })
            .child(
                row()
                    .align_items(Align::Center)
                    .gap(Size {
                        width: 8.0,
                        height: 0.0,
                    })
                    .child(
                        label(move || {
                            let title = title_this.title.get();
                            if !title.is_empty() {
                                return title;
                            }
                            let id = title_this.id.get();
                            if id.is_empty() {
                                "New provider".to_owned()
                            } else {
                                id
                            }
                        })
                        .text_size(13.0)
                        .weight(FontWeight::SEMI_BOLD)
                        .text_color(KAGE_INK_STRONG),
                    )
                    .child(spacer().grow(1.0))
                    .child(form_button("Back", Press::Plain, move || back.set(false))),
            )
            .child(
                settings_box()
                    .child(show(move || new && !registered, {
                        let id = self.id.clone();
                        move || {
                            settings_row(
                                "Name",
                                "The id in config.toml and model names.",
                                framed(text_input(id.clone())),
                            )
                        }
                    }))
                    .child(show(move || !registered, {
                        let kind = self.kind.clone();
                        move || {
                            settings_row(
                                "API protocol",
                                "How the endpoint speaks.",
                                segments(&["openai", "anthropic", "gemini"], kind.clone()),
                            )
                        }
                    }))
                    .child(settings_row(
                        "Base URL",
                        "The endpoint root.",
                        framed(text_input(self.url.clone())),
                    ))
                    .child(settings_row(
                        "Key source",
                        "An environment variable, a key typed once, or none.",
                        segments(&["env", "paste", "none"], key_from),
                    ))
                    .child(show(
                        {
                            let this = this.clone();
                            move || this.key_from.get() == "env"
                        },
                        {
                            let env = self.key_env.clone();
                            let hint = self.env_hint.clone();
                            let id = self.id.clone();
                            move || {
                                let hint = hint.clone();
                                let id = id.clone();
                                settings_row(
                                    "API key variable",
                                    "Read from the engine's environment.",
                                    framed(text_input(env.clone()).placeholder(move || {
                                        let hint = hint.get();
                                        let id = id.get();
                                        if !hint.is_empty() || id.is_empty() {
                                            hint
                                        } else {
                                            format!("{}_API_KEY", id.to_uppercase())
                                        }
                                    })),
                                )
                            }
                        },
                    ))
                    .child(show(
                        {
                            let this = this.clone();
                            move || this.key_from.get() == "paste"
                        },
                        {
                            let key = self.key.clone();
                            move || {
                                settings_row(
                                    "API key",
                                    "Stored in the engine's credential store.",
                                    framed(text_input(key.clone()).password(true)),
                                )
                            }
                        },
                    ))
                    .child(settings_row(
                        "Headers",
                        "One Name: value per line.",
                        framed(text_area(self.headers.clone()).min_lines(2)),
                    ))
                    .child(show(move || !registered, {
                        let models = self.models.clone();
                        move || {
                            settings_row(
                                "Models",
                                "One per line: id | name | context.",
                                framed(text_area(models.clone()).min_lines(2)),
                            )
                        }
                    })),
            )
            .child(show(
                {
                    let error = error.clone();
                    move || error.get().is_some()
                },
                move || {
                    let error = error.clone();
                    label(move || error.get().unwrap_or_default())
                        .width(pct(100.0))
                        .text_size(11.0)
                        .text_color(ColorToken::ERROR)
                },
            ))
            .child(show(
                {
                    let test = self.test.clone();
                    let save = self.save.clone();
                    move || test.get().is_some() || save.get().is_some()
                },
                move || {
                    column()
                        .width(pct(100.0))
                        .gap(Size {
                            width: 0.0,
                            height: 4.0,
                        })
                        .child(test())
                        .child(saved())
                },
            ))
            .child(show(
                {
                    let this = this.clone();
                    move || !registered && this.tested_models().is_some()
                },
                {
                    let this = this.clone();
                    move || {
                        let count = this
                            .tested_models()
                            .map_or(0, |lines| lines.lines().count());
                        let fill = this.clone();
                        row().child(form_button(
                            if count == 1 {
                                "Use the 1 model it serves".to_owned()
                            } else {
                                format!("Use the {count} models it serves")
                            },
                            Press::Plain,
                            move || {
                                if let Some(lines) = fill.tested_models() {
                                    fill.models.set(lines);
                                }
                            },
                        ))
                    }
                },
            ))
            .child(
                row()
                    .gap(Size {
                        width: 8.0,
                        height: 0.0,
                    })
                    .child(form_button(
                        "Test connection",
                        Press::Plain,
                        do_test.clone(),
                    ))
                    .child(form_button("Save", Press::Primary, do_save.clone()))
                    .child(show(move || !new, {
                        let do_delete = do_delete.clone();
                        move || {
                            let pressed = do_delete.clone();
                            form_button("Delete", Press::Danger, pressed)
                        }
                    })),
            )
            .into_any()
    }

    fn acp_section(&self) -> AnyElement {
        let this = self.clone();
        let snapshot = self.snapshot();
        let count = snapshot.acp.agents.len();
        column()
            .gap(Size {
                width: 0.0,
                height: 6.0,
            })
            .child(show(move || count > 0, {
                let this = this.clone();
                move || {
                    let rows = this.acp_rows();
                    column()
                        .gap(Size {
                            width: 0.0,
                            height: 0.0,
                        })
                        .child(subgroup(format!("ACP agents \u{b7} {count}")))
                        .child(rows)
                        .child(panel().height(px(6.0)))
                }
            }))
            .into_any()
    }

    fn acp_rows(&self) -> AnyElement {
        let this = self.clone();
        let agents = self.snapshot().acp.agents;
        let mut rows = settings_box();
        for (name, agent) in agents {
            let line = std::iter::once(agent.command.clone())
                .chain(agent.args.iter().cloned())
                .collect::<Vec<_>>()
                .join(" ");
            let opener = this.clone();
            let id = name.clone();
            let set_command = agent.command.clone();
            let set_args = agent.args.join("\n");
            let set_env = agent
                .env
                .iter()
                .map(|(key, value)| format!("{key}={value}"))
                .collect::<Vec<_>>()
                .join("\n");
            let tile = logo_tile(&name, &this.logos, 28.0);
            rows = rows.child(
                row()
                    .width(pct(100.0))
                    .padding_xy(Size {
                        width: 16.0,
                        height: 10.0,
                    })
                    .gap(Size {
                        width: 12.0,
                        height: 0.0,
                    })
                    .align_items(Align::Center)
                    .border_edges(Edges {
                        top: 1.0,
                        right: 0.0,
                        bottom: 0.0,
                        left: 0.0,
                    })
                    .border_color(KAGE_SUBTLE)
                    .hover(|patch| patch.background(ColorToken::SURFACE_HOVER))
                    .focusable()
                    .accessible_label(format!("acp:{name}"))
                    .cursor(Cursor::Pointer)
                    .on_press(move || opener.open_agent(&id, &set_command, &set_args, &set_env))
                    .child(tile)
                    .child(
                        column()
                            .grow(1.0)
                            .min_width(px(0.0))
                            .child(
                                row()
                                    .gap(Size {
                                        width: 6.0,
                                        height: 0.0,
                                    })
                                    .align_items(Align::Center)
                                    .child(
                                        label(format!("acp:{name}"))
                                            .text_size(13.0)
                                            .max_lines(Some(1))
                                            .text_color(KAGE_INK),
                                    )
                                    .child(small_badge("acp".to_owned(), Tone::plain())),
                            )
                            .child(
                                label(line)
                                    .text_size(12.0)
                                    .max_lines(Some(1))
                                    .text_color(KAGE_MUTED),
                            ),
                    ),
            );
        }
        rows.into_any()
    }

    /// Agents a new ACP agent can start from: a label, the name, the
    /// command and its arguments.
    const ACP_PRESETS: [(&'static str, &'static str, &'static str, &'static str); 3] = [
        (
            "Claude Code",
            "claude",
            "npx",
            "-y\n@agentclientprotocol/claude-agent-acp",
        ),
        ("Codex", "codex", "npx", "-y\n@zed-industries/codex-acp"),
        ("Gemini CLI", "gemini", "gemini", "--experimental-acp"),
    ];

    /// Queues the ACP agent write the form describes, or says why it
    /// cannot.
    fn save_agent(&self) {
        let name = match self.acp_open.get().unwrap_or_default() {
            name if name.is_empty() => self.acp_name.get().trim().to_owned(),
            name => name,
        };
        if name.is_empty()
            || !name
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
        {
            self.acp_error.set(Some(
                "Name the agent with letters, digits, dashes or underscores.".to_owned(),
            ));
            return;
        }
        if self.acp_open.get().is_some_and(|open| open.is_empty())
            && self.snapshot().acp.agents.contains_key(&name)
        {
            self.acp_error.set(Some(format!(
                "An agent named {name} already exists. Pick another name, or edit that one."
            )));
            return;
        }
        let command = self.acp_command.get().trim().to_owned();
        if command.is_empty() {
            self.acp_error
                .set(Some("Set the command that starts the agent.".to_owned()));
            return;
        }
        let mut entry = serde_json::Map::new();
        entry.insert("command".to_owned(), serde_json::json!(command));
        let args: Vec<String> = self
            .acp_args
            .get()
            .lines()
            .map(str::trim)
            .filter(|arg| !arg.is_empty())
            .map(str::to_owned)
            .collect();
        if !args.is_empty() {
            entry.insert("args".to_owned(), serde_json::json!(args));
        }
        let env: std::collections::BTreeMap<String, String> = self
            .acp_env
            .get()
            .lines()
            .filter_map(|line| line.split_once('='))
            .map(|(key, value)| (key.trim().to_owned(), value.trim().to_owned()))
            .filter(|(key, _)| !key.is_empty())
            .collect();
        if !env.is_empty() {
            entry.insert("env".to_owned(), serde_json::json!(env));
        }
        self.acp_error.set(None);
        let request = self.store.borrow_mut().config_set(
            &["acp", "agents", &name],
            Some(serde_json::Value::Object(entry)),
        );
        self.acp_save.set(Some(request));
    }

    /// The chips that fill a new ACP agent from a known one.
    fn acp_presets(&self) -> Element<Panel> {
        let mut presets = chip_row();
        for (title, preset, command, args) in Self::ACP_PRESETS {
            let this = self.clone();
            presets = presets.child(pick_chip(None, title, move || {
                this.acp_name.set(preset.to_owned());
                this.acp_command.set(command.to_owned());
                this.acp_args.set(args.to_owned());
            }));
        }
        presets
    }

    /// The ACP agent form: a new agent's name and presets, then the
    /// command, arguments and environment, closing once its write lands.
    fn acp_form(&self) -> AnyElement {
        close_when_saved(
            {
                let open = self.acp_open.clone();
                move || open.set(None)
            },
            self.acp_save.clone(),
            {
                let providers = self.providers.clone();
                move || providers.with(|_| ())
            },
            {
                let store = Rc::clone(&self.store);
                move |request| store.borrow().write_outcome(request).cloned()
            },
        );
        let name = self.acp_open.get().unwrap_or_default();
        let adding = name.is_empty();
        let status = {
            let this = self.clone();
            move || {
                this.providers.with(|_| ());
                if let Some(why) = this.acp_error.get() {
                    return Some(why);
                }
                let request = this.acp_save.get()?;
                match this.store.borrow().write_outcome(request) {
                    None => Some("Saving\u{2026}".to_owned()),
                    Some(Ok(())) => None,
                    Some(Err(why)) => Some(format!("Not saved: {why}")),
                }
            }
        };
        let shown = status.clone();
        let save = self.clone();
        let delete = self.clone();
        let back = self.acp_open.clone();
        column()
            .width(pct(100.0))
            .gap(Size {
                width: 0.0,
                height: 10.0,
            })
            .child(
                row()
                    .width(pct(100.0))
                    .align_items(Align::Center)
                    .child(
                        label(if adding {
                            "New ACP agent".to_owned()
                        } else {
                            format!("ACP agent {name}")
                        })
                        .text_size(13.0)
                        .weight(FontWeight::SEMI_BOLD)
                        .text_color(KAGE_INK_STRONG),
                    )
                    .child(spacer().grow(1.0))
                    .child(form_button("Back", Press::Plain, move || back.set(None))),
            )
            .child(show(move || adding, {
                let presets = self.clone();
                move || {
                    column()
                        .width(pct(100.0))
                        .gap(Size {
                            width: 0.0,
                            height: 8.0,
                        })
                        .child(note("Start from a known agent, or fill the fields below."))
                        .child(presets.acp_presets())
                }
            }))
            .child(
                settings_box()
                    .child(show(move || adding, {
                        let name = self.acp_name.clone();
                        move || {
                            settings_row(
                                "Name",
                                "Picked as acp:<name> in the model list.",
                                framed(text_input(name.clone())),
                            )
                        }
                    }))
                    .child(settings_row(
                        "Command",
                        "The executable.",
                        framed(text_input(self.acp_command.clone()).placeholder("command")),
                    ))
                    .child(settings_row(
                        "Args",
                        "One argument per line.",
                        framed(text_area(self.acp_args.clone()).min_lines(2)),
                    ))
                    .child(settings_row(
                        "Env",
                        "One KEY=value per line.",
                        framed(text_area(self.acp_env.clone()).min_lines(2)),
                    )),
            )
            .child(show(
                move || shown().is_some(),
                move || {
                    let status = status.clone();
                    let tone = status.clone();
                    label(move || status().unwrap_or_default())
                        .width(pct(100.0))
                        .text_size(11.5)
                        .text_color(move || {
                            ColorValue::from(if tone().as_deref() == Some("Saving\u{2026}") {
                                KAGE_MUTED
                            } else {
                                KAGE_DANGER
                            })
                        })
                },
            ))
            .child(
                row()
                    .gap(Size {
                        width: 8.0,
                        height: 0.0,
                    })
                    .child(form_button("Save", Press::Primary, move || {
                        save.save_agent()
                    }))
                    .child(show(
                        move || !adding,
                        move || {
                            let delete = delete.clone();
                            form_button("Delete", Press::Danger, move || {
                                let agent = delete.acp_open.get().unwrap_or_default();
                                let request = delete
                                    .store
                                    .borrow_mut()
                                    .config_set(&["acp", "agents", &agent], None);
                                delete.acp_save.set(Some(request));
                            })
                        },
                    )),
            )
            .into_any()
    }
}

/// A one-of-N segmented control over `values`: the picked value sits on
/// a raised chip, and pressing another writes it into `selected`.
fn segments(values: &[&'static str], selected: RwSignal<String>) -> Element<Panel> {
    let mut group = row()
        .height(px(OPTION_CONTROL_HEIGHT))
        .shrink(0.0)
        .padding(px(2.0))
        .gap(Size {
            width: 2.0,
            height: 0.0,
        })
        .background(KAGE_FILL)
        .corner_radius(8.0);
    for &value in values {
        let picked = selected.clone();
        let is_on = {
            let selected = selected.clone();
            move || selected.get() == value
        };
        let fill = is_on.clone();
        let ink = is_on.clone();
        group = group.child(
            panel()
                .height(px(24.0))
                .padding_xy(Size {
                    width: 10.0,
                    height: 0.0,
                })
                .align_items(Align::Center)
                .justify_content(Justify::Center)
                .corner_radius(6.0)
                .background(move || {
                    if fill() {
                        ColorValue::from(KAGE_RAISED)
                    } else {
                        ColorValue::from(Color::TRANSPARENT)
                    }
                })
                .role(Role::RadioButton)
                .accessible_label(value)
                .accessible_selected(is_on)
                .focusable()
                .cursor(Cursor::Pointer)
                .on_press(move || picked.set(value.to_owned()))
                .child(label(value).text_size(12.0).text_color(move || {
                    ColorValue::from(if ink() { KAGE_INK_STRONG } else { KAGE_MUTED })
                })),
        );
    }
    group
}

/// A row of chips that wraps, as the provider chooser lays them out.
fn chip_row() -> Element<Panel> {
    row().width(pct(100.0)).wrap(true).gap(Size {
        width: 6.0,
        height: 6.0,
    })
}

/// A 30px rounded chip, as the provider chooser lists what a new provider
/// can start from, led by `lead` when given.
fn pick_chip(
    lead: Option<AnyElement>,
    label_text: impl Into<String>,
    on_press: impl Fn() + 'static,
) -> Element<Panel> {
    let text = label_text.into();
    let padding_left = if lead.is_some() { 6.0 } else { 12.0 };
    let mut chip = panel()
        .row()
        .shrink(0.0)
        .height(px(30.0))
        .padding_edges(Edges {
            top: 0.0,
            right: 12.0,
            bottom: 0.0,
            left: padding_left,
        })
        .gap(Size {
            width: 7.0,
            height: 0.0,
        })
        .align_items(Align::Center)
        .background(KAGE_FILL)
        .border(1.0)
        .border_color(KAGE_LINE)
        .corner_radius(8.0)
        .hover(|patch| patch.background(KAGE_ACCENT_SOFT))
        .role(Role::Button)
        .accessible_label(text.clone())
        .focusable()
        .cursor(Cursor::Pointer)
        .on_press(on_press);
    if let Some(lead) = lead {
        chip = chip.child(lead);
    }
    chip.child(
        label(text)
            .text_size(13.0)
            .max_lines(Some(1))
            .text_color(KAGE_INK),
    )
}

/// MCP Servers: the configured servers with their live status, an editor
/// for each one, and the sampling note the config carries.
fn mcp(
    store: &Rc<StoreCell>,
    config_ready: &RwSignal<bool>,
    servers: &RwSignal<Vec<McpRow>>,
) -> AnyElement {
    let editing = RwSignal::new(false);
    let name = RwSignal::new(String::new());
    let transport = RwSignal::new("stdio".to_owned());
    let command = RwSignal::new(String::new());
    let args = RwSignal::new(String::new());
    let url = RwSignal::new(String::new());
    let env = RwSignal::new(String::new());
    let headers = RwSignal::new(String::new());
    let disabled = RwSignal::new(false);
    let save = RwSignal::new(None::<u64>);

    let handle = McpPanel {
        store: Rc::clone(store),
        editing: editing.clone(),
        name: name.clone(),
        transport: transport.clone(),
        command: command.clone(),
        args: args.clone(),
        url: url.clone(),
        env: env.clone(),
        headers: headers.clone(),
        disabled: disabled.clone(),
        save: save.clone(),
        servers: servers.clone(),
    };

    let waiting = config_ready.clone();
    let ready = config_ready.clone();
    let store_cell = Rc::clone(store);
    let mut content = column().width(pct(100.0)).gap(Size {
        width: 0.0,
        height: 8.0,
    });
    content = content.child(show(
        move || !waiting.get(),
        || note("Reading the engine's configuration\u{2026}"),
    ));
    content = content.child(show(
        {
            let editing = editing.clone();
            let ready = ready.clone();
            move || !editing.get() && ready.get()
        },
        {
            let handle = handle.clone();
            let servers = servers.clone();
            move || {
                let servers = servers.clone();
                let add = handle.clone();
                let mut page = column()
                    .width(pct(100.0))
                    .gap(Size {
                        width: 0.0,
                        height: 8.0,
                    })
                    .child(settings_action_group("Servers", "Add server", move || {
                        add.name.set(String::new());
                        add.command.set(String::new());
                        add.args.set(String::new());
                        add.url.set(String::new());
                        add.env.set(String::new());
                        add.headers.set(String::new());
                        add.disabled.set(false);
                        add.transport.set("stdio".to_owned());
                        add.save.set(None);
                        add.editing.set(true);
                    }));
                let rows_handle = handle.clone();
                page = page.child(
                    for_each(
                        move || vec![servers.get()],
                        |list| format!("{list:?}"),
                        move |list: Vec<McpRow>| {
                            if list.is_empty() {
                                return note("No MCP servers configured yet.").into_any();
                            }
                            let mut rows = settings_box();
                            for server in list {
                                rows = rows.child(server_row(&rows_handle, server));
                            }
                            rows.into_any()
                        },
                    )
                    .column()
                    .width(pct(100.0)),
                );
                let sampling = store_cell
                    .borrow()
                    .config()
                    .and_then(|config| config.get("mcp"))
                    .and_then(|mcp| mcp.get("allow_sampling"))
                    .and_then(serde_json::Value::as_bool)
                    .unwrap_or(false);
                page.child(note(if sampling {
                    "Servers start with the session. Sampling is allowed: a server may run completions on your default model."
                } else {
                    "Servers start with the session. Header and environment values stay with the engine; only their names show here."
                }))
            }
        },
    ));
    content = content.child(show(
        {
            let editing = editing.clone();
            move || editing.get()
        },
        move || handle.form(),
    ));
    content.into_any()
}

/// The tone a server's status reads as, and its lamp dot's color: disabled
/// or unknown faint, connected ok, starting and needs-auth warn, failed
/// danger.
fn mcp_status_tone(disabled: bool, status: &str) -> (Tone, ColorToken) {
    if disabled {
        return (Tone::faint(), KAGE_FAINT);
    }
    match status {
        "connected" => (Tone::ok(), KAGE_OK),
        "starting" | "needs auth" => (Tone::warn(), KAGE_WARN),
        "failed" => (Tone::danger(), KAGE_DANGER),
        _ => (Tone::faint(), KAGE_FAINT),
    }
}

/// One server row: its status dot, its mono name with transport and status
/// badges, and the command or URL it starts with. A press opens its form.
fn server_row(handle: &McpPanel, server: McpRow) -> Element<Panel> {
    let status = server
        .status
        .clone()
        .unwrap_or_else(|| "status unknown".to_owned());
    let (tone, dot) = mcp_status_tone(server.disabled, &status);
    let open = handle.clone();
    let name = server.name.clone();
    let row_name = name.clone();
    let tile = status_dot(dot);
    row()
        .width(pct(100.0))
        .padding_xy(Size {
            width: 16.0,
            height: 10.0,
        })
        .gap(Size {
            width: 12.0,
            height: 0.0,
        })
        .align_items(Align::Center)
        .border_edges(Edges {
            top: 1.0,
            right: 0.0,
            bottom: 0.0,
            left: 0.0,
        })
        .border_color(KAGE_SUBTLE)
        .hover(|patch| patch.background(ColorToken::SURFACE_HOVER))
        .focusable()
        .accessible_label(name.clone())
        .cursor(Cursor::Pointer)
        .on_press(move || open.open(&name))
        .child(tile)
        .child(
            column()
                .grow(1.0)
                .min_width(px(0.0))
                .child(
                    row()
                        .gap(Size {
                            width: 6.0,
                            height: 0.0,
                        })
                        .align_items(Align::Center)
                        .child(
                            mono_text(row_name, 12.0)
                                .text_color(KAGE_INK)
                                .max_lines(Some(1)),
                        )
                        .child(small_badge(server.transport, Tone::plain()))
                        .child(small_badge(status, tone)),
                )
                .child(
                    label(server.target)
                        .text_size(12.0)
                        .max_lines(Some(1))
                        .text_color(KAGE_MUTED),
                ),
        )
}

/// The round lamp dot of a status line, in `color`.
fn status_dot(color: ColorToken) -> Element<Panel> {
    panel()
        .width(px(LAMP_DOT_SIZE))
        .height(px(LAMP_DOT_SIZE))
        .shrink(0.0)
        .corner_radius(LAMP_DOT_SIZE / 2.0)
        .background(color)
}

/// Common MCP servers a new entry can start from.
const MCP_PRESETS: [(&str, McpPreset); 5] = [
    (
        "Filesystem",
        McpPreset::Stdio(
            "filesystem",
            "npx",
            &["-y", "@modelcontextprotocol/server-filesystem", "."],
        ),
    ),
    (
        "GitHub",
        McpPreset::Http("github", "https://api.githubcopilot.com/mcp/"),
    ),
    (
        "Context7",
        McpPreset::Http("context7", "https://mcp.context7.com/mcp"),
    ),
    (
        "Playwright",
        McpPreset::Stdio("playwright", "npx", &["@playwright/mcp@latest"]),
    ),
    (
        "SQLite",
        McpPreset::Stdio(
            "sqlite",
            "uvx",
            &["mcp-server-sqlite", "--db-path", "./db.sqlite"],
        ),
    ),
];

/// What an MCP preset fills in.
#[derive(Debug, Clone, Copy)]
enum McpPreset {
    /// A stdio server: name, command and arguments.
    Stdio(&'static str, &'static str, &'static [&'static str]),
    /// An http server: name and URL.
    Http(&'static str, &'static str),
}

/// The handles the MCP editor shares, cloned into each closure.
#[derive(Clone)]
struct McpPanel {
    store: Rc<StoreCell>,
    editing: RwSignal<bool>,
    name: RwSignal<String>,
    transport: RwSignal<String>,
    command: RwSignal<String>,
    args: RwSignal<String>,
    url: RwSignal<String>,
    env: RwSignal<String>,
    headers: RwSignal<String>,
    disabled: RwSignal<bool>,
    save: RwSignal<Option<u64>>,
    /// The bridge's server list, read only as the refresh tick.
    servers: RwSignal<Vec<McpRow>>,
}

impl McpPanel {
    /// The "Start from" chips of a new server: each fills the form with a
    /// common server's transport, command and arguments or URL.
    fn presets(&self) -> Element<Panel> {
        let mut chips = row().wrap(true).gap(Size {
            width: 6.0,
            height: 6.0,
        });
        for (title, preset) in MCP_PRESETS {
            let this = self.clone();
            chips = chips.child(pick_chip(None, title, move || match preset {
                McpPreset::Stdio(name, command, args) => {
                    this.name.set(name.to_owned());
                    this.transport.set("stdio".to_owned());
                    this.command.set(command.to_owned());
                    this.args.set(args.join("\n"));
                }
                McpPreset::Http(name, url) => {
                    this.name.set(name.to_owned());
                    this.transport.set("http".to_owned());
                    this.url.set(url.to_owned());
                }
            }));
        }
        column()
            .width(pct(100.0))
            .gap(Size {
                width: 0.0,
                height: 6.0,
            })
            .child(subgroup("Start from"))
            .child(chips)
    }

    /// Opens server `id`'s entry, or a blank one for a new server.
    fn open(&self, id: &str) {
        let entry = self
            .store
            .borrow()
            .config()
            .map(super::settings_data::Snapshot::parse)
            .unwrap_or_default()
            .mcp_server(id)
            .cloned()
            .unwrap_or_default();
        self.name.set(id.to_owned());
        self.transport.set(if entry.url.is_some() {
            "http".to_owned()
        } else {
            "stdio".to_owned()
        });
        self.command.set(entry.command.clone().unwrap_or_default());
        self.args.set(entry.args.join("\n"));
        self.url.set(entry.url.clone().unwrap_or_default());
        self.env.set(
            entry
                .env
                .iter()
                .map(|(key, value)| format!("{key}={value}"))
                .collect::<Vec<_>>()
                .join("\n"),
        );
        self.headers.set(
            entry
                .headers
                .iter()
                .map(|(key, value)| format!("{key}: {value}"))
                .collect::<Vec<_>>()
                .join("\n"),
        );
        self.disabled.set(entry.disabled);
        self.save.set(None);
        self.editing.set(true);
    }

    fn form(&self) -> AnyElement {
        close_when_saved(
            {
                let editing = self.editing.clone();
                move || editing.set(false)
            },
            self.save.clone(),
            {
                let servers = self.servers.clone();
                move || servers.with(|_| ())
            },
            {
                let store = Rc::clone(&self.store);
                move |request| store.borrow().write_outcome(request).cloned()
            },
        );
        let id = self.name.get();
        let new = id.is_empty();
        let show_transport = self.transport.clone();
        let title_name = self.name.clone();
        let save_line = {
            let this = self.clone();
            move || {
                let this = this.clone();
                label(move || {
                    let request = this.save.get();
                    this.servers.with(|_| ());
                    let Some(request) = request else {
                        return String::new();
                    };
                    match this.store.borrow().write_outcome(request) {
                        None => "Saving\u{2026}".to_owned(),
                        Some(Ok(())) => "Saved.".to_owned(),
                        Some(Err(why)) => format!("Not saved: {why}"),
                    }
                })
                .text_size(11.0)
            }
        };
        let do_save = {
            let this = self.clone();
            move || {
                let name = this.name.get();
                if name.trim().is_empty() {
                    return;
                }
                let mut entry = serde_json::Map::new();
                if this.transport.get() == "http" {
                    entry.insert("url".to_owned(), serde_json::json!(this.url.get()));
                    let headers: std::collections::BTreeMap<String, String> = this
                        .headers
                        .get()
                        .lines()
                        .filter_map(|line| line.split_once(':'))
                        .map(|(key, value)| (key.trim().to_owned(), value.trim().to_owned()))
                        .collect();
                    if !headers.is_empty() {
                        entry.insert("headers".to_owned(), serde_json::json!(headers));
                    }
                } else {
                    entry.insert("command".to_owned(), serde_json::json!(this.command.get()));
                    let args_text = this.args.get();
                    let args: Vec<&str> = args_text
                        .lines()
                        .map(str::trim)
                        .filter(|arg| !arg.is_empty())
                        .collect();
                    if !args.is_empty() {
                        entry.insert("args".to_owned(), serde_json::json!(args));
                    }
                    let env: std::collections::BTreeMap<String, String> = this
                        .env
                        .get()
                        .lines()
                        .filter_map(|line| line.split_once('='))
                        .map(|(key, value)| (key.trim().to_owned(), value.trim().to_owned()))
                        .collect();
                    if !env.is_empty() {
                        entry.insert("env".to_owned(), serde_json::json!(env));
                    }
                }
                if this.disabled.get() {
                    entry.insert("disabled".to_owned(), serde_json::json!(true));
                }
                let request = this.store.borrow_mut().config_set(
                    &["mcp", "servers", &name],
                    Some(serde_json::Value::Object(entry)),
                );
                this.save.set(Some(request));
            }
        };
        let do_delete = {
            let this = self.clone();
            move || {
                let name = this.name.get();
                let request = this
                    .store
                    .borrow_mut()
                    .config_set(&["mcp", "servers", &name], None);
                this.save.set(Some(request));
            }
        };
        let back = self.editing.clone();
        column()
            .width(pct(100.0))
            .gap(Size {
                width: 0.0,
                height: 10.0,
            })
            .child(
                row()
                    .align_items(Align::Center)
                    .child(
                        label(move || {
                            let name = title_name.get();
                            if name.is_empty() {
                                "New MCP server".to_owned()
                            } else {
                                name
                            }
                        })
                        .text_size(13.0)
                        .weight(FontWeight::SEMI_BOLD)
                        .text_color(KAGE_INK_STRONG),
                    )
                    .child(spacer().grow(1.0))
                    .child(form_button("Back", Press::Plain, move || back.set(false))),
            )
            .child(show(move || new, {
                let this = self.clone();
                move || this.presets()
            }))
            .child(
                settings_box()
                    .child(settings_row(
                        "Name",
                        "The key under [mcp.servers]; tools show as name__tool.",
                        framed(text_input(self.name.clone()).placeholder("server-name")),
                    ))
                    .child(settings_row(
                        "Transport",
                        "How the client reaches the server.",
                        segments(&["stdio", "http"], self.transport.clone()),
                    ))
                    .child(show(
                        {
                            let transport = show_transport.clone();
                            move || transport.get() == "stdio"
                        },
                        {
                            let command = self.command.clone();
                            let args = self.args.clone();
                            let env = self.env.clone();
                            move || {
                                column()
                                    .width(pct(100.0))
                                    .child(settings_row(
                                        "Command",
                                        "The executable that starts the server.",
                                        framed(text_input(command.clone()).placeholder("command")),
                                    ))
                                    .child(settings_row(
                                        "Args",
                                        "One argument per line.",
                                        framed(text_area(args.clone()).min_lines(2)),
                                    ))
                                    .child(settings_row(
                                        "Env",
                                        "One KEY=value per line.",
                                        framed(text_area(env.clone()).min_lines(2)),
                                    ))
                            }
                        },
                    ))
                    .child(show(
                        {
                            let transport = show_transport.clone();
                            move || transport.get() == "http"
                        },
                        {
                            let url = self.url.clone();
                            let headers = self.headers.clone();
                            move || {
                                column()
                                    .width(pct(100.0))
                                    .child(settings_row(
                                        "URL",
                                        "The endpoint.",
                                        framed(text_input(url.clone()).placeholder("https://")),
                                    ))
                                    .child(settings_row(
                                        "Headers",
                                        "One Name: value per line.",
                                        framed(text_area(headers.clone()).min_lines(2)),
                                    ))
                            }
                        },
                    ))
                    .child(settings_row(
                        "Disabled",
                        "Configured but not started.",
                        toggle_switch("Disabled", self.disabled.clone()),
                    )),
            )
            .child(save_line())
            .child(
                row()
                    .gap(Size {
                        width: 8.0,
                        height: 0.0,
                    })
                    .child(form_button("Save", Press::Primary, do_save.clone()))
                    .child(show(move || !new, {
                        let do_delete = do_delete.clone();
                        move || {
                            let pressed = do_delete.clone();
                            form_button("Delete", Press::Danger, pressed)
                        }
                    })),
            )
            .into_any()
    }
}

/// Permissions: the session's mode cards and the rules in the config
/// snapshot, edited in place.
///
/// A rule's default is one of three chips, each glob is a chip that removes
/// itself when pressed, a `+ glob` chip opens a field that adds one, and the
/// whole rule can be removed. Every write goes through `_kage/config/set`.
fn permissions(
    store: &Rc<StoreCell>,
    mode: &RwSignal<Option<String>>,
    rules: &RwSignal<Vec<ToolRuleRow>>,
) -> AnyElement {
    let mut content = column().gap(Size {
        width: 0.0,
        height: 8.0,
    });
    if let Some(option) = options_for(store, "mode") {
        let current = mode.read(|mode| mode.clone()).unwrap_or_default();
        let selected = RwSignal::new(
            option
                .options
                .iter()
                .position(|choice| choice.value == current)
                .unwrap_or(0),
        );
        let choices = option.options.clone();
        let store = Rc::clone(store);
        let commit_choices = choices.clone();
        commit(selected.clone(), move |index| {
            if let Some(choice) = commit_choices.get(index) {
                store.borrow_mut().set_permission(&choice.value);
            }
        });
        let mut cards = row().wrap(true).gap(Size {
            width: 10.0,
            height: 10.0,
        });
        for (index, choice) in choices.iter().enumerate() {
            cards = cards.child(mode_card(
                choice.name.clone(),
                choice.description.clone(),
                selected.clone(),
                index,
            ));
        }
        content = content.child(settings_group("This session", cards));
    } else {
        content = content.child(note(
            "Open a session to see and change its permission mode.",
        ));
    }

    let adding = RwSignal::new(false);
    let new_rule = RwSignal::new(String::new());
    let submit_rule: Rc<dyn Fn()> = {
        let rule_store = Rc::clone(store);
        let new_rule = new_rule.clone();
        let adding = adding.clone();
        Rc::new(move || {
            let name = new_rule.get().trim().to_owned();
            if name.is_empty() {
                return;
            }
            rule_store.borrow_mut().config_set(
                &["permissions", "tools", &name],
                Some(serde_json::json!({ "default": "ask" })),
            );
            new_rule.set(String::new());
            adding.set(false);
        })
    };
    let add_button = {
        let adding = adding.clone();
        let new_rule = new_rule.clone();
        move || {
            adding.set(true);
            new_rule.set(String::new());
        }
    };
    let make_field = {
        let new_rule = new_rule.clone();
        let adding = adding.clone();
        let submit_rule = submit_rule.clone();
        move || {
            let submit = submit_rule.clone();
            let adding = adding.clone();
            text_input(new_rule.clone())
                .placeholder("Name the tool, such as shell or github__create_issue, then Enter")
                .width(px(180.0))
                .on_key_first(move |event| {
                    if event.pressed && event.key == Key::Enter {
                        submit();
                        return Handled::Yes;
                    }
                    if event.pressed && event.key == Key::Escape {
                        adding.set(false);
                        return Handled::Yes;
                    }
                    Handled::No
                })
        }
    };
    let field_row = {
        let adding = adding.clone();
        let make_field = make_field.clone();
        move || {
            row()
                .width(pct(100.0))
                .padding_xy(Size {
                    width: 16.0,
                    height: 9.0,
                })
                .gap(Size {
                    width: 12.0,
                    height: 0.0,
                })
                .align_items(Align::Center)
                .border_edges(Edges {
                    top: 1.0,
                    right: 0.0,
                    bottom: 0.0,
                    left: 0.0,
                })
                .border_color(KAGE_SUBTLE)
                .child(panel().width(px(180.0)).shrink(0.0).child(make_field()))
                .child(label("Then Enter").text_size(12.0).text_color(KAGE_MUTED))
                .child(spacer().grow(1.0))
                .child(form_button("Cancel", Press::Plain, {
                    let adding = adding.clone();
                    move || adding.set(false)
                }))
                .into_any()
        }
    };

    let table_key = {
        let rules = rules.clone();
        let store = Rc::clone(store);
        let adding = adding.clone();
        move || {
            let mcp = store
                .borrow()
                .config()
                .and_then(|config| config.get("permissions"))
                .and_then(|permissions| permissions.get("mcp"))
                .map(serde_json::Value::to_string)
                .unwrap_or_default();
            format!("{:?}|{}|{mcp}", rules.get(), adding.get())
        }
    };
    let table_store = Rc::clone(store);
    let table_rules = rules.clone();
    let table_adding = adding.clone();
    content
        .child(settings_action_group("Tool rules", "Add rule", add_button))
        .child(rebuild_on(table_key, move || {
            rules_table(
                &table_store,
                &table_rules,
                {
                    let adding = table_adding.clone();
                    move || adding.get()
                },
                field_row.clone(),
            )
        }))
        .child(note(
            "Rules are saved to config.toml under [permissions] and apply to sessions opened after. Deny beats allow, and the mode decides what no rule matches.",
        ))
        .into_any()
}

/// The rule table: the field that names a new rule while it shows, the
/// faint column header, and one row per tool or server rule.
fn rules_table(
    store: &Rc<StoreCell>,
    rules: &RwSignal<Vec<ToolRuleRow>>,
    adding: impl Fn() -> bool + 'static,
    field_row: impl Fn() -> AnyElement + 'static,
) -> AnyElement {
    let list = rules.read(|rules| rules.clone());
    // MCP rules sit beside the tool rules in the same snapshot; the bridge's
    // tool rows carry only tools, so the config is read here for the
    // [permissions.mcp] entries.
    let entries: Vec<(String, String)> = {
        let config = store.borrow();
        config
            .config()
            .and_then(|config| config.get("permissions"))
            .and_then(|permissions| permissions.get("mcp"))
            .and_then(serde_json::Value::as_object)
            .map(|mcp| {
                mcp.iter()
                    .map(|(server, action)| {
                        (
                            server.clone(),
                            action.as_str().unwrap_or_default().to_owned(),
                        )
                    })
                    .collect()
            })
            .unwrap_or_default()
    };
    let empty = list.is_empty() && entries.is_empty();
    if empty && !adding() {
        return column().into_any();
    }
    let mut table = settings_box().child(show(adding, field_row));
    if !empty {
        table = table.child(rule_header());
        for rule in list {
            table = table.child(rule_row(store, rule));
        }
        for (server, action) in entries {
            table = table.child(server_rule_row(store, server, action));
        }
    }
    table.into_any()
}

/// One permission mode card: its name with the check on the active mode,
/// over its description, outlined in the accent when chosen.
fn mode_card(
    name: String,
    description: Option<String>,
    selected: RwSignal<usize>,
    index: usize,
) -> Element<Panel> {
    let picked = selected.clone();
    let is_on = {
        let picked = picked.clone();
        move || picked.get() == index
    };
    let checked = is_on.clone();
    let border = {
        let is_on = is_on.clone();
        move || {
            if is_on() {
                ColorValue::from(KAGE_ACCENT)
            } else {
                ColorValue::from(Color::TRANSPARENT)
            }
        }
    };
    let hover_border = {
        let is_on = is_on.clone();
        move || {
            if is_on() {
                ColorValue::from(KAGE_ACCENT)
            } else {
                ColorValue::from(KAGE_LINE_STRONG)
            }
        }
    };
    let has_description = description.is_some();
    let check = is_on.clone();
    panel()
        .column()
        .width(px(MODE_CARD_WIDTH))
        .max_width(pct(100.0))
        .padding(px(12.0))
        .gap(Size {
            width: 0.0,
            height: 6.0,
        })
        .background(ColorToken::SURFACE)
        .border(1.0)
        .border_color(border)
        .hover(move |patch| patch.border_color(hover_border()))
        .corner_radius(12.0)
        .role(Role::RadioButton)
        .accessible_label(name.clone())
        .accessible_checked(move || Checked::from(checked()))
        .focusable()
        .cursor(Cursor::Pointer)
        .on_press(move || picked.set(index))
        .child(
            row()
                .align_items(Align::Center)
                .child(
                    label(name)
                        .text_size(13.0)
                        .max_lines(Some(1))
                        .text_color(KAGE_INK_STRONG)
                        .grow(1.0),
                )
                .child(show(check, || {
                    settings_icon(include_str!("../../assets/icons/check.svg"), KAGE_ACCENT)
                })),
        )
        .child(show(
            move || has_description,
            move || {
                label(description.clone().unwrap_or_default())
                    .text_size(12.0)
                    .text_color(KAGE_MUTED)
            },
        ))
}

/// The rule table's faint header row: Tool, Default, Allow, Deny.
fn rule_header() -> Element<Panel> {
    let columns = [
        ("Tool", MODE_TOOL_W),
        ("Default", MODE_DEFAULT_W),
        ("Allow", -1.0),
        ("Deny", -1.0),
    ];
    let mut header = row()
        .width(pct(100.0))
        .padding_xy(Size {
            width: 16.0,
            height: 8.0,
        })
        .gap(Size {
            width: 12.0,
            height: 0.0,
        })
        .align_items(Align::Center)
        .border_edges(Edges {
            top: 1.0,
            right: 0.0,
            bottom: 0.0,
            left: 0.0,
        })
        .border_color(KAGE_SUBTLE);
    for (text, width) in columns {
        let column = panel()
            .shrink(0.0)
            .child(label(text).text_size(12.0).text_color(KAGE_FAINT));
        header = header.child(if width < 0.0 {
            column.basis(px(160.0)).grow(1.0).min_width(px(0.0))
        } else {
            column.width(px(width))
        });
    }
    header.child(panel().width(px(MODE_REMOVE_W)).shrink(0.0))
}

/// The widths of the rule table's tool, default and remove columns; the
/// allow and deny columns split what remains.
const MODE_TOOL_W: f32 = 180.0;
const MODE_DEFAULT_W: f32 = 132.0;
const MODE_REMOVE_W: f32 = 22.0;

/// One rule's default chip, filled in its tone when it is the rule's
/// default, faint otherwise.
fn action_chip(action: &'static str, on: bool, on_press: impl Fn() + 'static) -> Element<Panel> {
    let tone = match action {
        "deny" => Tone::danger(),
        "ask" => Tone::warn(),
        _ => Tone::ok(),
    };
    panel()
        .shrink(0.0)
        .padding_xy(Size {
            width: 7.0,
            height: 1.0,
        })
        .background(if on {
            ColorValue::from(tone.bg)
        } else {
            ColorValue::from(Color::TRANSPARENT)
        })
        .border(1.0)
        .border_color(if on {
            ColorValue::from(tone.line)
        } else {
            ColorValue::from(Color::TRANSPARENT)
        })
        .corner_radius(9.0)
        .role(Role::RadioButton)
        .accessible_label(action)
        .accessible_checked(move || Checked::from(on))
        .focusable()
        .cursor(Cursor::Pointer)
        .on_press(on_press)
        .child(label(action).text_size(12.0).text_color(if on {
            ColorValue::from(tone.fg)
        } else {
            ColorValue::from(KAGE_FAINT)
        }))
}

/// One glob of a rule as a chip with its remove mark inside. Pressing it
/// removes the glob.
fn glob_chip(glob: String, deny: bool, on_press: impl Fn() + 'static) -> Element<Panel> {
    let tone = if deny { Tone::danger() } else { Tone::plain() };
    row()
        .shrink(0.0)
        .padding_xy(Size {
            width: 8.0,
            height: 1.0,
        })
        .gap(Size {
            width: 4.0,
            height: 0.0,
        })
        .align_items(Align::Center)
        .background(tone.bg)
        .border(1.0)
        .border_color(tone.line)
        .corner_radius(9.0)
        .role(Role::Button)
        .accessible_label(format!("Remove {glob}"))
        .focusable()
        .cursor(Cursor::Pointer)
        .on_press(on_press)
        .child(mono_text(glob, 10.5).text_color(tone.fg).max_lines(Some(1)))
        .child(icon_at(
            include_str!("../../assets/icons/x.svg"),
            10.0,
            tone.fg,
        ))
}

/// The dashed chip that adds a glob of a rule.
fn add_glob_chip(on_press: impl Fn() + 'static) -> Element<Panel> {
    panel()
        .shrink(0.0)
        .padding_xy(Size {
            width: 8.0,
            height: 3.0,
        })
        .border(1.0)
        .border_color(KAGE_SUBTLE)
        .border_dash(Some(Dash::new([3.0, 3.0])))
        .corner_radius(8.0)
        .role(Role::Button)
        .accessible_label("Add a glob")
        .focusable()
        .cursor(Cursor::Pointer)
        .on_press(on_press)
        .child(mono_text("+ glob", 11.0).text_color(KAGE_FAINT))
}

/// The 13px trash button that removes a whole rule.
fn trash_button(on_press: impl Fn() + 'static) -> Element<Panel> {
    panel()
        .width(px(MODE_REMOVE_W))
        .height(px(MODE_REMOVE_W))
        .shrink(0.0)
        .align_items(Align::Center)
        .justify_content(Justify::Center)
        .corner_radius(6.0)
        .hover(|patch| patch.background(ColorToken::SURFACE_HOVER))
        .role(Role::Button)
        .accessible_label("Remove the rule")
        .focusable()
        .cursor(Cursor::Pointer)
        .on_press(on_press)
        .child(icon_at(
            include_str!("../../assets/icons/trash.svg"),
            13.0,
            KAGE_FAINT,
        ))
}

/// One tool rule row: its name, the default chips, the allow and deny glob
/// chips with a `+ glob` to add one, and a remove button.
fn rule_row(store: &Rc<StoreCell>, rule: ToolRuleRow) -> AnyElement {
    let tool = rule.tool.clone();
    let current = rule.default.clone();
    let mut defaults = row().gap(Size {
        width: 2.0,
        height: 0.0,
    });
    for action in super::settings_data::RULE_ACTIONS {
        let store = Rc::clone(store);
        let tool = tool.clone();
        let rule_now = rule.clone();
        let on = current == action || (current.is_empty() && action == "allow");
        defaults = defaults.child(action_chip(action, on, move || {
            let mut next = rule_now.clone();
            action.clone_into(&mut next.default);
            write_rule(&store, &tool, &next);
        }));
    }

    let add_glob = RwSignal::new(None::<bool>);
    let glob_text = RwSignal::new(String::new());
    let glob_field = {
        let store = Rc::clone(store);
        let tool = tool.clone();
        let rule_now = rule.clone();
        let glob_text = glob_text.clone();
        let add_glob = add_glob.clone();
        move || {
            let store = Rc::clone(&store);
            let tool = tool.clone();
            let rule_now = rule_now.clone();
            let glob_text = glob_text.clone();
            let add_glob = add_glob.clone();
            text_input(glob_text.clone())
                .placeholder("glob, then Enter")
                .width(px(140.0))
                .on_key_first(move |event| {
                    if !event.pressed || event.key != Key::Enter {
                        return Handled::No;
                    }
                    let deny = add_glob.get() == Some(true);
                    let glob = glob_text.get().trim().to_owned();
                    if !glob.is_empty() {
                        let mut next = rule_now.clone();
                        if deny {
                            next.deny.push(glob);
                        } else {
                            next.allow.push(glob);
                        }
                        write_rule(&store, &tool, &next);
                    }
                    glob_text.set(String::new());
                    add_glob.set(None);
                    Handled::Yes
                })
                .into_any()
        }
    };
    let allow = rule_glob_column(store, &rule, &tool, &add_glob, glob_field.clone(), false);
    let deny = rule_glob_column(store, &rule, &tool, &add_glob, glob_field, true);
    let remove_store = Rc::clone(store);
    let remove_tool = tool.clone();
    row()
        .width(pct(100.0))
        .padding_xy(Size {
            width: 16.0,
            height: 8.0,
        })
        .gap(Size {
            width: 12.0,
            height: 0.0,
        })
        .align_items(Align::Center)
        .border_edges(Edges {
            top: 1.0,
            right: 0.0,
            bottom: 0.0,
            left: 0.0,
        })
        .border_color(KAGE_SUBTLE)
        .child(
            column().width(px(MODE_TOOL_W)).shrink(0.0).child(
                mono_text(tool, 12.0)
                    .text_color(KAGE_INK)
                    .max_lines(Some(1)),
            ),
        )
        .child(
            column()
                .width(px(MODE_DEFAULT_W))
                .shrink(0.0)
                .child(defaults),
        )
        .child(
            column()
                .basis(px(160.0))
                .grow(1.0)
                .min_width(px(0.0))
                .child(allow),
        )
        .child(
            column()
                .basis(px(160.0))
                .grow(1.0)
                .min_width(px(0.0))
                .child(deny),
        )
        .child(trash_button(move || {
            remove_store
                .borrow_mut()
                .config_set(&["permissions", "tools", &remove_tool], None);
        }))
        .into_any()
}

/// One rule's allow or deny glob column: the rule's chips, a `+ glob` chip
/// that opens the field, and the field while it shows.
fn rule_glob_column(
    store: &Rc<StoreCell>,
    rule: &ToolRuleRow,
    tool: &str,
    add_glob: &RwSignal<Option<bool>>,
    glob_field: impl Fn() -> AnyElement + 'static,
    deny: bool,
) -> Element<Panel> {
    let list = if deny {
        rule.deny.clone()
    } else {
        rule.allow.clone()
    };
    let mut chips = row()
        .wrap(true)
        .gap(Size {
            width: 4.0,
            height: 4.0,
        })
        .align_items(Align::Center);
    for glob in list {
        let store = Rc::clone(store);
        let tool = tool.to_owned();
        let rule_now = rule.clone();
        let glob_to_remove = glob.clone();
        chips = chips.child(glob_chip(glob.clone(), deny, move || {
            let mut next = rule_now.clone();
            if deny {
                next.deny.retain(|entry| entry != &glob_to_remove);
            } else {
                next.allow.retain(|entry| entry != &glob_to_remove);
            }
            write_rule(&store, &tool, &next);
        }));
    }
    let open = {
        let add_glob = add_glob.clone();
        move || add_glob.set(Some(deny))
    };
    chips = chips.child(show(
        {
            let add_glob = add_glob.clone();
            move || add_glob.get() != Some(deny)
        },
        move || add_glob_chip(open.clone()),
    ));
    let close = {
        let add_glob = add_glob.clone();
        move || add_glob.set(None)
    };
    chips = chips.child(show(
        {
            let add_glob = add_glob.clone();
            move || add_glob.get() == Some(deny)
        },
        move || {
            row()
                .gap(Size {
                    width: 4.0,
                    height: 0.0,
                })
                .align_items(Align::Center)
                .child(glob_field())
                .child(icon_at(
                    include_str!("../../assets/icons/x.svg"),
                    12.0,
                    KAGE_FAINT,
                ))
                .focusable()
                .cursor(Cursor::Pointer)
                .on_press(close.clone())
        },
    ));
    chips
}

/// One MCP server's fallback rule row: its default chips and a remove
/// button, in the table the tool rules use.
fn server_rule_row(store: &Rc<StoreCell>, server: String, action: String) -> AnyElement {
    let label_text = if server == "*" {
        "every MCP server".to_owned()
    } else {
        format!("mcp: {server}")
    };
    let mut defaults = row().gap(Size {
        width: 2.0,
        height: 0.0,
    });
    for choice in super::settings_data::RULE_ACTIONS {
        let store = Rc::clone(store);
        let server = server.clone();
        let on = action == choice;
        defaults = defaults.child(action_chip(choice, on, move || {
            store.borrow_mut().config_set(
                &["permissions", "mcp", &server],
                Some(serde_json::json!(choice)),
            );
        }));
    }
    let remove_store = Rc::clone(store);
    let remove_server = server.clone();
    row()
        .width(pct(100.0))
        .padding_xy(Size {
            width: 16.0,
            height: 8.0,
        })
        .gap(Size {
            width: 12.0,
            height: 0.0,
        })
        .align_items(Align::Center)
        .border_edges(Edges {
            top: 1.0,
            right: 0.0,
            bottom: 0.0,
            left: 0.0,
        })
        .border_color(KAGE_SUBTLE)
        .child(
            column().width(px(MODE_TOOL_W)).shrink(0.0).child(
                mono_text(label_text, 12.0)
                    .text_color(KAGE_INK)
                    .max_lines(Some(1)),
            ),
        )
        .child(
            column()
                .width(px(MODE_DEFAULT_W))
                .shrink(0.0)
                .child(defaults),
        )
        .child(column().basis(px(160.0)).grow(1.0).min_width(px(0.0)))
        .child(column().basis(px(160.0)).grow(1.0).min_width(px(0.0)))
        .child(trash_button(move || {
            remove_store
                .borrow_mut()
                .config_set(&["permissions", "mcp", &remove_server], None);
        }))
        .into_any()
}

/// Writes `rule` back under [permissions.tools.<tool>].
fn write_rule(store: &Rc<StoreCell>, tool: &str, rule: &ToolRuleRow) {
    let data = super::settings_data::ToolRules {
        default: rule.default.clone(),
        allow: rule.allow.clone(),
        deny: rule.deny.clone(),
    };
    store.borrow_mut().config_set(
        &["permissions", "tools", tool],
        Some(super::settings_data::rule_json(&data)),
    );
}

/// The config option with `id`, when the store has one.
fn options_for(store: &Rc<StoreCell>, id: &str) -> Option<kage_client::wire::SessionConfigOption> {
    store.borrow().composer_option(id)
}

/// Plugins: the directory, the installed plugins with their load switch
/// and capability grants, an install field that reports its outcome, and
/// the plugin registry's packages below.
fn plugins(
    store: &Rc<StoreCell>,
    plugin_dir: &RwSignal<Option<String>>,
    plugins: &RwSignal<Vec<PluginRow>>,
    engine_tick: &RwSignal<u64>,
) -> AnyElement {
    let dir = plugin_dir.read(|dir| dir.clone()).unwrap_or_else(|| {
        std::path::Path::new(&crate::prefs::display_config_dir())
            .join("plugins")
            .to_string_lossy()
            .into_owned()
    });
    let loaded = {
        let store = Rc::clone(store);
        let plugins = plugins.clone();
        move || {
            plugins.with(|_| ());
            let snapshot = store
                .borrow()
                .config()
                .map(super::settings_data::Snapshot::parse)
                .unwrap_or_default();
            loaded_line(&snapshot)
        }
    };
    let source = RwSignal::new(String::new());
    let installing = RwSignal::new(false);
    let install_id = RwSignal::new(None::<u64>);
    let open_plugin = RwSignal::new(None::<String>);
    let registry_request = RwSignal::new(Some(store.borrow_mut().ask_registry(false)));
    let registry_filter = RwSignal::new(String::new());
    let registry_install = RwSignal::new(None::<(String, u64)>);

    let mut content = column().gap(Size {
        width: 0.0,
        height: 8.0,
    });
    content = content.child(
        settings_box()
            .child(
                row()
                    .width(pct(100.0))
                    .padding_xy(Size {
                        width: 16.0,
                        height: 10.0,
                    })
                    .gap(Size {
                        width: 12.0,
                        height: 0.0,
                    })
                    .align_items(Align::Center)
                    .child(settings_icon(
                        include_str!("../../assets/icons/folder.svg"),
                        KAGE_FAINT,
                    ))
                    .child(
                        column()
                            .grow(1.0)
                            .min_width(px(0.0))
                            .child(
                                label("Plugin directory")
                                    .text_size(13.0)
                                    .text_color(KAGE_INK),
                            )
                            .child(
                                label("Lua plugins load here at session start.")
                                    .text_size(12.0)
                                    .text_color(KAGE_MUTED),
                            ),
                    )
                    .child(mono_text(dir, 12.0).text_color(KAGE_INK).max_lines(Some(1))),
            )
            .child(
                row()
                    .width(pct(100.0))
                    .padding_xy(Size {
                        width: 16.0,
                        height: 10.0,
                    })
                    .gap(Size {
                        width: 12.0,
                        height: 0.0,
                    })
                    .align_items(Align::Start)
                    .border_edges(Edges {
                        top: 1.0,
                        right: 0.0,
                        bottom: 0.0,
                        left: 0.0,
                    })
                    .border_color(KAGE_SUBTLE)
                    .child(settings_icon(
                        include_str!("../../assets/icons/list-todo.svg"),
                        KAGE_FAINT,
                    ))
                    .child(
                        column()
                            .grow(1.0)
                            .min_width(px(0.0))
                            .child(label("Loaded plugins").text_size(13.0).text_color(KAGE_INK))
                            .child(label(loaded).text_size(12.0).text_color(KAGE_MUTED)),
                    ),
            ),
    );

    let show_install = installing.clone();
    content = content.child(settings_action_group(
        "Plugins",
        "Install a plugin",
        move || show_install.set(true),
    ));
    let install_row = {
        let store = Rc::clone(store);
        let source = source.clone();
        let install_id = install_id.clone();
        let installing = installing.clone();
        move || {
            let store = Rc::clone(&store);
            let source = source.clone();
            let install_id = install_id.clone();
            row()
                .wrap(true)
                .gap(Size {
                    width: 8.0,
                    height: 6.0,
                })
                .align_items(Align::Center)
                .child(
                    text_input(source.clone())
                        .placeholder("https://example.com/clock.lua")
                        .width(px(300.0)),
                )
                .child(form_button("Install", Press::Primary, move || {
                    let text = source.get();
                    if !text.trim().is_empty() {
                        let request = store.borrow_mut().install_plugin(&text, false);
                        install_id.set(Some(request));
                        source.set(String::new());
                    }
                }))
                .child(form_button("Cancel", Press::Plain, {
                    let close = installing.clone();
                    move || close.set(false)
                }))
        }
    };
    content = content.child(show(
        {
            let installing = installing.clone();
            move || installing.get()
        },
        {
            let install_row = install_row.clone();
            move || {
                column()
                    .gap(Size {
                        width: 0.0,
                        height: 6.0,
                    })
                    .child(install_row())
                    .child(note("An https:// URL or a path on the engine's machine, to one .lua file. It is checked to compile, then loads with the next session."))
            }
        },
    ));
    let outcome_store = Rc::clone(store);
    let outcome_tick = engine_tick.clone();
    content = content.child(show(
        {
            let install_id = install_id.clone();
            move || install_id.get().is_some()
        },
        move || {
            outcome_tick.with(|_| ());
            let Some(request) = install_id.get() else {
                return label(String::new());
            };
            let text = match outcome_store.borrow().write_outcome(request) {
                None => "Installing\u{2026}".to_owned(),
                Some(Ok(())) => "Installed. It loads with the next session.".to_owned(),
                Some(Err(why)) => format!("Not installed: {why}"),
            };
            note(text)
        },
    ));

    // The plugin rows: name, version, load state, the grant chips and a
    // remove button. The grants open under the row.
    let list_open = open_plugin.clone();
    let list_store = Rc::clone(store);
    let list = move || {
        let store = &list_store;
        let snapshot = store
            .borrow()
            .config()
            .map(super::settings_data::Snapshot::parse)
            .unwrap_or_default();
        if snapshot.installed_plugins.is_empty() {
            return column().into_any();
        }
        let mut rows = settings_box();
        for plugin in &snapshot.installed_plugins {
            let name = plugin.name.clone();
            let version = plugin.version.clone().unwrap_or_default();
            let from_registry = plugin.from_registry;
            let enabled = plugin.enabled;
            let grants: Vec<String> = snapshot
                .plugins
                .capabilities
                .get(&name)
                .cloned()
                .unwrap_or_default();
            let toggle_store = Rc::clone(store);
            let toggle_snapshot = snapshot.clone();
            let toggle_name = name.clone();
            let switch_value = RwSignal::new(enabled);
            let open = list_open.clone();
            let expanded = open.get().as_deref() == Some(name.as_str());
            let mut detail = vec![if enabled {
                "loads".to_owned()
            } else {
                "disabled".to_owned()
            }];
            if !version.is_empty() {
                detail.push(version.clone());
            }
            if from_registry {
                detail.push("from kura".to_owned());
            }
            let mut name_line = row()
                .gap(Size {
                    width: 6.0,
                    height: 0.0,
                })
                .align_items(Align::Center)
                .child(
                    mono_text(name.clone(), 12.0)
                        .text_color(KAGE_INK)
                        .max_lines(Some(1)),
                );
            for cap in &grants {
                name_line = name_line.child(small_badge(cap.clone(), Tone::plain()));
            }
            let chevron = if expanded {
                include_str!("../../assets/icons/chevron-down.svg")
            } else {
                include_str!("../../assets/icons/chevron-right.svg")
            };
            let press_open = open.clone();
            let press_name = name.clone();
            let mut plugin_row = row()
                .width(pct(100.0))
                .padding_xy(Size {
                    width: 16.0,
                    height: 10.0,
                })
                .gap(Size {
                    width: 12.0,
                    height: 0.0,
                })
                .align_items(Align::Center)
                .border_edges(Edges {
                    top: 1.0,
                    right: 0.0,
                    bottom: 0.0,
                    left: 0.0,
                })
                .border_color(KAGE_SUBTLE)
                .hover(|patch| patch.background(ColorToken::SURFACE_HOVER))
                .focusable()
                .accessible_label(name.clone())
                .cursor(Cursor::Pointer)
                .on_press(move || {
                    press_open.set(if expanded {
                        None
                    } else {
                        Some(press_name.clone())
                    });
                })
                .child(settings_icon(chevron, KAGE_FAINT))
                .child(
                    column()
                        .grow(1.0)
                        .min_width(px(0.0))
                        .child(name_line)
                        .child(
                            label(detail.join(" \u{b7} "))
                                .text_size(12.0)
                                .max_lines(Some(1))
                                .text_color(KAGE_MUTED),
                        ),
                )
                .child(toggle_switch(&name, switch_value.clone()));
            if expanded {
                let mut chips = row()
                    .wrap(true)
                    .gap(Size {
                        width: 6.0,
                        height: 6.0,
                    })
                    .align_items(Align::Center);
                for cap in super::settings_data::CAPABILITIES {
                    let granted = grants.iter().any(|have| have == cap);
                    let write_store = Rc::clone(&toggle_store);
                    let write_name = name.clone();
                    let write_grants = grants.clone();
                    chips = chips.child(grant_chip(cap, granted, move || {
                        let mut next: Vec<String> = write_grants
                            .iter()
                            .filter(|have| *have != cap)
                            .cloned()
                            .collect();
                        if !granted {
                            next.push(cap.to_owned());
                        }
                        let value = (!next.is_empty()).then(|| serde_json::json!(next));
                        write_store
                            .borrow_mut()
                            .config_set(&["plugins", "capabilities", &write_name], value);
                    }));
                }
                let remove_store = Rc::clone(&toggle_store);
                let remove_name = name.clone();
                plugin_row = column()
                    .width(pct(100.0))
                    .child(plugin_row)
                    .child(
                        column()
                            .padding_edges(Edges {
                                top: 0.0,
                                right: 16.0,
                                bottom: 12.0,
                                left: 42.0,
                            })
                            .gap(Size {
                                width: 0.0,
                                height: 8.0,
                            })
                            .child(
                                label("Capabilities granted in config.toml. A plugin still asks for each one before it gets it.")
                                    .text_size(12.0)
                                    .text_color(KAGE_MUTED),
                            )
                            .child(chips)
                            .child(
                                row().child(form_button("Remove plugin", Press::Danger, move || {
                                        remove_store.borrow_mut().remove_plugin(&remove_name);
                                    })),
                            ),
                    );
            }
            rows = rows.child(plugin_row);
            // The switch writes the disabled list, and drops the deprecated
            // allowlist once it is touched, as the egui page did.
            let last = RwSignal::new(enabled);
            commit(switch_value.clone(), move |on| {
                if last.get() == on {
                    return;
                }
                last.set(on);
                let list = super::settings_data::toggled_disabled(
                    &toggle_snapshot.installed_plugins,
                    &toggle_snapshot.plugins.disabled,
                    &toggle_name,
                    on,
                );
                let value = (!list.is_empty()).then(|| serde_json::json!(list));
                let mut data = toggle_store.borrow_mut();
                data.config_set(&["plugins", "disabled"], value);
                if !toggle_snapshot.plugins.enabled.is_empty() {
                    data.config_set(&["plugins", "enabled"], None);
                }
            });
        }
        rows.into_any()
    };
    let list_key = {
        let plugins = plugins.clone();
        let open = open_plugin.clone();
        move || format!("{:?}|{:?}", plugins.get(), open.get())
    };
    content = content.child(rebuild_on(list_key, list));
    let refresh = registry_request.clone();
    let refresh_store = Rc::clone(store);
    content = content
        .child(settings_action_group("From kura", "Refresh", move || {
            refresh.set(Some(refresh_store.borrow_mut().ask_registry(true)));
        }))
        .child(framed(
            text_input(registry_filter.clone()).placeholder("Filter packages"),
        ));
    let kura_key = {
        let store = Rc::clone(store);
        let tick = engine_tick.clone();
        let plugins = plugins.clone();
        let request = registry_request.clone();
        let filter = registry_filter.clone();
        let open = open_plugin.clone();
        let install = registry_install.clone();
        move || {
            tick.get();
            let data = store.borrow();
            let read = request.get().map(|id| data.registry(id).map(Result::is_ok));
            let installed = install
                .get()
                .map(|(name, id)| (name, data.registry_install(id).map(Result::is_ok)));
            format!(
                "{read:?}|{}|{:?}|{installed:?}|{}",
                filter.get(),
                open.get(),
                plugins.with(Vec::len)
            )
        }
    };
    let kura_store = Rc::clone(store);
    content = content.child(rebuild_on(kura_key, move || {
        let snapshot = kura_store
            .borrow()
            .config()
            .map(super::settings_data::Snapshot::parse)
            .unwrap_or_default();
        kura_section(
            &kura_store,
            &snapshot,
            registry_request.clone(),
            registry_filter.clone(),
            open_plugin.clone(),
            registry_install.clone(),
        )
    }));
    content
        .child(note(
            "Lua plugins load from the plugin directory when a session opens, so a change applies to the next session. Blocks and widgets a plugin draws carry its name as an owner badge.",
        ))
        .into_any()
}

/// One capability a plugin may be granted, accent-filled with a check when
/// it is, and pressing it flips the grant.
fn grant_chip(cap: &'static str, granted: bool, on_press: impl Fn() + 'static) -> Element<Panel> {
    let ink = if granted { KAGE_ACCENT } else { KAGE_MUTED };
    row()
        .shrink(0.0)
        .height(px(24.0))
        .padding_xy(Size {
            width: 8.0,
            height: 0.0,
        })
        .gap(Size {
            width: 5.0,
            height: 0.0,
        })
        .align_items(Align::Center)
        .background(if granted {
            ColorValue::from(KAGE_ACCENT_SOFT)
        } else {
            ColorValue::from(ColorToken::SURFACE)
        })
        .border(1.0)
        .border_color(if granted {
            ColorValue::from(KAGE_ACCENT)
        } else {
            ColorValue::from(KAGE_LINE)
        })
        .corner_radius(12.0)
        .role(Role::CheckBox)
        .accessible_label(cap)
        .accessible_checked(move || Checked::from(granted))
        .focusable()
        .cursor(Cursor::Pointer)
        .on_press(on_press)
        .child(show(
            move || granted,
            || {
                icon_at(
                    include_str!("../../assets/icons/check.svg"),
                    12.0,
                    KAGE_ACCENT,
                )
            },
        ))
        .child(mono_text(cap, 12.0).text_color(ink).max_lines(Some(1)))
}

/// The plugin registry's packages matching the filter: one expandable row
/// per package with its install button, and the outcome of the last
/// install. A registry the engine does not answer reads as a faint note.
#[allow(clippy::too_many_arguments)]
fn kura_section(
    store: &Rc<StoreCell>,
    snapshot: &super::settings_data::Snapshot,
    registry_request: RwSignal<Option<u64>>,
    registry_filter: RwSignal<String>,
    registry_open: RwSignal<Option<String>>,
    registry_install: RwSignal<Option<(String, u64)>>,
) -> AnyElement {
    let mut section = column().width(pct(100.0)).gap(Size {
        width: 0.0,
        height: 8.0,
    });
    let Some(read) = registry_request
        .get()
        .and_then(|id| store.borrow().registry(id).cloned())
    else {
        return section
            .child(note("Reading the registry\u{2026}"))
            .into_any();
    };
    let Ok(result) = read else {
        return section.child(note("Registry unavailable.")).into_any();
    };
    let filter = registry_filter.get();
    let packages: Vec<_> = result
        .packages
        .iter()
        .filter(|package| {
            registry_filter_matches(&filter, &package.name, &package.description, &package.tags)
        })
        .collect();
    if packages.is_empty() {
        section = section.child(note(if result.packages.is_empty() {
            "kura has no packages yet."
        } else {
            "No package matches."
        }));
    } else {
        let mut rows = settings_box();
        for package in &packages {
            let expanded = registry_open.get().as_deref() == Some(package.name.as_str());
            let local = snapshot
                .installed_plugins
                .iter()
                .find(|plugin| plugin.name == package.name);
            rows = rows.child(package_row(
                store,
                package,
                local,
                registry_open.clone(),
                registry_install.clone(),
                expanded,
            ));
        }
        section = section.child(rows);
    }
    let Some((name, id)) = registry_install.get() else {
        return section.into_any();
    };
    let outcome = store.borrow().registry_install(id).cloned();
    let outcome_store = Rc::clone(store);
    let outcome_name = name.clone();
    section = section.child(show(
        {
            let registry_install = registry_install.clone();
            move || registry_install.get().is_some()
        },
        move || {
            let store = outcome_store.clone();
            let outcome_name = outcome_name.clone();
            match outcome.clone() {
                None => note(format!("Installing {name}\u{2026}")).into_any(),
                Some(Err(why)) => {
                    let retry_store = Rc::clone(&store);
                    let retry_name = name.clone();
                    let retry_install = registry_install.clone();
                    let retry_outcome_name = outcome_name.clone();
                    column()
                        .gap(Size {
                            width: 0.0,
                            height: 6.0,
                        })
                        .child(label(why).text_size(12.0).text_color(ColorToken::ERROR))
                        .child(form_button("Replace anyway", Press::Plain, move || {
                            let request =
                                retry_store.borrow_mut().install_package(&retry_name, true);
                            retry_install.set(Some((retry_outcome_name.clone(), request)));
                        }))
                        .into_any()
                }
                Some(Ok(done)) => {
                    let verb = match &done.previous {
                        Some(previous) if previous != &done.version => {
                            format!("Updated {name} from {previous} to {}", done.version)
                        }
                        _ => format!("Installed {name} {}", done.version),
                    };
                    column()
                        .gap(Size {
                            width: 0.0,
                            height: 6.0,
                        })
                        .child(
                            label(format!("{verb}. It loads with the next session."))
                                .text_size(12.0)
                                .text_color(KAGE_OK),
                        )
                        .into_any()
                }
            }
        },
    ));
    section.into_any()
}

/// One registry package: its name with capability badges and its version
/// state, its description, and once opened what it asks for and its
/// install button.
fn package_row(
    store: &Rc<StoreCell>,
    package: &kage_client::wire::RegistryPackage,
    local: Option<&super::settings_data::InstalledPlugin>,
    registry_open: RwSignal<Option<String>>,
    registry_install: RwSignal<Option<(String, u64)>>,
    expanded: bool,
) -> Element<Panel> {
    let installed = local
        .filter(|plugin| plugin.from_registry)
        .and_then(|plugin| plugin.version.clone());
    let trail: AnyElement = match (&installed, &package.version) {
        (Some(have), Some(latest)) if have != latest => {
            small_badge(format!("update {latest}"), Tone::warn()).into_any()
        }
        (Some(have), _) => small_badge(format!("installed {have}"), Tone::ok()).into_any(),
        (None, Some(latest)) => mono_text(latest.clone(), 12.0)
            .text_color(KAGE_INK)
            .into_any(),
        (None, None) => small_badge("unavailable".to_owned(), Tone::faint()).into_any(),
    };
    let mut name_line = row()
        .gap(Size {
            width: 6.0,
            height: 0.0,
        })
        .align_items(Align::Center)
        .child(
            mono_text(package.name.clone(), 12.0)
                .text_color(KAGE_INK)
                .max_lines(Some(1)),
        );
    for cap in &package.capabilities {
        name_line = name_line.child(small_badge(cap.name.clone(), Tone::plain()));
    }
    let chevron = if expanded {
        include_str!("../../assets/icons/chevron-down.svg")
    } else {
        include_str!("../../assets/icons/chevron-right.svg")
    };
    let press_open = registry_open.clone();
    let press_name = package.name.clone();
    let description = package.description.clone();
    let has_description = !description.is_empty();
    let mut row_element = row()
        .width(pct(100.0))
        .padding_xy(Size {
            width: 16.0,
            height: 10.0,
        })
        .gap(Size {
            width: 12.0,
            height: 0.0,
        })
        .align_items(Align::Center)
        .border_edges(Edges {
            top: 1.0,
            right: 0.0,
            bottom: 0.0,
            left: 0.0,
        })
        .border_color(KAGE_SUBTLE)
        .hover(|patch| patch.background(ColorToken::SURFACE_HOVER))
        .focusable()
        .accessible_label(package.name.clone())
        .cursor(Cursor::Pointer)
        .on_press(move || {
            press_open.set(if expanded {
                None
            } else {
                Some(press_name.clone())
            });
        })
        .child(settings_icon(chevron, KAGE_FAINT))
        .child(
            column()
                .grow(1.0)
                .min_width(px(0.0))
                .child(name_line)
                .child(show(
                    move || has_description,
                    move || {
                        label(description.clone())
                            .text_size(12.0)
                            .text_color(KAGE_MUTED)
                    },
                )),
        )
        .child(trail);
    if expanded {
        let install_store = Rc::clone(store);
        let install_name = package.name.clone();
        let install_registry = registry_install.clone();
        let mut details = column()
            .padding_edges(Edges {
                top: 0.0,
                right: 16.0,
                bottom: 12.0,
                left: 42.0,
            })
            .gap(Size {
                width: 0.0,
                height: 6.0,
            });
        if let Some(homepage) = &package.homepage {
            details = details.child(
                label(homepage.clone())
                    .text_size(12.0)
                    .text_color(KAGE_FAINT),
            );
        }
        if let Some(why) = &package.unavailable {
            details = details.child(label(why.clone()).text_size(12.0).text_color(KAGE_WARN));
        }
        if package.capabilities.is_empty() {
            details = details.child(note("Asks for no capabilities."));
        } else {
            details = details.child(note("Asks for:"));
            for cap in &package.capabilities {
                details = details.child(
                    label(format!("{}: {}", cap.name, cap.summary))
                        .text_size(12.0)
                        .text_color(KAGE_INK),
                );
            }
        }
        if let Some(latest) = &package.version {
            let action = match (&installed, local) {
                (Some(have), _) if have == latest => None,
                (Some(_), _) => Some(format!("Update to {latest}")),
                (None, Some(_)) => Some("Replace the local plugin".to_owned()),
                (None, None) => Some(format!("Install {latest}")),
            };
            if let Some(label_text) = action {
                details = details.child(
                    button(label_text)
                        .primary()
                        .cursor(Cursor::Pointer)
                        .on_press(move || {
                            let request = install_store
                                .borrow_mut()
                                .install_package(&install_name, false);
                            install_registry.set(Some((install_name.clone(), request)));
                        }),
                );
            }
        }
        row_element = column().width(pct(100.0)).child(row_element).child(details);
    }
    row_element
}
/// Connection: how the client reaches the engine, and whether it is up.
fn connection(store: &Rc<StoreCell>) -> AnyElement {
    let store_ref = store.borrow();
    let link = store_ref.link();
    let link_name = link.name;
    let endpoint = link.detail.clone();
    let connect = store_ref.connect().clone();
    let state = store_ref.state();
    let version = state
        .agent
        .as_ref()
        .and_then(|agent| agent.version.clone())
        .map_or_else(|| "unknown".to_owned(), |version| format!("kage {version}"));
    let steer = state.steer_available();
    let load = state
        .capabilities
        .as_ref()
        .is_some_and(|caps| caps.load_session);
    let open = state.sessions.values().filter(|s| s.opened).count();
    let saved = store_ref.prefs().kage_path.clone();
    drop(store_ref);

    let mut features: Vec<&str> = Vec::new();
    if steer {
        features.push("steer");
    }
    if load {
        features.push("session/load");
    }
    let detail = format!(
        "{endpoint} \u{b7} {version} \u{b7} {open} sessions{}",
        if features.is_empty() {
            String::new()
        } else {
            format!(" \u{b7} {}", features.join(", "))
        }
    );
    let (word, dot) = match &connect {
        crate::transport::State::Connected => ("Connected", Tone::ok()),
        crate::transport::State::Connecting => ("Connecting", Tone::warn()),
        crate::transport::State::Reconnecting { .. } => ("Reconnecting", Tone::warn()),
        crate::transport::State::Refused(_) => ("Refused", Tone::danger()),
        crate::transport::State::Closed => ("Closed", Tone::faint()),
    };
    let binary = if link_name == "kage rpc" {
        #[cfg(not(target_arch = "wasm32"))]
        {
            let program = engine_program(saved.as_deref());
            if program == "kage" {
                "kage from the PATH".to_owned()
            } else {
                program
            }
        }
        #[cfg(target_arch = "wasm32")]
        {
            let _ = saved;
            "unknown".to_owned()
        }
    } else {
        "unknown".to_owned()
    };
    column()
        .gap(Size {
            width: 0.0,
            height: 10.0,
        })
        .child(
            settings_group(
                "Transport",
                settings_box()
                    .child(preference_row(
                        "Connect with",
                        "Chosen when the client starts: the desktop app spawns kage rpc or dials a server, the browser attaches to the kage serve it came from",
                        small_badge(link_name, Tone::ok()),
                    ))
                    .child(preference_row(
                        "kage binary",
                        "The engine this app spawns: the one shipped beside it, else the one the setup screen picked",
                        mono_text(binary, 12.0).text_color(KAGE_INK),
                    ))
                    .child(preference_row(
                        "Endpoint",
                        "The token rides the kage.<token> subprotocol and is never shown",
                        mono_text(endpoint, 12.0).text_color(KAGE_INK),
                    )),
            ),
        )
        .child(
            settings_group(
                "Status",
                settings_box().child(
                    row()
                        .min_height(px(58.0))
                        .align_items(Align::Center)
                        .padding_xy(Size {
                            width: 16.0,
                            height: 12.0,
                        })
                        .gap(Size {
                            width: 8.0,
                            height: 0.0,
                        })
                        .child(status_dot(dot.fg))
                        .child(
                            column()
                                .gap(Size {
                                    width: 0.0,
                                    height: 2.0,
                                })
                                .child(label(word).text_size(13.0).text_color(KAGE_INK))
                                .child(label(detail).text_size(12.0).text_color(KAGE_MUTED)),
                        ),
                ),
            ),
        )
        .into_any()
}
/// Keyboard: boxed bindings, with keycaps aligned opposite each action.
fn keyboard(store: &Rc<StoreCell>) -> AnyElement {
    let store = store.borrow();
    let enter_sends = store.prefs().enter_sends;
    let vim = store.prefs().vim;
    let composer = [
        Shortcut {
            label: "Send",
            keys: if enter_sends { "Enter" } else { "Ctrl Enter" },
        },
        Shortcut {
            label: "Newline",
            keys: if enter_sends { "Shift Enter" } else { "Enter" },
        },
        Shortcut {
            label: "Queue while running",
            keys: if enter_sends { "Enter" } else { "Ctrl Enter" },
        },
    ];
    column()
        .child(settings_group("Shortcuts", shortcut_rows(&SHORTCUTS)))
        .child(settings_group("Composer", shortcut_rows(&composer)))
        .child(settings_group(
            if vim {
                "Vim mode (on)"
            } else {
                "Vim mode (off; turn it on under General)"
            },
            shortcut_rows(&VIM_SHORTCUTS),
        ))
        .into_any()
}

/// One table of bindings, with the keys in individual caps.
fn shortcut_rows(rows: &[Shortcut]) -> impl IntoElement {
    let mut table = settings_box();
    for binding in rows {
        let mut caps = row().wrap(true).justify_content(Justify::End).gap(Size {
            width: 4.0,
            height: 4.0,
        });
        for key in binding.keys.split_ascii_whitespace() {
            caps = caps.child(
                panel()
                    .padding_xy(Size {
                        width: 6.0,
                        height: 1.0,
                    })
                    .background(KAGE_FILL)
                    .border(1.0)
                    .border_color(KAGE_SUBTLE)
                    .corner_radius(KEY_CAP_RADIUS)
                    .child(mono_text(key, 10.5).text_color(KAGE_MUTED)),
            );
        }
        table = table.child(
            row()
                .min_height(px(38.0))
                .padding_xy(Size {
                    width: 16.0,
                    height: 8.0,
                })
                .border_edges(Edges {
                    top: 1.0,
                    right: 0.0,
                    bottom: 0.0,
                    left: 0.0,
                })
                .border_color(KAGE_SUBTLE)
                .gap(Size {
                    width: 12.0,
                    height: 0.0,
                })
                .align_items(Align::Center)
                .child(label(binding.label).text_size(13.0).grow(1.0))
                .child(caps.max_width(pct(55.0))),
        );
    }
    table
}

/// Archived Sessions: every archived id with a Restore button.
fn archived(store: &Rc<StoreCell>) -> AnyElement {
    let ids: Vec<String> = store.borrow().prefs().archived.iter().cloned().collect();
    if ids.is_empty() {
        return column()
            .padding_xy(Size {
                width: 8.0,
                height: 48.0,
            })
            .gap(Size {
                width: 0.0,
                height: 8.0,
            })
            .align_items(Align::Center)
            .child(icon_at(Section::Archived.icon(), 18.0, KAGE_FAINT))
            .child(
                label("Nothing archived. Archive a session from its \u{2026} menu.")
                    .text_size(13.0)
                    .text_color(KAGE_FAINT),
            )
            .into_any();
    }
    let mut rows = settings_box();
    for id in ids {
        let store_ref = store.borrow();
        let title = store_ref
            .session_title(&id)
            .unwrap_or("untitled session")
            .to_owned();
        let project = store_ref
            .state()
            .directory
            .iter()
            .find(|info| info.session_id == id)
            .map(|info| super::bridge::project_name_from(Some(&info.cwd)));
        drop(store_ref);
        let store = Rc::clone(store);
        let restore_id = id.clone();
        rows = rows.child(
            row()
                .min_height(px(56.0))
                .align_items(Align::Center)
                .padding_xy(Size {
                    width: 16.0,
                    height: 12.0,
                })
                .gap(Size {
                    width: 12.0,
                    height: 0.0,
                })
                .border_edges(Edges {
                    top: 1.0,
                    right: 0.0,
                    bottom: 0.0,
                    left: 0.0,
                })
                .border_color(KAGE_SUBTLE)
                .child(icon_at(Section::Archived.icon(), 14.0, KAGE_FAINT))
                .child(
                    column()
                        .grow(1.0)
                        .min_width(px(0.0))
                        .gap(Size {
                            width: 0.0,
                            height: 2.0,
                        })
                        .child(
                            label(title)
                                .text_size(13.0)
                                .text_color(KAGE_INK)
                                .max_lines(Some(1)),
                        )
                        .child(
                            label(project.unwrap_or_else(|| "No project".to_owned()))
                                .text_size(12.0)
                                .text_color(KAGE_MUTED)
                                .max_lines(Some(1)),
                        ),
                )
                .child(form_button("Restore", Press::Plain, move || {
                    store.borrow_mut().restore(&restore_id);
                })),
        );
    }
    column()
        .child(note(
            "The archive is this client's mark; the session stays recorded on the engine.",
        ))
        .child(rows)
        .into_any()
}

/// About: the kage version and the versions the gate report names.
fn about(store: &Rc<StoreCell>) -> AnyElement {
    let store_ref = store.borrow();
    let state = store_ref.state();
    let engine = state
        .agent
        .as_ref()
        .and_then(|agent| agent.version.clone())
        .unwrap_or_else(|| "unknown".to_owned());
    let protocol = state
        .protocol_version
        .map(|version| format!("ACP v{version}"))
        .unwrap_or_else(|| "unknown".to_owned());
    let gate = store_ref.gate().lines().join(" \u{b7} ");
    let mark = super::brand::mark_image_at(48.0);
    drop(store_ref);
    let body = column()
        .padding_edges(Edges {
            top: 8.0,
            right: 0.0,
            bottom: 0.0,
            left: 0.0,
        })
        .gap(Size {
            width: 0.0,
            height: 18.0,
        })
        .child(
            row()
                .align_items(Align::Center)
                .gap(Size {
                    width: 14.0,
                    height: 0.0,
                })
                .child(
                    image(move || mark.image())
                        .width(px(48.0))
                        .height(px(48.0))
                        .shrink(0.0),
                )
                .child(
                    column()
                        .gap(Size {
                            width: 0.0,
                            height: 2.0,
                        })
                        .child(
                            label("kage")
                                .text_size(16.0)
                                .weight(FontWeight::SEMI_BOLD)
                                .text_color(KAGE_INK_STRONG),
                        )
                        .child(
                            mono_text(
                                format!("desktop {} \u{b7} engine {engine}", env!("KAGE_VERSION")),
                                12.0,
                            )
                            .text_color(KAGE_MUTED),
                        ),
                ),
        )
        .child(
            settings_box()
                .child(preference_row(
                    "Protocol",
                    "The Agent Client Protocol with the _kage/* extensions",
                    small_badge(protocol, Tone::plain()),
                ))
                .child(preference_row(
                    "Compatibility",
                    "What the initialize answer passed.",
                    label(if gate.is_empty() {
                        "ok".to_owned()
                    } else {
                        gate
                    }),
                )),
        );
    #[cfg(not(target_arch = "wasm32"))]
    let body = body.child(updates_card(store));
    body.into_any()
}

/// One provider lead tile: the catalog logo on a white tile while it is
/// fetched, falling back to the two-letter tile, as the reference led its
/// provider rows.
fn logo_tile(id: &str, logos: &RwSignal<HashMap<String, ProviderLogo>>, size: f32) -> AnyElement {
    let id = id.to_owned();
    if logos.read(|map| !map.contains_key(&id)) {
        #[cfg(not(target_arch = "wasm32"))]
        {
            logos.update(|map| {
                map.entry(id.clone()).or_insert(ProviderLogo::Loading);
            });
            spawn_logo_fetch(id.clone(), logos.clone());
        }
        #[cfg(target_arch = "wasm32")]
        logos.update(|map| {
            map.insert(id.clone(), ProviderLogo::Failed);
        });
    }
    let read = logos.clone();
    let item_id = id.clone();
    let fallback_id = id.clone();
    for_each(
        move || vec![read.with(|map| map.get(&item_id).cloned())],
        |logo| match logo {
            Some(ProviderLogo::Ready(_)) => "ready".to_owned(),
            _ => "initials".to_owned(),
        },
        move |logo: Option<ProviderLogo>| match logo {
            Some(ProviderLogo::Ready(source)) => panel()
                .shrink(0.0)
                .width(px(size))
                .height(px(size))
                .align_items(Align::Center)
                .justify_content(Justify::Center)
                .background(ColorValue::from(Color::rgb(255, 255, 255)))
                .corner_radius(size * 0.28)
                .child(
                    image(move || source.image())
                        .width(px(size * 0.72))
                        .height(px(size * 0.72)),
                )
                .into_any(),
            _ => initials_tile(&fallback_id, size).into_any(),
        },
    )
    .into_any()
}

/// Fetches the catalog logo for `id` off the UI thread and stores the
/// decoded source, or the failure, for [`logo_tile`].
#[cfg(not(target_arch = "wasm32"))]
fn spawn_logo_fetch(id: String, logos: RwSignal<HashMap<String, ProviderLogo>>) {
    let apply_id = id.clone();
    let apply = smudge::core::channel::channel(move |bytes: Option<Vec<u8>>| {
        logos.update(|map| {
            map.insert(
                apply_id.clone(),
                match bytes {
                    Some(bytes) => ProviderLogo::Ready(app_owned_source(bytes)),
                    None => ProviderLogo::Failed,
                },
            );
        });
    });
    let _ = std::thread::Builder::new()
        .name("kage-logo".to_owned())
        .spawn(move || {
            let _ = apply.send(images::fetch_url_bytes(&kage_core::logo_url(&id)));
        });
}

/// Starts the load of a provider logo under the application's root owner.
/// The logo cache outlives the settings page, and a source dies with the
/// owner that started it, so a load under the page would leave a dead
/// source behind once the page closes.
#[cfg(not(target_arch = "wasm32"))]
fn app_owned_source(bytes: Vec<u8>) -> smudge::image::ImageSource {
    match smudge::core::reactive::Owner::app_root() {
        Some(root) => root.with(|| images::source_for_bytes(bytes)),
        None => images::source_for_bytes(bytes),
    }
}

/// One finished update action, applied on the UI thread.
#[cfg(not(target_arch = "wasm32"))]
enum UpdateWork {
    /// What a release check saw, when one ran.
    Checked(Option<crate::update::CheckOutcome>),
    /// Where an installed engine landed, or why it refused.
    EngineInstalled(Result<std::path::PathBuf, String>),
    /// Where an installed desktop landed, or why it refused.
    DesktopInstalled(Result<std::path::PathBuf, String>),
}

/// The status lines the Updates card paints: what the last release check
/// saw for the engine and this client, then a failed check's reason. Each
/// line carries the token its text paints in.
#[cfg(not(target_arch = "wasm32"))]
fn update_lines(store: &Rc<StoreCell>) -> Vec<(String, ColorToken)> {
    let prefs = store.borrow().prefs().clone();
    let engine = store
        .borrow()
        .state()
        .agent
        .as_ref()
        .and_then(|agent| agent.version.clone());
    let desktop = env!("KAGE_VERSION");
    let nightly = prefs.channel == crate::prefs::Channel::Nightly;
    let mut lines = if nightly {
        let engine_line = match prefs.latest_nightly.as_ref() {
            Some(build) => format!(
                "engine: nightly {} ({}) published",
                build.date,
                &build.commit[..build.commit.len().min(7)]
            ),
            None => "engine: no nightly seen yet".to_owned(),
        };
        let desktop_line = match prefs.latest_nightly.as_ref() {
            Some(build) if option_env!("KAGE_BUILD_SHA").is_some_and(|sha| sha == build.commit) => {
                format!("desktop {desktop}; on the {} nightly", build.date)
            }
            Some(build) => format!("desktop {desktop}; nightly {} available", build.date),
            None => "desktop: no nightly seen yet".to_owned(),
        };
        vec![
            (engine_line, ColorToken::TEXT),
            (desktop_line, ColorToken::TEXT_MUTED),
        ]
    } else {
        let engine_line = match (prefs.latest_version.as_deref(), engine.as_deref()) {
            (Some(latest), Some(now)) if kage_core::build::is_nightly(now) => {
                format!("engine {now}; the newest release is {latest}")
            }
            (Some(latest), Some(now)) if crate::update::reported_behind(latest, now) => {
                format!("engine {now}; {latest} is available")
            }
            (Some(latest), Some(now)) => format!("engine {now}; current with {latest}"),
            (Some(latest), None) => format!("engine version unknown; {latest} is available"),
            (None, _) => "engine: no check has run yet".to_owned(),
        };
        let desktop_line = match prefs.latest_version.as_deref() {
            Some(latest) if kage_core::build::is_nightly(desktop) => {
                format!("desktop {desktop}; the newest release is {latest}")
            }
            Some(latest) if crate::update::reported_behind(latest, desktop) => {
                format!("desktop {desktop}; {latest} is available")
            }
            Some(latest) => format!("desktop {desktop}; current with {latest}"),
            None => "desktop: no check has run yet".to_owned(),
        };
        vec![
            (engine_line, ColorToken::TEXT),
            (desktop_line, ColorToken::TEXT_MUTED),
        ]
    };
    if let Some(why) = &prefs.check_error {
        lines.push((format!("last check failed: {why}"), ColorToken::WARNING));
    }
    lines
}

/// One small Updates button: a bordered pill that fills with the accent
/// when it is the active channel.
#[cfg(not(target_arch = "wasm32"))]
fn update_button(text: &'static str, accent: bool, press: impl Fn() + 'static) -> Element<Panel> {
    let tint = if accent {
        ColorToken::ACCENT_TEXT
    } else {
        KAGE_INK
    };
    let mut pill = panel()
        .shrink(0.0)
        .height(px(26.0))
        .padding_xy(Size {
            width: 10.0,
            height: 0.0,
        })
        .corner_radius(8.0)
        .border(1.0)
        .border_color(if accent {
            ColorToken::ACCENT
        } else {
            KAGE_LINE
        })
        .role(Role::Button)
        .accessible_label(text)
        .cursor(Cursor::Pointer)
        .align_items(Align::Center)
        .justify_content(Justify::Center)
        .child(label(text).text_size(12.0).text_color(tint));
    if accent {
        pill = pill.background(ColorToken::ACCENT);
    } else {
        pill = pill.background(KAGE_FILL);
    }
    pill.on_press(press)
}

/// About's Updates card: what the last release check saw, the channel
/// choice, a manual re-check, and the installs a newer build offers.
///
/// The check and the installs run on their own threads; the channel
/// applies each answer on the UI thread. The web build has no local
/// installs and never checks, so `about` leaves this card out there.
#[cfg(not(target_arch = "wasm32"))]
fn updates_card(store: &Rc<StoreCell>) -> AnyElement {
    let prefs = store.borrow().prefs().clone();
    let nightly = RwSignal::new(prefs.channel == crate::prefs::Channel::Nightly);
    let checking = RwSignal::new(false);
    let installing = RwSignal::new(None::<&'static str>);
    let note = RwSignal::new(None::<(bool, String)>);
    let lines = RwSignal::new(update_lines(store));

    let apply = {
        let store = Rc::clone(store);
        let checking = checking.clone();
        let installing = installing.clone();
        let note = note.clone();
        let lines = lines.clone();
        smudge::core::channel::channel(move |work: UpdateWork| match work {
            UpdateWork::Checked(outcome) => {
                checking.set(false);
                let Some(outcome) = outcome else {
                    return;
                };
                let engine = store
                    .borrow()
                    .state()
                    .agent
                    .as_ref()
                    .and_then(|agent| agent.version.clone());
                store.borrow_mut().update_prefs(|prefs| {
                    crate::update::apply_outcome(prefs, outcome, engine.as_deref())
                });
                crate::prefs::save(store.borrow().prefs());
                lines.set(update_lines(&store));
            }
            UpdateWork::EngineInstalled(result) => {
                installing.set(None);
                match result {
                    Ok(path) => {
                        let program = path.display().to_string();
                        store
                            .borrow_mut()
                            .update_prefs(|prefs| prefs.kage_path = Some(program));
                        crate::prefs::save(store.borrow().prefs());
                        store.borrow_mut().note(
                            kage_client::wire::NoticeTone::Success,
                            "engine installed; restart kage to use it",
                        );
                        note.set(Some((
                            true,
                            format!("engine installed at {}", path.display()),
                        )));
                    }
                    Err(why) => {
                        note.set(Some((false, why.clone())));
                        store
                            .borrow_mut()
                            .note(kage_client::wire::NoticeTone::Error, why);
                    }
                }
            }
            UpdateWork::DesktopInstalled(result) => {
                installing.set(None);
                match result {
                    Ok(path) => {
                        store.borrow_mut().note(
                            kage_client::wire::NoticeTone::Success,
                            format!(
                                "desktop installed at {}; restart kage to apply",
                                path.display()
                            ),
                        );
                        note.set(Some((
                            true,
                            format!(
                                "desktop installed at {}; restart kage to apply",
                                path.display()
                            ),
                        )));
                    }
                    Err(why) => {
                        note.set(Some((false, why.clone())));
                        store
                            .borrow_mut()
                            .note(kage_client::wire::NoticeTone::Error, why);
                    }
                }
            }
        })
    };

    let check: std::rc::Rc<dyn Fn()> = std::rc::Rc::new({
        let store = Rc::clone(store);
        let apply = apply.clone();
        let checking = checking.clone();
        move || {
            if checking.get() {
                return;
            }
            checking.set(true);
            let prefs = store.borrow().prefs().clone();
            let apply = apply.clone();
            std::thread::Builder::new()
                .name("kage-update-check".to_owned())
                .spawn(move || {
                    let _ = apply.send(UpdateWork::Checked(crate::update::run_check(&prefs, true)));
                })
                .expect("the check thread starts");
        }
    });
    let install: std::rc::Rc<dyn Fn(&'static str)> = std::rc::Rc::new({
        let apply = apply.clone();
        let installing = installing.clone();
        move |which: &'static str| {
            if installing.get().is_some() {
                return;
            }
            installing.set(Some(which));
            let apply = apply.clone();
            std::thread::Builder::new()
                .name("kage-install".to_owned())
                .spawn(move || {
                    let result = match which {
                        "engine" => crate::update::install_latest(),
                        _ => crate::update::install_desktop_latest(),
                    };
                    let _ = apply.send(match which {
                        "engine" => UpdateWork::EngineInstalled(result),
                        _ => UpdateWork::DesktopInstalled(result),
                    });
                })
                .expect("the install thread starts");
        }
    });

    let prefs = store.borrow().prefs().clone();
    let engine = store
        .borrow()
        .state()
        .agent
        .as_ref()
        .and_then(|agent| agent.version.clone());
    let desktop = env!("KAGE_VERSION");
    let on_nightly = prefs.channel == crate::prefs::Channel::Nightly;
    let engine_behind = crate::transport::stdio::bundled_engine().is_none()
        && if on_nightly {
            prefs.latest_nightly.is_some()
        } else {
            matches!(
                (prefs.latest_version.as_deref(), engine.as_deref()),
                (Some(latest), Some(now)) if crate::update::reported_behind(latest, now)
            )
        };
    let desktop_behind = if on_nightly {
        prefs.latest_nightly.as_ref().is_some_and(|build| {
            option_env!("KAGE_BUILD_SHA").is_some_and(|sha| sha != build.commit)
        })
    } else {
        prefs
            .latest_version
            .as_deref()
            .is_some_and(|latest| crate::update::reported_behind(latest, desktop))
    };

    let mut buttons = row().gap(Size {
        width: 8.0,
        height: 0.0,
    });
    let set_channel: std::rc::Rc<dyn Fn(crate::prefs::Channel)> = std::rc::Rc::new({
        let store = Rc::clone(store);
        let nightly = nightly.clone();
        let lines = lines.clone();
        move |channel: crate::prefs::Channel| {
            nightly.set(channel == crate::prefs::Channel::Nightly);
            {
                let mut store = store.borrow_mut();
                store.update_prefs(|prefs| prefs.channel = channel);
                crate::prefs::save(store.prefs());
            }
            lines.set(update_lines(&store));
        }
    });
    let on_stable = nightly.clone();
    let pick_stable = std::rc::Rc::clone(&set_channel);
    buttons = buttons.child(show(
        move || !on_stable.get(),
        move || {
            let pick_stable = std::rc::Rc::clone(&pick_stable);
            update_button("Stable", true, move || {
                pick_stable(crate::prefs::Channel::Latest)
            })
            .into_any()
        },
    ));
    let off_stable = nightly.clone();
    let pick_stable = std::rc::Rc::clone(&set_channel);
    buttons = buttons.child(show(
        move || off_stable.get(),
        move || {
            let pick_stable = std::rc::Rc::clone(&pick_stable);
            update_button("Stable", false, move || {
                pick_stable(crate::prefs::Channel::Latest)
            })
            .into_any()
        },
    ));
    let on_nightly = nightly.clone();
    let pick_nightly = std::rc::Rc::clone(&set_channel);
    buttons = buttons.child(show(
        move || on_nightly.get(),
        move || {
            let pick_nightly = std::rc::Rc::clone(&pick_nightly);
            update_button("Nightly", true, move || {
                pick_nightly(crate::prefs::Channel::Nightly)
            })
            .into_any()
        },
    ));
    let off_nightly = nightly.clone();
    let pick_nightly = std::rc::Rc::clone(&set_channel);
    buttons = buttons.child(show(
        move || !off_nightly.get(),
        move || {
            let pick_nightly = std::rc::Rc::clone(&pick_nightly);
            update_button("Nightly", false, move || {
                pick_nightly(crate::prefs::Channel::Nightly)
            })
            .into_any()
        },
    ));
    let is_checking = checking.clone();
    buttons = buttons.child(show(
        move || is_checking.get(),
        move || update_button("Checking\u{2026}", false, || {}).into_any(),
    ));
    let idle = checking.clone();
    let run_check = std::rc::Rc::clone(&check);
    buttons = buttons.child(show(
        move || !idle.get(),
        move || {
            let run_check = std::rc::Rc::clone(&run_check);
            update_button("Check now", false, move || run_check()).into_any()
        },
    ));
    if engine_behind {
        let busy = installing.clone();
        let install_engine = std::rc::Rc::clone(&install);
        buttons = buttons.child(show(
            move || busy.get() == Some("engine"),
            move || {
                let install_engine = std::rc::Rc::clone(&install_engine);
                update_button("Installing\u{2026}", false, move || {
                    install_engine("engine")
                })
                .into_any()
            },
        ));
        let idle = installing.clone();
        let install_engine = std::rc::Rc::clone(&install);
        buttons = buttons.child(show(
            move || idle.get() != Some("engine"),
            move || {
                let install_engine = std::rc::Rc::clone(&install_engine);
                update_button("Install engine", false, move || install_engine("engine")).into_any()
            },
        ));
    }
    if desktop_behind {
        let busy = installing.clone();
        let install_desktop = std::rc::Rc::clone(&install);
        buttons = buttons.child(show(
            move || busy.get() == Some("desktop"),
            move || {
                let install_desktop = std::rc::Rc::clone(&install_desktop);
                update_button("Installing\u{2026}", false, move || {
                    install_desktop("desktop")
                })
                .into_any()
            },
        ));
        let idle = installing.clone();
        let install_desktop = std::rc::Rc::clone(&install);
        buttons = buttons.child(show(
            move || idle.get() != Some("desktop"),
            move || {
                let install_desktop = std::rc::Rc::clone(&install_desktop);
                update_button("Install desktop", false, move || install_desktop("desktop"))
                    .into_any()
            },
        ));
    }
    buttons = buttons.child(
        panel()
            .shrink(0.0)
            .height(px(26.0))
            .padding_xy(Size {
                width: 10.0,
                height: 0.0,
            })
            .gap(Size {
                width: 6.0,
                height: 0.0,
            })
            .align_items(Align::Center)
            .background(KAGE_FILL)
            .border(1.0)
            .border_color(KAGE_LINE)
            .corner_radius(8.0)
            .role(Role::Button)
            .accessible_label("Releases")
            .cursor(Cursor::Pointer)
            .on_press(crate::update::open_releases)
            .child(
                row()
                    .gap(Size {
                        width: 6.0,
                        height: 0.0,
                    })
                    .align_items(Align::Center)
                    .child(settings_icon(
                        include_str!("../../assets/icons/external-link.svg"),
                        ColorToken::TEXT_MUTED,
                    ))
                    .child(label("Releases").text_size(12.0).text_color(KAGE_INK)),
            ),
    );

    let lines_view = {
        let lines = lines.clone();
        for_each(
            move || lines.get().into_iter().enumerate().collect::<Vec<_>>(),
            |(index, _)| *index,
            move |(_, line)| label(line.0).text_size(12.0).text_color(line.1),
        )
        .column()
        .gap(Size {
            width: 0.0,
            height: 2.0,
        })
    };
    let has_note = note.clone();
    let note_text = note.clone();
    let note_view = show(
        move || has_note.get().is_some(),
        move || {
            let (ok, text) = note_text.get().unwrap_or((true, String::new()));
            label(text).text_size(12.0).text_color(if ok {
                ColorToken::SUCCESS
            } else {
                ColorToken::WARNING
            })
        },
    );

    settings_box()
        .child(preference_row(
            "Updates",
            "The public releases, checked at most once a day",
            column()
                .gap(Size {
                    width: 0.0,
                    height: 8.0,
                })
                .child(lines_view)
                .child(buttons)
                .child(note_view),
        ))
        .into_any()
}
