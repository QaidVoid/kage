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

use kage_core::permissions::{PermissionAction, RuleSet};
use std::cell::{Cell, RefCell};
use std::collections::HashMap;
use std::rc::Rc;
use std::time::Duration;

use kage_client::wire::UserTheme;
use smudge::core::element::Value;
use smudge::core::input::{Drag, Handled, Key, PointerButton};
use smudge::core::path::Dash;
use smudge::core::semantics::{Checked, Role, ValueRange};
use smudge::core::style::{Edges, Length};
use smudge::core::theme::ColorValue;
use smudge::core::timer::{TimerHandle, after_cancellable, every};
use smudge::core::window::Cursor;
use smudge::prelude::*;
use smudge::text::TextAlign;
use smudge::widgets::{ComboboxExt, ImageExt, combobox, dropdown};

use super::StoreCell;
use super::kage_palette::{
    KAGE_ACCENT, KAGE_ACCENT_SOFT, KAGE_BG, KAGE_DANGER, KAGE_DANGER_BD, KAGE_DANGER_SOFT,
    KAGE_FAINT, KAGE_FILL, KAGE_FILL_HOVER, KAGE_INK, KAGE_INK_STRONG, KAGE_LINE, KAGE_LINE_STRONG,
    KAGE_MUTED, KAGE_OK, KAGE_OK_BD, KAGE_OK_SOFT, KAGE_RAISED, KAGE_SEND_BG, KAGE_SEND_ICON,
    KAGE_SIDEBAR, KAGE_SUBTLE, KAGE_SUNKEN, KAGE_SURFACE, KAGE_WARN, KAGE_WARN_BD, KAGE_WARN_SOFT,
};
use crate::prefs::Prefs;
use crate::theme::ThemeChoice;
#[cfg(not(target_arch = "wasm32"))]
use crate::transport::stdio::engine_program;

mod directory;

use super::bridge::{AppState, McpRow, OptionRow, ProviderRow, ToolRuleRow};
#[cfg(not(target_arch = "wasm32"))]
use super::images;
use super::settings_data::{
    filled_lines, is_http_url, line_id, model_line, own_server, pairs, put, saved_entry,
    unless_empty,
};
use super::theme::FOCUS_INSIDE;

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

/// The colors a theme card and a theme chip preview a theme with.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct ThemeSwatch {
    /// The main surface.
    bg: Color,
    /// The sidebar strip.
    sidebar: Color,
    /// The accent bar.
    accent: Color,
}

/// The swatch of the theme `name`. The one of System has a dark strip
/// beside a light surface.
fn theme_swatch(name: &str, user: &[UserTheme]) -> ThemeSwatch {
    let of = |name: &str| {
        let palette = super::theme::theme_named(name, true, user);
        move |token| palette.color(token).unwrap_or(Color::BLACK)
    };
    let (surface, rail) = match name {
        "system" => (of("kage-dawn"), of("kage-shadow")),
        _ => (of(name), of(name)),
    };
    ThemeSwatch {
        bg: surface(KAGE_SURFACE),
        sidebar: rail(KAGE_BG),
        accent: rail(KAGE_ACCENT),
    }
}

/// The field of one System theme pick, led by the swatch of the theme.
fn theme_select_control(
    name: &str,
    picked: RwSignal<String>,
    themes: RwSignal<Vec<UserTheme>>,
) -> Element<Panel> {
    let (shown, known) = (picked.clone(), themes.clone());
    let choices = move || {
        let names = themes.with(|user| crate::themes::names(user));
        names
            .into_iter()
            .map(|name| (name.clone(), crate::themes::label(&name)))
            .collect()
    };
    row()
        .shrink(0.0)
        .align_items(Align::Center)
        .gap(Size {
            width: 8.0,
            height: 0.0,
        })
        .child(theme_chip(move || {
            known.with(|user| theme_swatch(&shown.get(), user))
        }))
        .child(select_control(name, choices, picked))
}

/// A field named `name` that shows which of `choices`, each a value and its
/// label, `picked` holds, and opens the list of them to pick another.
fn select_control(
    name: &str,
    choices: impl Fn() -> Vec<(String, String)> + 'static,
    picked: RwSignal<String>,
) -> Element<Panel> {
    let choices = Rc::new(choices);
    let selected = picked_index(&choices, picked, |index| index.unwrap_or(usize::MAX), Some);
    dropdown(
        move || choices().into_iter().map(|(_, label)| label).collect(),
        selected,
    )
    .width(px(SELECT_WIDTH))
    .height(px(32.0))
    .shrink(0.0)
    .border_color(KAGE_LINE)
    .corner_radius(8.0)
    .font_size(12.5)
    .accessible_label(name.to_owned())
    .cursor(Cursor::Pointer)
}

/// A [`select_control`] for a long list, which typing filters.
fn search_control(
    name: &str,
    choices: impl Fn() -> Vec<(String, String)> + 'static,
    picked: RwSignal<String>,
) -> Element<TextInput> {
    let choices = Rc::new(choices);
    let selected = picked_index(&choices, picked, |index| index, |index| index);
    combobox(
        move || choices().into_iter().map(|(_, label)| label).collect(),
        selected,
    )
    .empty_text("No match")
    .width(px(SELECT_WIDTH))
    .height(px(32.0))
    .shrink(0.0)
    .border_color(KAGE_LINE)
    .corner_radius(8.0)
    .font_size(12.5)
    .accessible_label(name.to_owned())
}

/// The place in `choices` of the value `picked` holds, as the signal a list
/// control selects with. What the control selects goes into `picked`, and a
/// cleared selection goes back to what was picked. `to` and `from` turn the
/// place into the control's own type and back.
fn picked_index<T: Clone + PartialEq + 'static>(
    choices: &Rc<impl Fn() -> Vec<(String, String)> + 'static>,
    picked: RwSignal<String>,
    to: fn(Option<usize>) -> T,
    from: fn(T) -> Option<usize>,
) -> RwSignal<T> {
    let index = {
        let (choices, picked) = (Rc::clone(choices), picked.clone());
        move || {
            let value = picked.get();
            to(choices().iter().position(|(choice, _)| *choice == value))
        }
    };
    let selected = RwSignal::new(index());
    let (follow, now) = (selected.clone(), index.clone());
    let _effect = RenderEffect::new(move || {
        let index = now();
        if follow.read(|shown| *shown != index) {
            follow.set(index);
        }
    });
    let (values, shown) = (Rc::clone(choices), selected.clone());
    commit(selected.clone(), move |place| {
        let value = from(place).and_then(|place| values().into_iter().nth(place));
        match value {
            Some((value, _)) if picked.read(|picked| *picked != value) => picked.set(value),
            Some(_) => {}
            None => shown.set(index()),
        }
    });
    selected
}

/// The width of a [`select_control`].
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
            ("checkpoints", "Keep changed files for /restore"),
        ],
    ),
    (
        "Subagents",
        &[
            (SUBAGENT_MODEL, "Model"),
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

/// The engine option that names the model subagents run with.
const SUBAGENT_MODEL: &str = "agent_model";

/// The option names that only the terminal UI acts on.
const TERMINAL_OPTIONS: [&str; 11] = [
    "theme",
    "theme_dark",
    "theme_light",
    "mouse",
    "motion",
    "editor",
    "input_min_lines",
    "input_max_lines",
    "transcript_on_exit",
    "leader",
    "timeoutlen",
];

/// Whether the Agent & Sessions page can change `option` but no group
/// names it, as with one of a newer engine. The page lists it under a
/// heading of its own.
#[must_use]
pub fn is_unlisted_option(option: &OptionRow) -> bool {
    let mut listed = ENGINE_OPTION_GROUPS.iter().flat_map(|(_, rows)| *rows);
    let has_control = !option.choices.is_empty()
        || option.value.parse::<bool>().is_ok()
        || option.value.trim().parse::<f64>().is_ok();
    has_control
        && !TERMINAL_OPTIONS.contains(&option.name.as_str())
        && !listed.any(|(name, _)| *name == option.name)
}

/// What the page says about the engine option named `name`, which the
/// engine describes as `doc` for its own notation of the value. An option
/// the page shows in another unit or with other words has its own text.
#[must_use]
pub fn option_hint(name: &str, doc: &str) -> String {
    match name {
        "thinking_level" => {
            "Thinking level for new sessions. Auto is high, or the nearest level the model accepts."
                .to_owned()
        }
        SUBAGENT_MODEL => {
            "The model subagents run with, unless the call or the definition of the agent names one. Inherit is the model of the session."
                .to_owned()
        }
        "agent_timeout" => {
            "How long one agent run may take before it is stopped, such as 90 s or 5 min. 0 means no limit."
                .to_owned()
        }
        "swarm_timeout_ms" => {
            "How long one agent of a swarm may run before it is cancelled, such as 90 s or 5 min."
                .to_owned()
        }
        _ => doc.replace('`', ""),
    }
}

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

/// The units the number of the option named `name` is written in, largest
/// first, with the size of each in the option's own unit.
fn stepper_units(name: &str) -> &'static [(&'static str, f64)] {
    match name {
        "compaction_threshold" => &[("%", 0.01)],
        "compaction_reserve_tokens" => &[(" tokens", 1.0)],
        "swarm_timeout_ms" => &[(" min", 60_000.0), (" s", 1_000.0), (" ms", 1.0)],
        "agent_timeout" => &[(" min", 60.0), (" s", 1.0)],
        "agent_budget" => &[("k", 1_000.0), ("", 1.0)],
        _ => &[("", 1.0)],
    }
}

/// The unit a number typed without one has for the option named `name`.
fn stepper_typed_unit(name: &str) -> (&'static str, f64) {
    match name {
        "compaction_threshold" => ("%", 0.01),
        "swarm_timeout_ms" => (" s", 1_000.0),
        "agent_timeout" => (" s", 1.0),
        _ => ("", 1.0),
    }
}

/// `value` counted in `size`, without the noise of a division.
fn in_units(value: f64, size: f64) -> f64 {
    (value / size * 1_000.0).round() / 1_000.0
}

/// The text the stepper of the option named `name` shows at `value`, in the
/// largest unit that says it exactly.
#[must_use]
pub fn stepper_display(name: &str, value: f64) -> String {
    let zero_is_off = matches!(
        name,
        "compaction_reserve_tokens" | "agent_max_turns" | "agent_timeout" | "agent_budget"
    );
    if value == 0.0 && zero_is_off {
        return "Off".to_owned();
    }
    let units = stepper_units(name);
    let (unit, size) = units
        .iter()
        .find(|(_, size)| value % size == 0.0)
        .unwrap_or(&units[units.len() - 1]);
    format!("{}{unit}", in_units(value, *size))
}

/// The value an engine option write carries for the option named `name`
/// at the stepper's `value`.
#[must_use]
pub fn stepper_json(name: &str, value: f64) -> serde_json::Value {
    if stepper_is_fraction(name) {
        serde_json::Value::from((value * 10_000.0).round() / 10_000.0)
    } else {
        serde_json::Value::from(value as i64)
    }
}

/// The text a stepper's field shows while the option named `name` is
/// edited at `value`, in the unit a number typed without one has.
#[must_use]
pub fn stepper_edit_text(name: &str, value: f64) -> String {
    let (unit, size) = stepper_typed_unit(name);
    format!("{}{unit}", in_units(value, size))
}

/// Reads the number a stepper's typed text carries for the option named
/// `name`. A number without a unit is in the one the field shows while it
/// is edited, a fraction such as `0.85` stays one, and `off` reads as
/// zero. Text that is no number the option accepts reads as nothing.
#[must_use]
pub fn stepper_parse(name: &str, text: &str) -> Option<f64> {
    let text = text.trim().to_ascii_lowercase();
    if text == "off" {
        return Some(0.0);
    }
    let digits = text
        .find(|c: char| !c.is_ascii_digit() && c != '.')
        .unwrap_or(text.len());
    let (number, unit) = text.split_at(digits);
    let number = number.parse::<f64>().ok()?;
    let unit = unit.trim();
    let size = if !unit.is_empty() {
        let mut units = stepper_units(name).iter();
        units.find(|(known, _)| known.trim() == unit)?.1
    } else if stepper_is_fraction(name) && number <= 1.0 {
        1.0
    } else {
        stepper_typed_unit(name).1
    };
    Some((number * size * 10_000.0).round() / 10_000.0)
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

/// One row of a table of keys that cannot change.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SettingRow {
    /// What the keys do.
    pub label: &'static str,
    /// The keys, as the key caps read.
    pub keys: &'static str,
}

/// The Vim bindings listed on the Keyboard page.
pub const VIM_ROWS: [SettingRow; 7] = [
    SettingRow {
        label: "Leave the composer",
        keys: "Esc",
    },
    SettingRow {
        label: "Move between rows",
        keys: "j k",
    },
    SettingRow {
        label: "First or last row",
        keys: "g g / Shift G",
    },
    SettingRow {
        label: "Open or close a row",
        keys: "z a",
    },
    SettingRow {
        label: "Find, next, previous",
        keys: "/ n N",
    },
    SettingRow {
        label: "Command line",
        keys: ":",
    },
    SettingRow {
        label: "Quit",
        keys: ":q",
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
        let keys = handles.clone();
        row()
            .on_key_capture(move |event| super::keyboard::record(&keys, event))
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
                    .inset(|| {
                        let compact = is_compact();
                        let at = |here: bool| if here { px(12.0) } else { Length::Auto };
                        Edges {
                            top: px(12.0),
                            right: at(!compact),
                            bottom: Length::Auto,
                            left: at(compact),
                        }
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
                    .activate_on_keys()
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
        .child(label(text.into()).font_size(10.5).text_color(tone.fg))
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
                .font_size(size * 0.375)
                .font_weight(700)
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
                .font_size(SUBGROUP_TEXT_SIZE)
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
                .wrap(true)
                .width(pct(100.0))
                .min_height(px(26.0))
                .align_items(Align::Center)
                .child(
                    label(title)
                        .font_size(13.0)
                        .font_weight(600)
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
                        .activate_on_keys()
                        .role(Role::Button)
                        .accessible_label(action.to_owned())
                        .cursor(Cursor::Pointer)
                        .on_press(on_press)
                        .child(settings_icon(glyph, ColorValue::from(KAGE_MUTED)))
                        .child(
                            label(action.to_owned())
                                .font_size(12.0)
                                .text_color(KAGE_INK),
                        ),
                ),
        )
}

/// The window width below which Settings shows the sections as icons.
const COMPACT_WIDTH: f32 = 640.0;

/// Whether the window is too narrow for the names of the sections. Outside
/// a live window the size reads zero, which counts as wide.
fn is_compact() -> bool {
    let width = smudge::core::window::size().width;
    width > 0.0 && width < COMPACT_WIDTH
}

/// The sidebar heading stays visible while the tabs scroll on short
/// windows. A narrow window keeps only the icons of the sections, with the
/// button that closes Settings over them.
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
                .class(FOCUS_INSIDE)
                .activate_on_keys()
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
                .child(show(
                    || !is_compact(),
                    move || {
                        label(entry.label())
                            .font_size(13.0)
                            .max_lines(Some(1))
                            .text_color(ink.clone())
                    },
                )),
        );
    }
    column()
        .width(|| px(if is_compact() { 55.0 } else { 224.0 }))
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
                .child(show(
                    || !is_compact(),
                    || {
                        label("Settings")
                            .font_size(16.0)
                            .font_weight(700)
                            .text_color(KAGE_INK_STRONG)
                    },
                )),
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
                    .padding_edges(|| {
                        let side = if is_compact() { 16.0 } else { 32.0 };
                        Edges {
                            top: 22.0,
                            right: side,
                            bottom: 32.0,
                            left: side,
                        }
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
        Section::General => general(handles),
        Section::Agents => agents(
            store,
            &handles.engine_options,
            &handles.engine_options_error,
            &handles.engine_tick,
        )
        .into_any(),
        Section::Providers => {
            providers(store, &handles.providers, &handles.provider_logos).into_any()
        }
        Section::Mcp => mcp(store, &handles.config_ready, &handles.mcp_servers).into_any(),
        Section::Permissions => permissions(
            store,
            &handles.permission_mode,
            &handles.tool_rules,
            &handles.engine_tick,
        ),
        Section::Plugins => plugins(store, &handles.engine_tick).into_any(),
        Section::Connection => connection(store, &handles.engine_tick),
        Section::Keyboard => super::keyboard::page(
            store,
            &handles.keys,
            &handles.recording,
            &handles.engine_tick,
        ),
        Section::Archived => {
            let tick = handles.engine_tick.clone();
            let key_store = Rc::clone(store);
            rebuild_on(
                move || {
                    tick.get();
                    format!("{:?}", archived_sessions(&key_store.borrow()))
                },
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
                    .font_size(17.0)
                    .font_weight(700)
                    .text_color(KAGE_INK_STRONG),
            ),
        )
        .child(content)
        .into_any()
}

/// A faint hint line under a page section.
fn note(text: impl Into<String>) -> Element<Label> {
    label(text.into()).font_size(12.0).text_color(KAGE_FAINT)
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

/// The value of a control that starts at `start`, follows `source` and
/// hands what the user sets to `write`. A value that comes from `source`
/// is not written back.
fn synced<T: Clone + PartialEq + 'static>(
    start: T,
    source: impl Fn() -> Option<T> + 'static,
    write: impl Fn(T) + 'static,
) -> RwSignal<T> {
    let value = RwSignal::new(start.clone());
    let known = Rc::new(RefCell::new(start));
    let (shown, seen) = (value.clone(), Rc::clone(&known));
    let _follow = RenderEffect::new(move || {
        let Some(now) = source() else { return };
        seen.replace(now.clone());
        if shown.read(|shown| *shown != now) {
            shown.set(now);
        }
    });
    let set = value.clone();
    let _write = RenderEffect::new(move || {
        let now = set.get();
        if known.replace(now.clone()) != now {
            write(now);
        }
    });
    value
}

/// Whether `name` is made of letters, digits, dashes and underscores.
fn is_plain_name(name: &str) -> bool {
    !name.is_empty()
        && name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
}

/// The space above what shows under a field only at times.
const BELOW_FIELD: Edges<f32> = Edges {
    top: 8.0,
    right: 0.0,
    bottom: 0.0,
    left: 0.0,
};

/// What a form says about an address it cannot use.
const URL_WRONG: &str = "The address must start with http:// or https://.";

/// Puts the arguments in `text`, one per line, into `entry`. They stay as
/// saved while the text is still the one the form `opened` with, because
/// lines cannot tell an empty argument, or one of several lines, from others.
fn put_args(entry: &mut super::settings_data::Entry, text: &str, opened: &str) {
    if text != opened {
        put(entry, "args", unless_empty(filled_lines(text)));
    }
}

/// The headers in `text`, one per line, or what is wrong with them.
fn headers(text: &str) -> Result<std::collections::BTreeMap<String, String>, String> {
    pairs(text, ':').map_err(|line| format!("Write each header as Name: value, not as {line}."))
}

/// The variables in `text`, one per line, or what is wrong with them.
fn variables(text: &str) -> Result<std::collections::BTreeMap<String, String>, String> {
    pairs(text, '=').map_err(|line| format!("Write each variable as KEY=value, not as {line}."))
}

/// What a settings form says about saving: why it cannot, that the engine is
/// at it, or why the engine refused it.
#[derive(Clone)]
struct SaveLine {
    store: Rc<StoreCell>,
    /// Reads the signals that change when the engine answers.
    answered: Rc<dyn Fn()>,
    error: RwSignal<Option<String>>,
    request: RwSignal<Option<u64>>,
}

impl SaveLine {
    fn new(store: &Rc<StoreCell>, answered: impl Fn() + 'static) -> Self {
        Self {
            store: Rc::clone(store),
            answered: Rc::new(answered),
            error: RwSignal::new(None),
            request: RwSignal::new(None),
        }
    }

    /// Says nothing, as on a form that was just opened.
    fn clear(&self) {
        self.error.set(None);
        self.request.set(None);
    }

    /// Says why the form cannot be saved.
    fn refuse(&self, why: impl Into<String>) {
        self.request.set(None);
        self.error.set(Some(why.into()));
    }

    /// Follows the write `request`.
    fn sent(&self, request: u64) {
        self.error.set(None);
        self.request.set(Some(request));
    }

    /// The line, and whether it is about something that went wrong.
    fn text(&self) -> Option<(String, bool)> {
        (self.answered)();
        if let Some(why) = self.error.get() {
            return Some((why, true));
        }
        let request = self.request.get()?;
        match self.store.borrow().write_outcome(request) {
            None => Some(("Saving\u{2026}".to_owned(), false)),
            Some(Ok(())) => None,
            Some(Err(why)) => Some((format!("Not saved: {why}"), true)),
        }
    }

    /// The line under a form, while there is something to say.
    fn view(&self) -> AnyElement {
        let (shown, line, tone) = (self.clone(), self.clone(), self.clone());
        show(
            move || shown.text().is_some(),
            move || {
                let (line, tone) = (line.clone(), tone.clone());
                label(move || line.text().map_or_else(String::new, |(text, _)| text))
                    .width(pct(100.0))
                    .font_size(12.0)
                    .text_color(move || {
                        let failed = tone.text().is_some_and(|(_, failed)| failed);
                        ColorValue::from(if failed { KAGE_DANGER } else { KAGE_MUTED })
                    })
            },
        )
        .into_any()
    }

    /// Clears the line when `fields`, the text of the form, changes. The
    /// effect belongs to the form that is being built and ends with it.
    fn clear_on_edit(&self, fields: impl Fn() -> String + 'static) {
        let this = self.clone();
        let last = RefCell::new(None::<String>);
        let _effect = RenderEffect::new(move || {
            let now = fields();
            let before = last.replace(Some(now.clone()));
            if before.is_some_and(|before| before != now) {
                this.clear();
            }
        });
    }

    /// Runs `close` once the write lands. The effect belongs to the form
    /// that is being built and ends with it.
    fn close_when_saved(&self, close: impl Fn() + 'static) {
        let this = self.clone();
        let _effect = RenderEffect::new(move || {
            (this.answered)();
            let saved = this
                .request
                .get()
                .is_some_and(|request| this.store.borrow().write_outcome(request) == Some(&Ok(())));
            if saved {
                close();
            }
        });
    }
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
                .child(label(name.into()).font_size(13.0).text_color(KAGE_INK))
                .child(note(hint).font_size(12.0)),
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
fn loaded_line(plugins: &[super::settings_data::InstalledPlugin]) -> String {
    let all = plugins.len();
    let loaded = plugins
        .iter()
        .filter(|plugin| plugin.enabled && plugin.problem.is_none())
        .count();
    match (loaded, all) {
        (_, 0) => "No plugin is installed yet.".to_owned(),
        (1, 1) => "The one installed plugin loads.".to_owned(),
        _ if loaded == all => format!("All {all} installed plugins load."),
        _ => format!("{loaded} of {all} installed plugins load."),
    }
}

/// Builds `build` again each time `key` returns a new value. A view that
/// reads store data with no signal of its own keys on the signals and the
/// store values it shows, so it redraws when they move.
pub(super) fn rebuild_on(
    key: impl Fn() -> String + 'static,
    build: impl Fn() -> AnyElement + 'static,
) -> Element<Slot> {
    for_each(move || vec![key()], String::clone, move |_| build())
        .column()
        .width(pct(100.0))
}

/// How a settings form button reads.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Press {
    /// A quiet outlined button.
    Plain,
    /// The form's main action, on the accent.
    Primary,
    /// A destructive action, in the danger tone.
    Danger,
}

/// A 28px pill button for the settings forms, painted in the kage palette
/// for its `kind`.
pub(super) fn form_button(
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
            ColorValue::from(KAGE_SEND_ICON),
            ColorValue::from(KAGE_SEND_BG),
            ColorValue::from(KAGE_SEND_BG),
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
        .activate_on_keys()
        .role(Role::Button)
        .accessible_label(text.clone())
        .cursor(Cursor::Pointer)
        .on_press(on_press)
        .child(label(text).font_size(12.5).text_color(ink))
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
/// it is the stored choice. Pressing it writes its name into `theme`.
fn theme_card(name: &str, swatch: ThemeSwatch, theme: RwSignal<String>) -> Element<Panel> {
    let chosen = {
        let (theme, name) = (theme.clone(), name.to_owned());
        move || theme.with(|theme| *theme == name)
    };
    let text = ThemeChoice::from(name.to_owned()).label();
    let (selected, name) = (chosen.clone(), name.to_owned());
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
            ColorValue::from(if selected() {
                ColorToken::ACCENT
            } else {
                ColorToken::BORDER
            })
        })
        .corner_radius(12.0)
        .role(Role::RadioButton)
        .accessible_checked(move || Checked::from(chosen()))
        .activate_on_keys()
        .accessible_label(text.clone())
        .cursor(Cursor::Pointer)
        .on_press(move || theme.set(name.clone()))
        .child(swatch_preview(swatch))
        .child(
            label(text)
                .min_height(px(18.0))
                .font_size(12.0)
                .text_color(ColorToken::TEXT),
        )
}

/// A titled group has space above it and keeps the heading close to its content.
pub(super) fn settings_group(title: &str, content: impl IntoElement) -> Element<Panel> {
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
                .font_size(13.0)
                .font_weight(600)
                .text_color(KAGE_INK_STRONG),
        )
        .child(content)
}

/// A settings group surface, with the rows' hairlines clipped to its corners.
pub(super) fn settings_box() -> Element<Panel> {
    column()
        .width(pct(100.0))
        .background(ColorToken::SURFACE)
        .border(1.0)
        .border_color(KAGE_SUBTLE)
        .corner_radius(12.0)
        .clip(true)
}

/// A name with its badges, which go on the next line where the name leaves
/// them no room.
fn name_line(name: impl IntoElement) -> Element<Panel> {
    row()
        .wrap(true)
        .gap(Size {
            width: 6.0,
            height: 2.0,
        })
        .align_items(Align::Center)
        .child(name)
}

/// A bordered row, with the control taking its own space at the right.
fn preference_row(name: &str, hint: &str, control: impl IntoElement) -> Element<Panel> {
    preference_row_badged(name, row(), hint, control)
}

/// The least room the text of a [`preference_row`] keeps beside its control.
/// A control that leaves less goes below the text.
const ROW_TEXT_WIDTH: f32 = 180.0;

/// A [`preference_row`] whose name `badge` follows.
fn preference_row_badged(
    name: &str,
    badge: impl IntoElement,
    hint: &str,
    control: impl IntoElement,
) -> Element<Panel> {
    let name = name_line(label(name.to_owned()).font_size(13.0)).child(badge);
    row()
        .wrap(true)
        .min_height(px(58.0))
        .align_items(Align::Center)
        .padding_xy(Size {
            width: 16.0,
            height: 12.0,
        })
        .gap(Size {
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
        .child(
            column()
                .grow(1.0)
                .basis(px(ROW_TEXT_WIDTH))
                .min_width(px(0.0))
                .child(name)
                .child(note(hint).font_size(12.0)),
        )
        .child(control)
}

/// The 36x20 track and knob of a switch, on the accent while `value`
/// holds and an outline while it does not. It draws only. The caller owns
/// the press.
fn switch_track(value: RwSignal<bool>) -> Element<Panel> {
    let (side, line, knob) = (value.clone(), value.clone(), value.clone());
    let filled = move |on: &RwSignal<bool>, off: ColorToken| {
        ColorValue::from(if on.get() { KAGE_ACCENT } else { off })
    };
    row()
        .width(px(36.0))
        .height(px(20.0))
        .shrink(0.0)
        .padding(px(1.0))
        .align_items(Align::Center)
        .justify_content(move || {
            if side.get() {
                Justify::End
            } else {
                Justify::Start
            }
        })
        .border(1.0)
        .border_color(move || filled(&line, KAGE_FAINT))
        .background(move || filled(&value, KAGE_FILL))
        .corner_radius(10.0)
        .child(
            panel()
                .width(px(16.0))
                .height(px(16.0))
                .corner_radius(8.0)
                .background(move || {
                    if knob.get() {
                        ColorValue::from(Color::WHITE)
                    } else {
                        ColorValue::from(KAGE_FAINT)
                    }
                }),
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
        .activate_on_keys()
        .cursor(Cursor::Pointer)
        .on_press(move || flip.update(|on| *on = !*on))
}

/// The value of a preference, which follows the store and is written to it.
fn preference<T: Clone + PartialEq + 'static>(
    store: &Rc<StoreCell>,
    tick: &RwSignal<u64>,
    read: impl Fn(&Prefs) -> T + 'static,
    write: impl Fn(&mut Prefs, T) + 'static,
) -> RwSignal<T> {
    let start = read(store.borrow().prefs());
    let (tick, source, store) = (tick.clone(), Rc::clone(store), Rc::clone(store));
    synced(
        start,
        move || {
            tick.get();
            Some(read(source.borrow().prefs()))
        },
        move |value| {
            let mut store = store.borrow_mut();
            store.update_prefs(|prefs| write(prefs, value));
        },
    )
}

/// The whole preference row toggles its trailing switch.
fn preference_toggle(
    store: &Rc<StoreCell>,
    tick: &RwSignal<u64>,
    spec: GeneralToggle,
) -> Element<Panel> {
    let value = preference(
        store,
        tick,
        |prefs| toggle_value(prefs, spec.label),
        |prefs, on| set_toggle_value(prefs, spec.label, on),
    );
    let checked = value.clone();
    let indicator = switch_track(value.clone());
    preference_row(spec.label, spec.description, indicator)
        .class(FOCUS_INSIDE)
        .role(Role::Switch)
        .accessible_label(spec.label)
        .accessible_description(spec.description)
        .accessible_checked(move || Checked::from(checked.get()))
        .activate_on_keys()
        .cursor(Some(Cursor::Pointer))
        .cursor(Cursor::Pointer)
        .on_press(move || value.update(|on| *on = !*on))
}

/// The card of System and one for every theme, the chosen one outlined.
/// They follow the themes of the engine's machine.
fn theme_cards(
    store: &Rc<StoreCell>,
    tick: &RwSignal<u64>,
    themes: RwSignal<Vec<UserTheme>>,
) -> AnyElement {
    let theme = preference(
        store,
        tick,
        |prefs| String::from(prefs.theme.clone()),
        |prefs, name| prefs.theme = ThemeChoice::from(name),
    );
    let key = themes.clone();
    rebuild_on(
        move || format!("{:?}", key.get()),
        move || {
            let user = themes.get();
            let mut cards = row().wrap(true).gap(Size {
                width: 10.0,
                height: 10.0,
            });
            for name in std::iter::once("system".to_owned()).chain(crate::themes::names(&user)) {
                let swatch = theme_swatch(&name, &user);
                cards = cards.child(theme_card(&name, swatch, theme.clone()));
            }
            cards.into_any()
        },
    )
    .into_any()
}

/// General: theme cards and the two System picks, then grouped app preferences.
fn general(handles: &super::bridge::SettingsState) -> AnyElement {
    let store = &handles.store;
    let tick = &handles.engine_tick;
    let mut picks = settings_box();
    for (dark, name, hint, picked) in [
        (
            true,
            "System on a dark desktop",
            "The theme System draws when the desktop is dark",
            &handles.system_dark_theme,
        ),
        (
            false,
            "System on a light desktop",
            "The theme System draws when the desktop is light",
            &handles.system_light_theme,
        ),
    ] {
        let store = Rc::clone(store);
        let themes = handles.user_themes.clone();
        commit(picked.clone(), move |name| {
            let mut store = store.borrow_mut();
            let shown = crate::themes::system(dark, store.system_theme(dark), store.themes());
            if shown != name || !store.config_settled() {
                let own = name != crate::themes::default_for(dark);
                store.set_system_theme(dark, own.then_some(name.as_str()));
            }
        });
        let control = theme_select_control(name, picked.clone(), themes);
        picks = picks.child(preference_row(name, hint, control));
    }
    let cards = theme_cards(store, tick, handles.user_themes.clone());
    let mut content = column()
        .child(settings_group("Appearance", cards))
        .child(panel().height(px(10.0)))
        .child(picks);
    for (title, specs) in [
        ("Input", &GENERAL_TOGGLES[..2]),
        ("Chat", &GENERAL_TOGGLES[2..6]),
        ("Sessions", &GENERAL_TOGGLES[6..]),
    ] {
        let mut rows = settings_box();
        for &spec in specs {
            rows = rows.child(preference_toggle(store, tick, spec));
        }
        content = content.child(settings_group(title, rows));
    }
    content.into_any()
}

/// Agent and Sessions: the engine's options, grouped as the reference
/// groups them, each written back on change.
///
/// The controls follow the options signal, so a fresh answer from the
/// engine shows in the rows that are open.
fn agents(
    store: &Rc<StoreCell>,
    options: &RwSignal<Vec<OptionRow>>,
    error: &RwSignal<Option<String>>,
    tick: &RwSignal<u64>,
) -> AnyElement {
    let waiting = options.clone();
    let waiting_error = error.clone();
    let build_condition = options.clone();
    let build_condition_error = error.clone();
    let retry_store = Rc::clone(store);
    let rows_condition = options.clone();
    let build_rows = options.clone();
    let failed_view = error.clone();
    let (rows_store, tick) = (Rc::clone(store), tick.clone());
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
                        label(format!("The settings could not be read: {why}"))
                            .font_size(12.5)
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
                let find = |name: &str| list.iter().find(|option| option.name == name);
                let mut page = column();
                let mut other = settings_box();
                let mut has_other = false;
                for option in list.iter().filter(|option| is_unlisted_option(option)) {
                    has_other = true;
                    other = other.child(option_row(&rows_store, &build_rows, option, &tick));
                }
                for (title, names) in ENGINE_OPTION_GROUPS {
                    let mut rows = settings_box();
                    let mut found = false;
                    for (name, _) in names {
                        if let Some(option) = find(name) {
                            found = true;
                            rows = rows.child(option_row(&rows_store, &build_rows, option, &tick));
                        }
                    }
                    if found {
                        page = page.child(settings_group(title, rows));
                    }
                }
                if has_other {
                    page = page.child(settings_group("Other", other));
                }
                page.child(
                    note(
                        "These are saved in your own settings. A project that sets the same option still wins. Changes apply to sessions you start afterwards.",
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

/// The row of one engine option: segments or a list for a choice, a switch
/// for on or off, a stepper for a number, and the raw value for anything
/// else. It follows what `options` says about it, and an option the user set
/// has a button that goes back to the default.
fn option_row(
    store: &Rc<StoreCell>,
    options: &RwSignal<Vec<OptionRow>>,
    option: &OptionRow,
    tick: &RwSignal<u64>,
) -> Element<Panel> {
    let reported = {
        let (options, name) = (options.clone(), option.name.clone());
        move || {
            options.with(|options| {
                let option = options.iter().find(|option| option.name == name);
                option.cloned()
            })
        }
    };
    let set = {
        let (store, name) = (Rc::clone(store), option.name.clone());
        move |value| store.borrow_mut().set_engine_option(&name, value)
    };
    let source = reported.clone();
    let control = if option.name == SUBAGENT_MODEL {
        let in_effect = source.clone();
        let model = synced(
            option.value.clone(),
            move || source().map(|option| option.value),
            move |model| set(serde_json::Value::from(model)),
        );
        let (store, tick) = (Rc::clone(store), tick.clone());
        let models = move || {
            let _ = tick.get();
            let current = in_effect().map(|option| option.value);
            model_choices(&store.borrow(), current.as_deref())
        };
        search_control(&option.label, models, model).into_any()
    } else if !option.choices.is_empty() {
        let choices = option.choices.clone();
        let selected = synced(
            option.value.clone(),
            move || source().map(|option| option.value),
            move |choice| set(serde_json::Value::from(choice)),
        );
        if choices.len() > MAX_SEGMENTS {
            let labelled = move || {
                let choices = choices.iter();
                choices
                    .map(|choice| (choice.clone(), choice_label(choice)))
                    .collect()
            };
            select_control(&option.label, labelled, selected).into_any()
        } else {
            choice_segments(&choices, selected).into_any()
        }
    } else if let Ok(on) = option.value.parse::<bool>() {
        let value = synced(
            on,
            move || source()?.value.parse().ok(),
            move |on| set(serde_json::Value::from(on)),
        );
        toggle_switch(&option.label, value).into_any()
    } else if let Ok(number) = option.value.trim().parse::<f64>() {
        let name = option.name.clone();
        let value = synced(
            number,
            move || source()?.value.trim().parse().ok(),
            move |number| set(stepper_json(&name, number)),
        );
        let bound = |bound: Option<i64>, open: i64| bound.unwrap_or(open) as f64;
        let bounds = if stepper_is_fraction(&option.name) {
            (0.0, 1.0)
        } else {
            (bound(option.min, i64::MIN), bound(option.max, i64::MAX))
        };
        number_stepper(&option.name, value, bounds).into_any()
    } else {
        let shown = option.value.clone();
        label(move || source().map_or_else(|| shown.clone(), |option| option.value))
            .font_size(12.0)
            .text_color(KAGE_MUTED)
            .into_any()
    };
    let configured = move || reported().is_some_and(|option| option.configured);
    let (reset_store, name, label) = (Rc::clone(store), option.name.clone(), option.label.clone());
    let set_by_user = move || {
        let (store, name) = (Rc::clone(&reset_store), name.clone());
        row()
            .align_items(Align::Center)
            .gap(Size {
                width: 2.0,
                height: 0.0,
            })
            .child(small_badge("Set in config", Tone::plain()))
            .child(
                icon_button(
                    include_str!("../../assets/icons/undo-2.svg"),
                    format!("Reset {label}"),
                    move || {
                        let mut store = store.borrow_mut();
                        store.set_engine_option(&name, serde_json::Value::Null);
                    },
                )
                .tooltip(|| super::transcript::action_tip("Back to the default")),
            )
    };
    preference_row_badged(
        &option.label,
        show(configured, set_by_user),
        &option.doc,
        control,
    )
}

/// What [`SUBAGENT_MODEL`] offers: the model of the session, then every
/// model the engine can run, and the `current` one when it is none of them.
fn model_choices(store: &crate::store::Store, current: Option<&str>) -> Vec<(String, String)> {
    let mut choices = vec![("inherit".to_owned(), choice_label("inherit"))];
    for provider in store.models().unwrap_or_default() {
        choices.extend(provider.models.iter().map(|model| {
            let label = format!("{} \u{b7} {}", model.name, provider.name);
            (model.id.clone(), label)
        }));
    }
    if let Some(current) = current
        && !choices.iter().any(|(model, _)| model == current)
    {
        choices.push((current.to_owned(), current.to_owned()));
    }
    choices
}

/// A segmented choice on the soft fill, the chosen segment raised. Pressing
/// a segment writes its choice into `selected`.
fn choice_segments(choices: &[String], selected: RwSignal<String>) -> Element<Panel> {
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
    for choice in choices {
        let name = choice_label(choice);
        let picked = selected.clone();
        let is_on = {
            let (picked, choice) = (picked.clone(), choice.clone());
            move || picked.with(|picked| *picked == choice)
        };
        let choice = choice.clone();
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
                .activate_on_keys()
                .cursor(Cursor::Pointer)
                .on_press(move || picked.set(choice.clone()))
                .child(
                    label(name)
                        .font_size(12.0)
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
    let start = stepper_display(&name, value.get());
    let text = RwSignal::new(start.clone());
    // What the field was given last, so only other text counts as typed.
    let given = Rc::new(RefCell::new(start));
    let give = {
        let (text, given) = (text.clone(), Rc::clone(&given));
        move |shown: String| {
            given.replace(shown.clone());
            text.set(shown);
        }
    };
    let editing = Rc::new(Cell::new(false));
    let _follow = RenderEffect::new({
        let (name, value) = (Rc::clone(&name), value.clone());
        let (give, editing) = (give.clone(), Rc::clone(&editing));
        move || {
            let now = value.get();
            if !editing.get() {
                give(stepper_display(&name, now));
            }
        }
    });
    let commit_typed = Rc::new({
        let name = Rc::clone(&name);
        let text = text.clone();
        let value = value.clone();
        let give = give.clone();
        move || {
            let (now, typed) = (value.get(), text.get());
            let untouched = typed == *given.borrow();
            if !untouched && let Some(number) = stepper_parse(&name, &typed) {
                let next = number.clamp(bounds.0, bounds.1);
                if now != next {
                    value.set(next);
                }
            }
            give(stepper_display(&name, value.get()));
        }
    });
    let step_to: Rc<dyn Fn(f64)> = Rc::new({
        let name = Rc::clone(&name);
        let give = give.clone();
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
            give(stepper_display(&name, value.get()));
        }
    });
    let field = {
        let name = Rc::clone(&name);
        let commit_typed = Rc::clone(&commit_typed);
        let (key_name, give) = (Rc::clone(&name), give.clone());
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
                        give(stepper_display(&key_name, key_value.get()));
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
            let value = value.clone();
            let commit_typed = Rc::clone(&commit_typed);
            move |inside| {
                editing.set(inside);
                if inside {
                    give(stepper_edit_text(&name, value.get()));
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
        .class(FOCUS_INSIDE)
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

/// A button that puts `question` in its place when it is pressed, with a
/// button called `yes` that runs `action` and one that goes back.
fn ask_first(
    button: &'static str,
    question: &'static str,
    yes: &'static str,
    action: impl Fn() + 'static,
) -> Element<Panel> {
    let asking = RwSignal::new(false);
    let (closed, opened, ask) = (asking.clone(), asking.clone(), asking.clone());
    let action: Rc<dyn Fn()> = Rc::new(action);
    column()
        .width(pct(100.0))
        .child(show(
            move || !closed.get(),
            move || {
                let ask = ask.clone();
                row().child(form_button(button, Press::Danger, move || ask.set(true)))
            },
        ))
        .child(show(
            move || opened.get(),
            move || question_with(question, yes, &asking, &action),
        ))
}

/// The `buttons` of a form and, where its entry can be deleted, a Delete
/// button. It asks `question` first, which takes the place of them all. A
/// button called `yes` then runs `action`.
fn with_delete(
    buttons: Element<Panel>,
    can_delete: impl Fn() -> bool + 'static,
    (question, yes): (&'static str, &'static str),
    action: impl Fn() + 'static,
) -> Element<Panel> {
    let asking = RwSignal::new(false);
    let (ask, asked, hides) = (asking.clone(), asking.clone(), asking.clone());
    let buttons = buttons.child(show(can_delete, move || {
        let ask = ask.clone();
        form_button("Delete", Press::Danger, move || ask.set(true))
    }));
    let action: Rc<dyn Fn()> = Rc::new(action);
    column()
        .width(pct(100.0))
        .child(buttons.hidden(move || hides.get()))
        .child(show(
            move || asked.get(),
            move || question_with(question, yes, &asking, &action),
        ))
}

/// A `question` with a button called `yes` that runs `action` and one that
/// goes back. Both end `asking`.
fn question_with(
    question: &'static str,
    yes: &'static str,
    asking: &RwSignal<bool>,
    action: &Rc<dyn Fn()>,
) -> Element<Panel> {
    let (action, done, back) = (Rc::clone(action), asking.clone(), asking.clone());
    column()
        .width(pct(100.0))
        .gap(Size {
            width: 0.0,
            height: 8.0,
        })
        .child(label(question).font_size(12.0).text_color(KAGE_INK))
        .child(
            row()
                .gap(Size {
                    width: 8.0,
                    height: 0.0,
                })
                .child(form_button(yes, Press::Danger, move || {
                    done.set(false);
                    action();
                }))
                .child(form_button("Cancel", Press::Plain, move || back.set(false))),
        )
}

/// A monospace value, as paths, keys and numbers read.
pub(super) fn mono_text(text: impl Into<Value<String>>, size: f32) -> Element<Label> {
    label(text)
        .font_size(size)
        .font_family(FontFamily::Monospace)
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
    test: RwSignal<Option<u64>>,
    save: SaveLine,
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
    acp_save: SaveLine,
    acp_command: RwSignal<String>,
    acp_args: RwSignal<String>,
    /// The text of `acp_args` the form opened with.
    acp_args_opened: RwSignal<String>,
    acp_env: RwSignal<String>,
}

impl ProviderPanel {
    fn new(
        store: Rc<StoreCell>,
        providers: RwSignal<Vec<ProviderRow>>,
        logos: RwSignal<HashMap<String, ProviderLogo>>,
    ) -> Self {
        let save = || {
            let providers = providers.clone();
            SaveLine::new(&store, move || providers.with(|_| ()))
        };
        Self {
            save: save(),
            acp_save: save(),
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
            test: RwSignal::new(None),
            choosing: RwSignal::new(false),
            fresh: RwSignal::new(false),
            start: RwSignal::new(serde_json::Map::new()),
            directory: directory::Picker::new(),
            acp_open: RwSignal::new(None),
            acp_name: RwSignal::new(String::new()),
            acp_command: RwSignal::new(String::new()),
            acp_args: RwSignal::new(String::new()),
            acp_args_opened: RwSignal::new(String::new()),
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
                Some("auth") => "paste",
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
        self.test.set(None);
        self.save.clear();
        self.editing.set(true);
    }

    /// Opens the form on a custom provider the config does not hold yet,
    /// named `id` and filled from `entry`, the `providers.custom.<id>`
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
        self.test.set(None);
        self.save.clear();
        self.choosing.set(false);
        self.editing.set(true);
    }

    /// The external agents of the config snapshot, after the bridge's list
    /// refreshes.
    fn agents(&self) -> std::collections::BTreeMap<String, super::settings_data::AcpAgent> {
        self.providers.with(|_| ());
        self.snapshot().acp.agents
    }

    /// Opens the ACP agent form on agent `name`, a new one when empty,
    /// filled with its command, arguments and environment lines.
    fn open_agent(&self, name: &str) {
        let agent = self.snapshot().acp.agents.remove(name).unwrap_or_default();
        let env = agent
            .env
            .iter()
            .map(|(key, value)| format!("{key}={value}"));
        let args = agent.args.join("\n");
        self.acp_name.set(String::new());
        self.acp_env.set(env.collect::<Vec<_>>().join("\n"));
        self.acp_command.set(agent.command);
        self.acp_args_opened.set(args.clone());
        self.acp_args.set(args);
        self.acp_save.clear();
        self.choosing.set(false);
        self.acp_open.set(Some(name.to_owned()));
    }

    /// The model lines a successful connection test found that the form does
    /// not have yet, for a custom provider to add instead of typing them.
    fn found_models(&self) -> Vec<String> {
        self.providers.with(|_| ());
        let listed = self.models.get();
        let listed: Vec<&str> = listed.lines().map(line_id).collect();
        let Some(request) = self.test.get() else {
            return Vec::new();
        };
        let store = self.store.borrow();
        store
            .test_result(request)
            .filter(|result| result.ok)
            .into_iter()
            .flat_map(|result| &result.models)
            .filter(|model| !listed.contains(&model.id.as_str()))
            .map(|model| model_line(&model.id, model.name.as_deref(), model.context))
            .collect()
    }

    /// The field of the API key, with what kage uses now and the button that
    /// takes back what is saved for this provider.
    fn key_row(&self) -> Element<Panel> {
        let hint = self.clone();
        let (said, line) = (self.clone(), self.clone());
        settings_row(
            "API key",
            "kage keeps it apart from your settings, in kage.auth.stav.",
            column()
                .width(pct(100.0))
                .child(framed(
                    text_input(self.key.clone())
                        .password(true)
                        .placeholder(move || {
                            if hint.own_key().is_some_and(|saved| !saved.login) {
                                "A key is saved. Paste another to replace it.".to_owned()
                            } else {
                                "Paste the key".to_owned()
                            }
                        }),
                ))
                .child(show(
                    move || said.key_note().is_some(),
                    move || {
                        let line = line.clone();
                        label(move || line.key_note().unwrap_or_default())
                            .width(pct(100.0))
                            .margin_edges(BELOW_FIELD)
                            .font_size(12.0)
                            .text_color(KAGE_MUTED)
                    },
                ))
                .child(self.forget_button(
                    false,
                    "Remove saved key",
                    "kage forgets this key. You can paste it again later.",
                    "Remove key",
                ))
                .child(self.forget_button(
                    true,
                    "Sign out",
                    "kage forgets this login. To sign in again, run kage auth login where kage runs.",
                    "Forget login",
                )),
        )
    }

    /// The button that makes kage forget what is saved for this provider,
    /// shown while that is a `login`, or else while it is a key.
    fn forget_button(
        &self,
        login: bool,
        button: &'static str,
        question: &'static str,
        yes: &'static str,
    ) -> Element<Slot> {
        let (shown, this) = (self.clone(), self.clone());
        show(
            move || shown.own_key().is_some_and(|saved| saved.login == login),
            move || {
                let this = this.clone();
                ask_first(button, question, yes, move || {
                    this.store.borrow_mut().save_key(&this.id.get(), None);
                })
                .margin_edges(BELOW_FIELD)
            },
        )
    }

    /// Where the provider finds its key, as the engine last said.
    fn key_state(&self) -> Option<super::settings_data::KeyState> {
        self.providers.with(|_| ());
        self.snapshot().key_state(&self.id.get()).cloned()
    }

    /// What is saved for this provider itself, and not for another one it
    /// shares a key with.
    fn own_key(&self) -> Option<super::settings_data::SavedKey> {
        let saved = self.key_state()?.saved?;
        (saved.provider == self.id.get()).then_some(saved)
    }

    /// What kage uses now in place of a key saved for this provider.
    fn key_note(&self) -> Option<String> {
        let key = self.key_state()?;
        if key.source == "env" && self.key_env.get().is_empty() {
            return Some(format!(
                "{} is set where kage runs. kage uses that, and not a key saved here.",
                key.env
            ));
        }
        let saved = key.saved?;
        if saved.login {
            return Some("Signed in. A key saved here replaces the login.".to_owned());
        }
        (saved.provider != self.id.get()).then(|| {
            let name = self.snapshot().provider_name(&saved.provider);
            format!("kage uses the key saved for {name} until one is saved here.")
        })
    }

    /// Why the key that was just saved is not the one kage uses, if so.
    fn unused_key(&self) -> Option<String> {
        self.typed_key()?;
        let key = self.key_state().filter(|key| key.source == "env")?;
        Some(format!(
            "The key is saved, but kage uses {}, which is set where kage runs.",
            key.env
        ))
    }

    /// Whether Delete has something to remove: what the settings say about
    /// the provider, or its saved key. A login ends with Sign out.
    fn can_delete(&self) -> bool {
        self.providers.with(|_| ());
        let path = super::settings_data::provider_path(&self.id.get(), self.registered.get());
        let path: Vec<&str> = path.iter().map(String::as_str).collect();
        saved_entry(self.store.borrow().config(), &path).is_some()
            || self.own_key().is_some_and(|saved| !saved.login)
    }

    /// The key typed in the form, when it is where the key comes from.
    fn typed_key(&self) -> Option<String> {
        let key = self.key.get().trim().to_owned();
        (self.key_from.get() == "paste" && !key.is_empty()).then_some(key)
    }

    fn test_connection(&self) {
        let headers = match headers(&self.headers.get()) {
            Ok(headers) => headers,
            Err(why) => {
                self.save.refuse(why);
                return;
            }
        };
        let api_key_env = match self.key_from.get().as_str() {
            "none" => Some(String::new()),
            "env" => Some(self.key_env.get()).filter(|env| !env.is_empty()),
            _ => None,
        };
        let request = self
            .store
            .borrow_mut()
            .config_test(kage_client::wire::ProviderProbe {
                id: self.id.get(),
                kind: Some(self.kind.get()),
                base_url: Some(self.url.get()).filter(|url| !url.is_empty()),
                api_key_env,
                api_key: self.typed_key(),
                models_url: None,
                headers,
            });
        self.test.set(Some(request));
    }

    /// Puts what the form shows into `entry`.
    fn fill(&self, entry: &mut super::settings_data::Entry) -> Result<(), String> {
        let registered = self.registered.get();
        let url = self.url.get().trim().to_owned();
        if !(is_http_url(&url) || (registered && url.is_empty())) {
            return Err(URL_WRONG.to_owned());
        }
        put(entry, "base_url", unless_empty(url));
        let keyless = entry.get("api_key_env") == Some(&serde_json::json!(""));
        match self.key_from.get().as_str() {
            "none" => put(entry, "api_key_env", Some(serde_json::json!(""))),
            "env" => put(entry, "api_key_env", unless_empty(self.key_env.get())),
            _ if self.typed_key().is_some() || keyless => put(entry, "api_key_env", None),
            _ => {}
        }
        put(
            entry,
            "headers",
            unless_empty(headers(&self.headers.get())?),
        );
        if registered {
            return Ok(());
        }
        put(entry, "kind", Some(serde_json::json!(self.kind.get())));
        let known = entry
            .get("models")
            .and_then(serde_json::Value::as_array)
            .map_or(&[][..], Vec::as_slice);
        let models = super::settings_data::model_entries(&self.models.get(), known)?;
        if models.is_empty() && !entry.contains_key("models_url") {
            return Err(
                "Add at least one model. Test connection finds the ones it serves.".to_owned(),
            );
        }
        put(entry, "models", Some(serde_json::json!(models)));
        Ok(())
    }

    /// Saves what the form holds, or says why it cannot.
    fn save_form(&self) {
        let id = self.id.get();
        let registered = self.registered.get();
        if !registered
            && (id.is_empty()
                || !id
                    .chars()
                    .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-'))
        {
            self.save
                .refuse("Name the provider with lowercase letters, digits or dashes.");
            return;
        }
        let path = super::settings_data::provider_path(&id, registered);
        let path: Vec<&str> = path.iter().map(String::as_str).collect();
        let saved = saved_entry(self.store.borrow().config(), &path);
        let fresh = self.fresh.get();
        if fresh && !registered && saved.is_some() {
            self.save.refuse(format!(
                "A provider named {id} already exists. Pick another name, or edit that one."
            ));
            return;
        }
        let key = self.typed_key();
        let has_saved = self.key_state().is_some_and(|key| key.saved.is_some());
        if self.key_from.get() == "paste" && key.is_none() && !has_saved {
            self.save
                .refuse("Paste the API key, or pick another key source.");
            return;
        }
        let mut entry = if fresh {
            self.start.get()
        } else {
            saved.unwrap_or_default()
        };
        if let Err(why) = self.fill(&mut entry) {
            self.save.refuse(why);
            return;
        }
        super::settings_data::drop_snapshot_defaults(&mut entry);
        let value = (!entry.is_empty()).then_some(serde_json::Value::Object(entry));
        let mut store = self.store.borrow_mut();
        let request = match key {
            Some(key) => store.provider_submit(&path, value, &id, Some(key)),
            None => store.config_submit(&path, value),
        };
        drop(store);
        self.save.sent(request);
    }

    fn delete(&self) {
        let id = self.id.get();
        let path = super::settings_data::provider_path(&id, self.registered.get());
        let path: Vec<&str> = path.iter().map(String::as_str).collect();
        let has_key = self.own_key().is_some_and(|saved| !saved.login);
        let mut store = self.store.borrow_mut();
        let request = if has_key {
            store.provider_submit(&path, None, &id, None)
        } else {
            store.config_submit(&path, None)
        };
        drop(store);
        self.save.sent(request);
    }

    fn view(&self) -> AnyElement {
        let saved = self.clone();
        self.save
            .close_when_saved(move || match saved.unused_key() {
                Some(why) => saved.save.refuse(why),
                None => saved.editing.set(false),
            });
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
                            .child(note("The providers kage knows are ready once they have a key. What you change about them is saved on top of what kage knows, and a provider of your own is saved whole. Keys stay with the engine."))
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
                                .gap(Size {
                                    width: 0.0,
                                    height: 6.0,
                                })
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
            .wrap(true)
            .width(pct(100.0))
            .padding_xy(Size {
                width: 16.0,
                height: 10.0,
            })
            .gap(Size {
                width: 12.0,
                height: 6.0,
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
            .class(FOCUS_INSIDE)
            .activate_on_keys()
            .accessible_label(label_text.clone())
            .cursor(Cursor::Pointer)
            .on_press(move || this.open(entry.clone()))
            .child(tile)
            .child(
                column()
                    .grow(1.0)
                    .basis(px(100.0))
                    .min_width(px(0.0))
                    .child(
                        name_line(
                            label(label_text)
                                .font_size(13.0)
                                .max_lines(Some(1))
                                .text_color(KAGE_INK),
                        )
                        .child(show(move || has_protocol, {
                            let protocol = protocol.clone();
                            move || small_badge(protocol.clone(), Tone::plain())
                        }))
                        .child(show(
                            move || custom,
                            || small_badge("Custom", Tone::plain()),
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
                    .child(label("Add key").font_size(12.0).text_color(KAGE_MUTED))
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
                saved: key.saved.clone(),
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
                        move || agent.open_agent(""),
                    )),
            )
            .into_any()
    }

    fn form(&self) -> AnyElement {
        let edited = self.clone();
        self.save.clear_on_edit(move || {
            [
                &edited.id,
                &edited.kind,
                &edited.url,
                &edited.key_from,
                &edited.key_env,
                &edited.key,
                &edited.headers,
                &edited.models,
            ]
            .map(RwSignal::get)
            .join("\0")
        });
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
                .font_size(11.5)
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
        let key_from = self.key_from.clone();
        let (title_this, deletable) = (self.clone(), self.clone());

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
                        .font_size(13.0)
                        .font_weight(600)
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
                                "Its models show as name/model.",
                                framed(text_input(id.clone()).placeholder("provider-name")),
                            )
                        }
                    }))
                    .child(show(move || !registered, {
                        let kind = self.kind.clone();
                        move || {
                            settings_row(
                                "API protocol",
                                "How the endpoint speaks.",
                                segments(
                                    &[
                                        ("openai", "OpenAI"),
                                        ("anthropic", "Anthropic"),
                                        ("gemini", "Gemini"),
                                    ],
                                    kind.clone(),
                                ),
                            )
                        }
                    }))
                    .child(settings_row(
                        "Base URL",
                        "The endpoint root.",
                        framed(text_input(self.url.clone()).placeholder("https://")),
                    ))
                    .child(settings_row(
                        "Key source",
                        "An environment variable, a key typed once, or none.",
                        segments(
                            &[
                                ("env", "Variable"),
                                ("paste", "Typed Key"),
                                ("none", "No Key"),
                            ],
                            key_from,
                        ),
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
                            let this = this.clone();
                            move || this.key_row()
                        },
                    ))
                    .child(settings_row(
                        "Headers",
                        "One Name: value per line.",
                        framed(
                            text_area(self.headers.clone())
                                .placeholder("Name: value")
                                .min_lines(2),
                        ),
                    ))
                    .child(show(move || !registered, {
                        let models = self.models.clone();
                        move || {
                            settings_row(
                                "Models",
                                "One per line: id | name | context.",
                                framed(
                                    text_area(models.clone())
                                        .placeholder("id | name | context")
                                        .min_lines(2),
                                ),
                            )
                        }
                    })),
            )
            .child(show(
                {
                    let request = self.test.clone();
                    move || request.get().is_some()
                },
                test,
            ))
            .child(self.save.view())
            .child(show(
                {
                    let this = this.clone();
                    move || !registered && !this.found_models().is_empty()
                },
                {
                    let this = this.clone();
                    move || {
                        let found = this.found_models().len();
                        let fill = this.clone();
                        row().child(form_button(
                            if found == 1 {
                                "Add the 1 model it serves".to_owned()
                            } else {
                                format!("Add the {found} models it serves")
                            },
                            Press::Plain,
                            move || {
                                let mut lines = fill.models.get().trim_end().to_owned();
                                for line in fill.found_models() {
                                    if !lines.is_empty() {
                                        lines.push('\n');
                                    }
                                    lines.push_str(&line);
                                }
                                fill.models.set(lines);
                            },
                        ))
                    }
                },
            ))
            .child(with_delete(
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
                    .child(form_button("Save", Press::Primary, do_save.clone())),
                move || !new && deletable.can_delete(),
                (
                    "Delete what is saved for this provider? A key you typed for it goes too.",
                    "Delete Provider",
                ),
                do_delete,
            ))
            .into_any()
    }

    fn acp_section(&self) -> AnyElement {
        let (listed, this) = (self.clone(), self.clone());
        let key = move || format!("{:?}", listed.agents());
        rebuild_on(key, move || {
            let agents = this.snapshot().acp.agents;
            if agents.is_empty() {
                return panel().into_any();
            }
            column()
                .width(pct(100.0))
                .gap(Size {
                    width: 0.0,
                    height: 6.0,
                })
                .child(subgroup(format!("ACP agents \u{b7} {}", agents.len())))
                .child(this.acp_rows(agents))
                .child(panel().height(px(6.0)))
                .into_any()
        })
        .into_any()
    }

    fn acp_rows(
        &self,
        agents: std::collections::BTreeMap<String, super::settings_data::AcpAgent>,
    ) -> AnyElement {
        let this = self.clone();
        let mut rows = settings_box();
        for (name, agent) in agents {
            let line = std::iter::once(agent.command)
                .chain(agent.args)
                .collect::<Vec<_>>()
                .join(" ");
            let opener = this.clone();
            let id = name.clone();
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
                    .class(FOCUS_INSIDE)
                    .activate_on_keys()
                    .accessible_label(format!("acp:{name}"))
                    .cursor(Cursor::Pointer)
                    .on_press(move || opener.open_agent(&id))
                    .child(tile)
                    .child(
                        column()
                            .grow(1.0)
                            .min_width(px(0.0))
                            .child(
                                name_line(
                                    label(format!("acp:{name}"))
                                        .font_size(13.0)
                                        .max_lines(Some(1))
                                        .text_color(KAGE_INK),
                                )
                                .child(small_badge("ACP", Tone::plain())),
                            )
                            .child(
                                label(line)
                                    .font_size(12.0)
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
        if !is_plain_name(&name) {
            self.acp_save
                .refuse("Name the agent with letters, digits, dashes or underscores.".to_owned());
            return;
        }
        if self.acp_open.get().is_some_and(|open| open.is_empty())
            && self.snapshot().acp.agents.contains_key(&name)
        {
            self.acp_save.refuse(format!(
                "An agent named {name} already exists. Pick another name, or edit that one."
            ));
            return;
        }
        let command = self.acp_command.get().trim().to_owned();
        if command.is_empty() {
            self.acp_save
                .refuse("Set the command that starts the agent.".to_owned());
            return;
        }
        let path = ["acp", "agents", &name];
        let mut entry = saved_entry(self.store.borrow().config(), &path).unwrap_or_default();
        put(&mut entry, "command", Some(serde_json::json!(command)));
        let env = match variables(&self.acp_env.get()) {
            Ok(env) => env,
            Err(why) => {
                self.acp_save.refuse(why);
                return;
            }
        };
        put_args(
            &mut entry,
            &self.acp_args.get(),
            &self.acp_args_opened.get(),
        );
        put(&mut entry, "env", unless_empty(env));
        let request = self
            .store
            .borrow_mut()
            .config_submit(&path, Some(serde_json::Value::Object(entry)));
        self.acp_save.sent(request);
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
        let open = self.acp_open.clone();
        self.acp_save.close_when_saved(move || open.set(None));
        let edited = self.clone();
        self.acp_save.clear_on_edit(move || {
            [
                &edited.acp_name,
                &edited.acp_command,
                &edited.acp_args,
                &edited.acp_env,
            ]
            .map(RwSignal::get)
            .join("\0")
        });
        let name = self.acp_open.get().unwrap_or_default();
        let adding = name.is_empty();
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
                        .font_size(13.0)
                        .font_weight(600)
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
                                framed(text_input(name.clone()).placeholder("agent-name")),
                            )
                        }
                    }))
                    .child(settings_row(
                        "Command",
                        "The executable.",
                        framed(text_input(self.acp_command.clone()).placeholder("command")),
                    ))
                    .child(settings_row(
                        "Arguments",
                        "One argument per line.",
                        framed(text_area(self.acp_args.clone()).min_lines(2)),
                    ))
                    .child(settings_row(
                        "Environment",
                        "One KEY=value per line.",
                        framed(
                            text_area(self.acp_env.clone())
                                .placeholder("KEY=value")
                                .min_lines(2),
                        ),
                    )),
            )
            .child(self.acp_save.view())
            .child(with_delete(
                row()
                    .gap(Size {
                        width: 8.0,
                        height: 0.0,
                    })
                    .child(form_button("Save", Press::Primary, move || {
                        save.save_agent()
                    })),
                move || !adding,
                ("Delete this agent?", "Delete Agent"),
                move || {
                    let agent = delete.acp_open.get().unwrap_or_default();
                    let request = delete
                        .store
                        .borrow_mut()
                        .config_submit(&["acp", "agents", &agent], None);
                    delete.acp_save.sent(request);
                },
            ))
            .into_any()
    }
}

/// A one-of-N segmented control over `values`, each with its label: the
/// picked value sits on a raised chip, and pressing another writes it into
/// `selected`.
fn segments(values: &[(&'static str, &'static str)], selected: RwSignal<String>) -> Element<Panel> {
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
    for &(value, text) in values {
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
                .accessible_label(text)
                .accessible_selected(is_on)
                .activate_on_keys()
                .cursor(Cursor::Pointer)
                .on_press(move || picked.set(value.to_owned()))
                .child(label(text).font_size(12.0).text_color(move || {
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
        .activate_on_keys()
        .cursor(Cursor::Pointer)
        .on_press(on_press);
    if let Some(lead) = lead {
        chip = chip.child(lead);
    }
    chip.child(
        label(text)
            .font_size(13.0)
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
    let handle = McpPanel::new(store, servers);
    let (listed, editing) = (handle.opened.clone(), handle.opened.clone());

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
        move || listed.get().is_none() && ready.get(),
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
                        add.open("");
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
                    "Servers start with the session. The values of headers and variables stay with the engine, and only their names show here."
                }))
            }
        },
    ));
    content = content.child(show(move || editing.get().is_some(), move || handle.form()));
    content.into_any()
}

/// What the badge of a server says, how it reads, and the color of its dot.
/// A server that is turned off says so, whatever a session that opened
/// before reports.
fn mcp_status(server: &McpRow) -> (&'static str, Tone, ColorToken) {
    use kage_client::wire::McpServerStatus;
    if server.disabled {
        return ("Disabled", Tone::faint(), KAGE_FAINT);
    }
    match &server.status {
        Some(McpServerStatus::Connected) => ("Connected", Tone::ok(), KAGE_OK),
        Some(McpServerStatus::Starting) => ("Starting", Tone::warn(), KAGE_WARN),
        Some(McpServerStatus::NeedsAuth) => ("Needs Login", Tone::warn(), KAGE_WARN),
        Some(McpServerStatus::Failed { .. }) => ("Failed", Tone::danger(), KAGE_DANGER),
        Some(McpServerStatus::Unknown) | None => ("No Status Yet", Tone::faint(), KAGE_FAINT),
    }
}

/// One server row: its status dot, its mono name with transport and status
/// badges, and the command or URL it starts with. A press opens its form.
fn server_row(handle: &McpPanel, server: McpRow) -> Element<Panel> {
    let (status, tone, dot) = mcp_status(&server);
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
        .class(FOCUS_INSIDE)
        .activate_on_keys()
        .role(Role::Button)
        .accessible_label(name.clone())
        .cursor(Cursor::Pointer)
        .on_press(move || open.open(&name))
        .child(tile)
        .child(
            column()
                .grow(1.0)
                .min_width(px(0.0))
                .child(
                    name_line(
                        mono_text(row_name, 12.0)
                            .text_color(KAGE_INK)
                            .max_lines(Some(1)),
                    )
                    .child(small_badge(server.transport, Tone::plain()))
                    .child(small_badge(status.to_owned(), tone)),
                )
                .child(
                    label(server.target)
                        .font_size(12.0)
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
    /// The server whose form shows, empty for a new one.
    opened: RwSignal<Option<String>>,
    /// The name a new server is saved under.
    name: RwSignal<String>,
    transport: RwSignal<String>,
    command: RwSignal<String>,
    args: RwSignal<String>,
    /// The text of `args` the form opened with.
    args_opened: RwSignal<String>,
    url: RwSignal<String>,
    env: RwSignal<String>,
    headers: RwSignal<String>,
    disabled: RwSignal<bool>,
    save: SaveLine,
}

impl McpPanel {
    /// `servers` is the list on the page. It changes when the engine answers.
    fn new(store: &Rc<StoreCell>, servers: &RwSignal<Vec<McpRow>>) -> Self {
        let text = || RwSignal::new(String::new());
        let servers = servers.clone();
        Self {
            store: Rc::clone(store),
            opened: RwSignal::new(None),
            name: text(),
            transport: text(),
            command: text(),
            args: text(),
            args_opened: text(),
            url: text(),
            env: text(),
            headers: text(),
            disabled: RwSignal::new(false),
            save: SaveLine::new(store, move || servers.with(|_| ())),
        }
    }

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

    /// Opens the user's own entry of server `id`, or a blank one for a new
    /// server.
    fn open(&self, id: &str) {
        let own = own_server(self.store.borrow().config(), id)
            .and_then(|own| serde_json::from_value(serde_json::Value::Object(own)).ok());
        let http = own
            .as_ref()
            .or(snapshot_of(&self.store).mcp.servers.get(id))
            .is_some_and(|server: &super::settings_data::McpServer| server.url.is_some());
        let entry = own.unwrap_or_default();
        self.name.set(String::new());
        self.transport.set(if http {
            "http".to_owned()
        } else {
            "stdio".to_owned()
        });
        self.command.set(entry.command.clone().unwrap_or_default());
        let args = entry.args.join("\n");
        self.args_opened.set(args.clone());
        self.args.set(args);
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
        self.save.clear();
        self.opened.set(Some(id.to_owned()));
    }

    /// Saves what the form holds, or says why it cannot.
    fn save_form(&self) {
        let opened = self.opened.get().unwrap_or_default();
        let new = opened.is_empty();
        let name = if new {
            self.name.get().trim().to_owned()
        } else {
            opened
        };
        if new && !is_plain_name(&name) {
            self.save
                .refuse("Name the server with letters, digits, dashes or underscores.");
            return;
        }
        let path = ["mcp", "servers", &name];
        if new && saved_entry(self.store.borrow().config(), &path).is_some() {
            self.save.refuse(format!(
                "A server named {name} already exists. Pick another name, or edit that one."
            ));
            return;
        }
        let own = own_server(self.store.borrow().config(), &name);
        let mut entry = own.unwrap_or_default();
        if let Err(why) = self.fill(&mut entry) {
            self.save.refuse(why);
            return;
        }
        let request = self
            .store
            .borrow_mut()
            .config_submit(&path, Some(serde_json::Value::Object(entry)));
        self.save.sent(request);
    }

    /// Puts what the form shows into `entry`. A transport takes only its own
    /// settings.
    fn fill(&self, entry: &mut super::settings_data::Entry) -> Result<(), String> {
        for name in ["command", "env", "url", "headers"] {
            entry.remove(name);
        }
        if self.transport.get() == "http" {
            let url = self.url.get().trim().to_owned();
            if !is_http_url(&url) {
                return Err(URL_WRONG.to_owned());
            }
            put(entry, "args", None);
            put(entry, "url", unless_empty(url));
            put(
                entry,
                "headers",
                unless_empty(headers(&self.headers.get())?),
            );
        } else {
            let command = self.command.get().trim().to_owned();
            if command.is_empty() {
                return Err("Set the command that starts the server.".to_owned());
            }
            put(entry, "command", unless_empty(command));
            put_args(entry, &self.args.get(), &self.args_opened.get());
            put(entry, "env", unless_empty(variables(&self.env.get())?));
        }
        let disabled = self.disabled.get().then(|| serde_json::json!(true));
        put(entry, "disabled", disabled);
        Ok(())
    }

    /// Deletes the server whose form shows.
    fn delete(&self) {
        let name = self.opened.get().unwrap_or_default();
        let request = self
            .store
            .borrow_mut()
            .config_submit(&["mcp", "servers", &name], None);
        self.save.sent(request);
    }

    fn form(&self) -> AnyElement {
        let opened = self.opened.clone();
        self.save.close_when_saved(move || opened.set(None));
        let edited = self.clone();
        self.save.clear_on_edit(move || {
            [
                &edited.name,
                &edited.transport,
                &edited.command,
                &edited.args,
                &edited.url,
                &edited.env,
                &edited.headers,
            ]
            .map(RwSignal::get)
            .join("\0")
        });
        let name = self.opened.get().unwrap_or_default();
        let new = name.is_empty();
        let own = own_server(self.store.borrow().config(), &name).is_some();
        let of_project = snapshot_of(&self.store).project_note(&name);
        let show_transport = self.transport.clone();
        let (save, delete, back) = (self.clone(), self.clone(), self.opened.clone());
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
                        label(if new {
                            "New MCP server".to_owned()
                        } else {
                            format!("MCP server {name}")
                        })
                        .font_size(13.0)
                        .font_weight(600)
                        .text_color(KAGE_INK_STRONG),
                    )
                    .child(spacer().grow(1.0))
                    .child(form_button("Back", Press::Plain, move || back.set(None))),
            )
            .child(match of_project {
                _ if new => self.presets().into_any(),
                Some(text) => label(text)
                    .width(pct(100.0))
                    .font_size(12.0)
                    .text_color(KAGE_WARN)
                    .into_any(),
                None => panel().into_any(),
            })
            .child(
                settings_box()
                    .child(show(move || new, {
                        let name = self.name.clone();
                        move || {
                            settings_row(
                                "Name",
                                "The model sees its tools as name__tool.",
                                framed(text_input(name.clone()).placeholder("server-name")),
                            )
                        }
                    }))
                    .child(settings_row(
                        "Transport",
                        "How the client reaches the server.",
                        segments(
                            &[("stdio", "Command"), ("http", "HTTP")],
                            self.transport.clone(),
                        ),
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
                                        "Arguments",
                                        "One argument per line.",
                                        framed(text_area(args.clone()).min_lines(2)),
                                    ))
                                    .child(settings_row(
                                        "Environment",
                                        "One KEY=value per line.",
                                        framed(
                                            text_area(env.clone())
                                                .placeholder("KEY=value")
                                                .min_lines(2),
                                        ),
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
                                        framed(
                                            text_area(headers.clone())
                                                .placeholder("Name: value")
                                                .min_lines(2),
                                        ),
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
            .child(self.save.view())
            .child(with_delete(
                row()
                    .gap(Size {
                        width: 8.0,
                        height: 0.0,
                    })
                    .child(form_button("Save", Press::Primary, move || {
                        save.save_form();
                    })),
                move || own,
                ("Delete this server?", "Delete Server"),
                move || delete.delete(),
            ))
            .into_any()
    }
}

/// Permissions: the session's mode cards, the mode new sessions start in and
/// the rules in the config snapshot, edited in place.
///
/// The rules for commands, files and sites come first, each with one action.
/// A tool rule's default is one of three chips, each pattern is a chip that
/// removes itself when pressed, a `+ Pattern` chip opens a field that adds one,
/// and the whole rule can be removed. Every write goes through `_kage/config/set`.
fn permissions(
    store: &Rc<StoreCell>,
    mode: &RwSignal<Option<String>>,
    rules: &RwSignal<Vec<ToolRuleRow>>,
    tick: &RwSignal<u64>,
) -> AnyElement {
    let mut content = column().gap(Size {
        width: 0.0,
        height: 8.0,
    });
    if let Some(option) = options_for(store, "mode") {
        let title = if store.borrow().active_session().is_some() {
            "This session"
        } else {
            "Next session"
        };
        let (store, mode) = (Rc::clone(store), mode.clone());
        let selected = synced(
            mode.get().unwrap_or_default(),
            move || mode.get(),
            move |mode| {
                store.borrow_mut().set_permission(&mode);
            },
        );
        let mut cards = row().wrap(true).gap(Size {
            width: 10.0,
            height: 10.0,
        });
        for choice in &option.options {
            cards = cards.child(mode_card(
                choice.name.clone(),
                choice.description.clone(),
                selected.clone(),
                choice.value.clone(),
            ));
        }
        content = content.child(settings_group(title, cards));
    } else {
        content = content.child(note(
            "Open a session to see and change its permission mode.",
        ));
    }
    if let Some(option) = starting_mode(store) {
        content = content.child(settings_group(
            "New sessions",
            settings_box().child(starting_mode_row(store, option, tick)),
        ));
    }

    let table_key = {
        let rules = rules.clone();
        let store = Rc::clone(store);
        move || {
            let mcp = store
                .borrow()
                .config()
                .and_then(|config| config.get("permissions"))
                .and_then(|permissions| permissions.get("mcp"))
                .map(serde_json::Value::to_string)
                .unwrap_or_default();
            format!("{:?}|{mcp}", rules.get())
        }
    };
    for set in RuleSet::ALL {
        content = content.child(rule_set_group(store, rules, set));
    }
    let (add_store, table_store, rules) = (Rc::clone(store), Rc::clone(store), rules.clone());
    content
        .child(rules_group(
            "Tool rules",
            "Add rule",
            "A tool, such as shell",
            move |tool| {
                if tool.is_empty() {
                    return Err("Name the tool the rule is for.".to_owned());
                }
                let path = ["permissions", "tools", tool];
                if saved_entry(add_store.borrow().config(), &path).is_some() {
                    return Err(rule_exists(tool));
                }
                add_store
                    .borrow_mut()
                    .config_set(&path, Some(serde_json::json!({ "default": "ask" })));
                Ok(())
            },
            rebuild_on(table_key, move || rules_table(&table_store, &rules)),
        ))
        .child(note(
            "Rules are saved in your own settings and apply to sessions you open afterwards. Deny beats Ask, Ask beats Allow, and the mode decides where no rule matches.",
        ))
        .into_any()
}

/// The mode new sessions start in and the modes there are, as the engine
/// reports them.
fn starting_mode(store: &Rc<StoreCell>) -> Option<kage_client::wire::SessionConfigOption> {
    let store = store.borrow();
    let defaults = &store.state().agent_defaults;
    defaults.iter().find(|option| option.id == "mode").cloned()
}

/// The row that picks the mode new sessions start in, which `option` holds
/// when the page opens. A pick goes into the user's settings, and the row
/// follows the engine again once it answered.
fn starting_mode_row(
    store: &Rc<StoreCell>,
    option: kage_client::wire::SessionConfigOption,
    tick: &RwSignal<u64>,
) -> Element<Panel> {
    let (follow, tick, store) = (Rc::clone(store), tick.clone(), Rc::clone(store));
    let picked = synced(
        option.current_value,
        move || {
            let _ = tick.get();
            let settled = follow.borrow().starting_mode_settled();
            let option = settled.then(|| starting_mode(&follow)).flatten()?;
            Some(option.current_value)
        },
        move |mode| store.borrow_mut().set_starting_mode(mode),
    );
    let choices: Vec<(String, String)> = option
        .options
        .into_iter()
        .map(|choice| (choice.value, choice.name))
        .collect();
    let name = "Permission mode";
    preference_row(
        name,
        "The mode a session starts in, unless its project sets one. You can change it in each session.",
        select_control(name, move || choices.clone(), picked),
    )
}

/// The rules of one kind that the config snapshot holds.
fn rules_of(store: &Rc<StoreCell>, set: RuleSet) -> Vec<(String, String)> {
    let store = store.borrow();
    let rules = store
        .config()
        .and_then(|config| config.get("permissions")?.get(set.key())?.as_object());
    rules
        .into_iter()
        .flatten()
        .map(|(rule, action)| {
            let action = action.as_str().unwrap_or_default();
            (rule.clone(), action.to_owned())
        })
        .collect()
}

/// The rules for commands, files or sites: one row each with its action, and
/// a field that adds one. `refreshed` changes with the config snapshot.
fn rule_set_group(
    store: &Rc<StoreCell>,
    refreshed: &RwSignal<Vec<ToolRuleRow>>,
    set: RuleSet,
) -> AnyElement {
    let (title, add, example) = match set {
        RuleSet::Commands => (
            "Commands",
            "Add command",
            "The first words, such as cargo test",
        ),
        RuleSet::Edit => (
            "Changing files",
            "Add file to change",
            "A file or folder, such as docs",
        ),
        RuleSet::Read => (
            "Reading files",
            "Add file to read",
            "A file or folder, such as secrets",
        ),
        RuleSet::Hosts => ("Websites", "Add website", "A site, such as docs.rs"),
    };
    let key = {
        let (store, refreshed) = (Rc::clone(store), refreshed.clone());
        move || {
            refreshed.with(|_| ());
            format!("{:?}", rules_of(&store, set))
        }
    };
    let (add_store, rows_store) = (Rc::clone(store), Rc::clone(store));
    rules_group(
        title,
        add,
        example,
        move |rule| {
            set.check(rule, PermissionAction::Ask)?;
            if rules_of(&add_store, set)
                .iter()
                .any(|(saved, _)| saved == rule)
            {
                return Err(rule_exists(rule));
            }
            add_store.borrow_mut().config_set(
                &["permissions", set.key(), rule],
                Some(serde_json::json!("ask")),
            );
            Ok(())
        },
        rebuild_on(key, move || {
            let rules = rules_of(&rows_store, set);
            if rules.is_empty() {
                return column().into_any();
            }
            let mut table = settings_box();
            for (rule, action) in rules {
                let table_name = set.key();
                table = table.child(
                    rule_frame()
                        .wrap(true)
                        .child(rule_name(rule.clone()))
                        .child(action_chips(&rows_store, table_name, &rule, &action))
                        .child(remove_rule_button(&rows_store, table_name, &rule)),
                );
            }
            table.into_any()
        }),
    )
    .into_any()
}

/// What a field says about a rule that is there already.
fn rule_exists(name: &str) -> String {
    format!("There is a rule for {name} already. Change it in the list.")
}

/// A titled group of rules over `table`. Its button opens a field for a new
/// rule, which shows `example`. `add` saves what was typed, or says why it
/// cannot.
fn rules_group(
    title: &'static str,
    button: &'static str,
    example: &'static str,
    add: impl Fn(&str) -> Result<(), String> + 'static,
    table: impl IntoElement,
) -> Element<Panel> {
    let adding = RwSignal::new(false);
    let text = RwSignal::new(String::new());
    let error = RwSignal::new(None::<String>);
    let open = {
        let (adding, text, error) = (adding.clone(), text.clone(), error.clone());
        move || {
            text.set(String::new());
            error.set(None);
            adding.set(true);
        }
    };
    let submit: Rc<dyn Fn()> = Rc::new({
        let (adding, text, error) = (adding.clone(), text.clone(), error.clone());
        move || match add(text.get().trim()) {
            Ok(()) => adding.set(false),
            Err(why) => error.set(Some(why)),
        }
    });
    let shown = adding.clone();
    settings_action_group(title, button, open)
        .child(show(
            move || shown.get(),
            move || {
                let (submit, adding) = (Rc::clone(&submit), adding.clone());
                let (failed, reason) = (error.clone(), error.clone());
                column()
                    .width(pct(100.0))
                    .gap(Size {
                        width: 0.0,
                        height: 4.0,
                    })
                    .child(
                        text_input(text.clone())
                            .placeholder(example)
                            .width(px(300.0))
                            .max_width(pct(100.0))
                            .autofocus()
                            .on_key_first(move |event| match event.key {
                                Key::Enter if event.pressed => {
                                    submit();
                                    Handled::Yes
                                }
                                Key::Escape if event.pressed => {
                                    adding.set(false);
                                    Handled::Yes
                                }
                                _ => Handled::No,
                            }),
                    )
                    .child(show(
                        move || failed.get().is_some(),
                        move || {
                            let reason = reason.clone();
                            label(move || reason.get().unwrap_or_default())
                                .font_size(12.0)
                                .text_color(KAGE_DANGER)
                        },
                    ))
            },
        ))
        .child(table)
}

/// One row of a rule table, under a hairline.
fn rule_frame() -> Element<Panel> {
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
}

/// The chips that set `permissions.<table>.<rule>`, which is `action` now.
fn action_chips(
    store: &Rc<StoreCell>,
    table: &'static str,
    rule: &str,
    action: &str,
) -> Element<Panel> {
    let mut chips = row().gap(Size {
        width: 2.0,
        height: 0.0,
    });
    for choice in super::settings_data::RULE_ACTIONS {
        let store = Rc::clone(store);
        let rule = rule.to_owned();
        chips = chips.child(action_chip(choice, action == choice, move || {
            store.borrow_mut().config_set(
                &["permissions", table, &rule],
                Some(serde_json::json!(choice)),
            );
        }));
    }
    chips
}

/// The button that removes `permissions.<table>.<rule>`.
fn remove_rule_button(store: &Rc<StoreCell>, table: &'static str, rule: &str) -> Element<Panel> {
    let store = Rc::clone(store);
    let rule = rule.to_owned();
    trash_button(&rule.clone(), move || {
        store
            .borrow_mut()
            .config_set(&["permissions", table, &rule], None);
    })
}

/// The rule table: one row per tool or server rule.
fn rules_table(store: &Rc<StoreCell>, rules: &RwSignal<Vec<ToolRuleRow>>) -> AnyElement {
    let list = rules.read(|rules| rules.clone());
    // MCP rules sit beside the tool rules in the same snapshot; the bridge's
    // tool rows carry only tools, so the config is read here for the
    // permissions.mcp entries.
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
    if list.is_empty() && entries.is_empty() {
        return column().into_any();
    }
    let mut table = settings_box();
    for rule in list {
        table = table.child(rule_row(store, &rule));
    }
    for (server, action) in entries {
        table = table.child(server_rule_row(store, &server, &action));
    }
    table.into_any()
}

/// One permission mode card: its name with the check on the active mode,
/// over its description, outlined in the accent when chosen.
fn mode_card(
    name: String,
    description: Option<String>,
    picked: RwSignal<String>,
    mode: String,
) -> Element<Panel> {
    let is_on = {
        let (picked, mode) = (picked.clone(), mode.clone());
        move || picked.with(|picked| *picked == mode)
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
        .activate_on_keys()
        .cursor(Cursor::Pointer)
        .on_press(move || picked.set(mode.clone()))
        .child(
            row()
                .align_items(Align::Center)
                .child(
                    label(name)
                        .font_size(13.0)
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
                    .font_size(12.0)
                    .text_color(KAGE_MUTED)
            },
        ))
}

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
        .accessible_label(choice_label(action))
        .accessible_checked(move || Checked::from(on))
        .activate_on_keys()
        .cursor(Cursor::Pointer)
        .on_press(on_press)
        .child(
            label(choice_label(action))
                .font_size(12.0)
                .text_color(if on {
                    ColorValue::from(tone.fg)
                } else {
                    ColorValue::from(KAGE_FAINT)
                }),
        )
}

/// One pattern of a rule as a chip with its remove mark inside. Pressing it
/// removes the pattern.
fn pattern_chip(pattern: String, deny: bool, on_press: impl Fn() + 'static) -> Element<Panel> {
    let tone = if deny { Tone::danger() } else { Tone::plain() };
    row()
        .max_width(pct(100.0))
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
        .accessible_label(format!("Remove {pattern}"))
        .activate_on_keys()
        .cursor(Cursor::Pointer)
        .on_press(on_press)
        .child(
            mono_text(pattern, 10.5)
                .text_color(tone.fg)
                .max_lines(Some(1))
                .min_width(px(0.0)),
        )
        .child(icon_at(
            include_str!("../../assets/icons/x.svg"),
            10.0,
            tone.fg,
        ))
}

/// The dashed chip that opens the field for a pattern.
fn add_pattern_chip(name: String, on_press: impl Fn() + 'static) -> Element<Panel> {
    panel()
        .shrink(0.0)
        .padding_xy(Size {
            width: 8.0,
            height: 3.0,
        })
        .border(1.0)
        .border_color(KAGE_LINE)
        .border_dash(Some(Dash::new([3.0, 3.0])))
        .corner_radius(8.0)
        .role(Role::Button)
        .accessible_label(name)
        .activate_on_keys()
        .cursor(Cursor::Pointer)
        .on_press(on_press)
        .child(label("+ Pattern").font_size(11.0).text_color(KAGE_MUTED))
}

/// A small button that is only an icon, called `name`.
fn icon_button(
    svg: &'static str,
    name: impl Into<String>,
    on_press: impl Fn() + 'static,
) -> Element<Panel> {
    panel()
        .width(px(22.0))
        .height(px(22.0))
        .shrink(0.0)
        .align_items(Align::Center)
        .justify_content(Justify::Center)
        .corner_radius(6.0)
        .hover(|patch| patch.background(ColorToken::SURFACE_HOVER))
        .role(Role::Button)
        .accessible_label(name.into())
        .activate_on_keys()
        .cursor(Cursor::Pointer)
        .on_press(on_press)
        .child(icon_at(svg, 13.0, KAGE_MUTED))
}

/// The button that removes the rule called `name`.
fn trash_button(name: &str, on_press: impl Fn() + 'static) -> Element<Panel> {
    icon_button(
        include_str!("../../assets/icons/trash.svg"),
        format!("Remove the rule for {name}"),
        on_press,
    )
}

/// What a rule is for, in the column that takes the free width of its row.
fn rule_name(name: impl Into<String>) -> Element<Panel> {
    column()
        .basis(px(160.0))
        .grow(1.0)
        .min_width(px(0.0))
        .child(
            mono_text(name.into(), 12.0)
                .text_color(KAGE_INK)
                .max_lines(Some(1)),
        )
}

/// One tool rule row: its name, the default chips and a remove button, over
/// its allow and deny patterns.
fn rule_row(store: &Rc<StoreCell>, rule: &ToolRuleRow) -> AnyElement {
    let mut defaults = row().gap(Size {
        width: 2.0,
        height: 0.0,
    });
    for action in super::settings_data::RULE_ACTIONS {
        let (store, tool) = (Rc::clone(store), rule.tool.clone());
        defaults = defaults.child(action_chip(action, rule.default == action, move || {
            store.borrow_mut().config_set(
                &["permissions", "tools", &tool, "default"],
                Some(serde_json::json!(action)),
            );
        }));
    }
    let mut patterns = row().width(pct(100.0)).wrap(true).gap(Size {
        width: 24.0,
        height: 6.0,
    });
    if RuleSet::of_tool(&rule.tool).is_none() {
        patterns = patterns.child(rule_patterns(store, rule, false));
    }
    patterns = patterns.child(rule_patterns(store, rule, true));
    let remove_store = Rc::clone(store);
    let tool = rule.tool.clone();
    rule_frame()
        .wrap(true)
        .child(rule_name(rule.tool.clone()))
        .child(defaults)
        .child(trash_button(&rule.tool, move || {
            remove_store
                .borrow_mut()
                .config_set(&["permissions", "tools", &tool], None);
        }))
        .child(patterns)
        .into_any()
}

/// The allow or deny patterns of `rule`: a chip for each, and one that
/// opens a field for another.
fn rule_patterns(store: &Rc<StoreCell>, rule: &ToolRuleRow, deny: bool) -> Element<Panel> {
    let (title, key, list) = if deny {
        ("Deny", "deny", &rule.deny)
    } else {
        ("Allow", "allow", &rule.allow)
    };
    let write: Rc<dyn Fn(String, bool)> = {
        let (store, tool) = (Rc::clone(store), rule.tool.clone());
        Rc::new(move |pattern, on| {
            let path = ["permissions", "tools", &tool, key];
            store.borrow_mut().config_list(&path, &[pattern], on);
        })
    };
    let mut chips = row()
        .max_width(pct(100.0))
        .wrap(true)
        .gap(Size {
            width: 4.0,
            height: 4.0,
        })
        .align_items(Align::Center)
        .child(label(title).font_size(12.0).text_color(KAGE_MUTED));
    for pattern in list {
        let (write, taken) = (Rc::clone(&write), pattern.clone());
        chips = chips.child(pattern_chip(pattern.clone(), deny, move || {
            write(taken.clone(), false);
        }));
    }
    let adding = RwSignal::new(false);
    let text = RwSignal::new(String::new());
    let submit: Rc<dyn Fn()> = Rc::new({
        let (adding, text) = (adding.clone(), text.clone());
        move || {
            let pattern = text.get().trim().to_owned();
            adding.set(false);
            if !pattern.is_empty() {
                write(pattern, true);
            }
        }
    });
    let name = format!("Add a pattern to {title} of {}", rule.tool);
    let (closed, opened, open, close) = (adding.clone(), adding.clone(), adding.clone(), adding);
    chips
        .child(show(move || !closed.get(), {
            let text = text.clone();
            move || {
                let (open, text) = (open.clone(), text.clone());
                add_pattern_chip(name.clone(), move || {
                    text.set(String::new());
                    open.set(true);
                })
            }
        }))
        .child(show(
            move || opened.get(),
            move || {
                let (enter, escape, x) = (Rc::clone(&submit), close.clone(), close.clone());
                row()
                    .gap(Size {
                        width: 4.0,
                        height: 0.0,
                    })
                    .align_items(Align::Center)
                    .child(
                        text_input(text.clone())
                            .placeholder("Pattern, then Enter")
                            .width(px(170.0))
                            .autofocus()
                            .on_key_first(move |event| match event.key {
                                Key::Enter if event.pressed => {
                                    enter();
                                    Handled::Yes
                                }
                                Key::Escape if event.pressed => {
                                    escape.set(false);
                                    Handled::Yes
                                }
                                _ => Handled::No,
                            }),
                    )
                    .child(icon_button(
                        include_str!("../../assets/icons/x.svg"),
                        "Close the field",
                        move || x.set(false),
                    ))
            },
        ))
}

/// One MCP server's fallback rule row: its default chips and a remove
/// button, in the table the tool rules use.
fn server_rule_row(store: &Rc<StoreCell>, server: &str, action: &str) -> AnyElement {
    let name = if server == "*" {
        "Every MCP server".to_owned()
    } else {
        format!("MCP server {server}")
    };
    rule_frame()
        .wrap(true)
        .child(rule_name(name))
        .child(action_chips(store, "mcp", server, action))
        .child(remove_rule_button(store, "mcp", server))
        .into_any()
}

/// The config option with `id`, when the store has one.
fn options_for(store: &Rc<StoreCell>, id: &str) -> Option<kage_client::wire::SessionConfigOption> {
    store.borrow().composer_option(id)
}

/// What the config snapshot says about plugins, as text that changes when
/// they do. It follows `engine_tick`.
fn plugins_now(store: &Rc<StoreCell>, engine_tick: &RwSignal<u64>) -> String {
    engine_tick.get();
    let store = store.borrow();
    let part = |name: &str| store.config().and_then(|config| config.get(name)).cloned();
    format!("{:?}{:?}", part("plugins"), part("installedPlugins"))
}

/// The config snapshot of the engine, empty until it arrived.
fn snapshot_of(store: &Rc<StoreCell>) -> super::settings_data::Snapshot {
    store
        .borrow()
        .config()
        .map(super::settings_data::Snapshot::parse)
        .unwrap_or_default()
}

/// Plugins: the directory, the installed plugins with their load switch
/// and capability grants, and the plugin registry's packages below.
fn plugins(store: &Rc<StoreCell>, engine_tick: &RwSignal<u64>) -> AnyElement {
    let open_plugin = RwSignal::new(None::<String>);
    let registry_request = RwSignal::new(Some(store.borrow_mut().ask_registry(false)));
    let registry_filter = RwSignal::new(String::new());
    let registry_install = RwSignal::new(None::<(String, u64)>);

    let mut content = column().gap(Size {
        width: 0.0,
        height: 8.0,
    });
    let key = {
        let (store, tick, open) = (Rc::clone(store), engine_tick.clone(), open_plugin.clone());
        move || format!("{}|{:?}", plugins_now(&store, &tick), open.get())
    };
    let (list_store, list_tick) = (Rc::clone(store), engine_tick.clone());
    let list_open = open_plugin.clone();
    content = content.child(rebuild_on(key, move || {
        let snapshot = snapshot_of(&list_store);
        let mut list = column()
            .width(pct(100.0))
            .gap(Size {
                width: 0.0,
                height: 8.0,
            })
            .child(plugin_folder(&snapshot));
        if !snapshot.installed_plugins.is_empty() {
            let mut rows = settings_box();
            for plugin in &snapshot.installed_plugins {
                rows = rows.child(plugin_row(
                    &list_store,
                    &snapshot,
                    plugin,
                    &list_open,
                    &list_tick,
                ));
            }
            list = list.child(rows);
        }
        list.into_any()
    }));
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
        let request = registry_request.clone();
        let filter = registry_filter.clone();
        let open = open_plugin.clone();
        let install = registry_install.clone();
        move || {
            let now = plugins_now(&store, &tick);
            let data = store.borrow();
            let read = request.get().map(|id| data.registry(id).map(Result::is_ok));
            let installed = install
                .get()
                .map(|(name, id)| (name, data.registry_install(id).map(Result::is_ok)));
            format!(
                "{read:?}|{}|{:?}|{installed:?}|{now}",
                filter.get(),
                open.get(),
            )
        }
    };
    let kura_store = Rc::clone(store);
    content = content.child(rebuild_on(kura_key, move || {
        kura_section(
            &kura_store,
            &snapshot_of(&kura_store),
            registry_request.clone(),
            registry_filter.clone(),
            open_plugin.clone(),
            registry_install.clone(),
        )
    }));
    content
        .child(note(
            "Open sessions switch to changed plugins once they are idle. Blocks a plugin draws carry its name as an owner badge.",
        ))
        .into_any()
}

/// Where plugins are installed and which of them load.
fn plugin_folder(snapshot: &super::settings_data::Snapshot) -> Element<Panel> {
    let dir = snapshot.plugin_dir.clone().unwrap_or_default();
    let loaded = loaded_line(&snapshot.installed_plugins);
    settings_box()
        .child(
            row()
                .wrap(true)
                .width(pct(100.0))
                .padding_xy(Size {
                    width: 16.0,
                    height: 10.0,
                })
                .gap(Size {
                    width: 12.0,
                    height: 6.0,
                })
                .align_items(Align::Center)
                .child(settings_icon(
                    include_str!("../../assets/icons/folder.svg"),
                    KAGE_FAINT,
                ))
                .child(
                    column()
                        .grow(1.0)
                        .basis(px(ROW_TEXT_WIDTH))
                        .min_width(px(0.0))
                        .child(
                            label("Plugin directory")
                                .font_size(13.0)
                                .text_color(KAGE_INK),
                        )
                        .child(
                            label("Installed plugins live here, one directory each.")
                                .font_size(12.0)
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
                        .child(label("Loaded plugins").font_size(13.0).text_color(KAGE_INK))
                        .child(label(loaded).font_size(12.0).text_color(KAGE_MUTED)),
                ),
        )
}

/// Whether the plugin `name` is turned on, for a switch that follows the
/// engine: nothing while the engine still has a change to answer.
fn plugin_enabled(store: &Rc<StoreCell>, name: &str) -> Option<bool> {
    if !store.borrow().config_settled() {
        return None;
    }
    let plugins = snapshot_of(store).installed_plugins;
    let plugin = plugins.into_iter().find(|plugin| plugin.name == name)?;
    Some(plugin.enabled)
}

/// One installed plugin: its name, version, load state, grants and switch.
/// Pressing it opens what it may be granted and the button that removes it.
/// The switch follows `engine_tick`, so a refused change goes back.
fn plugin_row(
    store: &Rc<StoreCell>,
    snapshot: &super::settings_data::Snapshot,
    plugin: &super::settings_data::InstalledPlugin,
    open: &RwSignal<Option<String>>,
    engine_tick: &RwSignal<u64>,
) -> Element<Panel> {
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
    let switch_value = synced(
        enabled,
        {
            let (store, name, tick) = (Rc::clone(store), name.clone(), engine_tick.clone());
            move || {
                tick.get();
                plugin_enabled(&store, &name)
            }
        },
        {
            let (store, toggled) = (Rc::clone(store), [name.clone()]);
            move |on| {
                let mut store = store.borrow_mut();
                store.config_list(&["plugins", "disabled"], &toggled, !on);
            }
        },
    );
    let expanded = open.get().as_deref() == Some(name.as_str());
    let missing: Vec<String> = plugin
        .requests
        .iter()
        .filter(|request| !grants.contains(request))
        .cloned()
        .collect();
    let trouble = match &plugin.problem {
        Some(_) if !missing.is_empty() => {
            Some(format!("Not loaded. It needs {}", missing.join(", ")))
        }
        Some(problem) => Some(format!("Not loaded. {problem}")),
        None => None,
    };
    let mut detail = vec![match (enabled, &trouble) {
        (false, _) => "Disabled".to_owned(),
        (true, Some(trouble)) => trouble.clone(),
        (true, None) => "Loads".to_owned(),
    }];
    if !version.is_empty() {
        detail.push(version.clone());
    }
    if from_registry {
        detail.push("from kura".to_owned());
    }
    let mut title = name_line(
        mono_text(name.clone(), 12.0)
            .text_color(KAGE_INK)
            .max_lines(Some(1)),
    );
    for cap in &grants {
        title = title.child(small_badge(cap.clone(), Tone::plain()));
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
        .class(FOCUS_INSIDE)
        .activate_on_keys()
        .role(Role::Button)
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
            column().grow(1.0).min_width(px(0.0)).child(title).child(
                label(detail.join(" \u{b7} "))
                    .font_size(12.0)
                    .max_lines(Some(match (expanded, &trouble) {
                        (true, _) => 12,
                        (false, Some(_)) => 3,
                        (false, None) => 1,
                    }))
                    .text_color(if trouble.is_some() {
                        KAGE_WARN
                    } else {
                        KAGE_MUTED
                    }),
            ),
        )
        .child(toggle_switch(&format!("Load {name}"), switch_value));
    if expanded {
        let mut chips = row()
            .wrap(true)
            .gap(Size {
                width: 6.0,
                height: 6.0,
            })
            .align_items(Align::Center);
        let asked = plugin.requests.iter();
        let extra = grants.iter().filter(|have| !plugin.requests.contains(have));
        for cap in asked.chain(extra) {
            let granted = grants.contains(cap);
            let (store, name) = (Rc::clone(&toggle_store), name.clone());
            let entry = [cap.clone()];
            chips = chips.child(grant_chip(cap.clone(), granted, move || {
                let path = ["plugins", "capabilities", &name];
                store.borrow_mut().config_list(&path, &entry, !granted);
            }));
        }
        let several = missing.len() > 1;
        let (all_store, all_name) = (Rc::clone(&toggle_store), name.clone());
        let remove_store = Rc::clone(&toggle_store);
        let remove_name = name.clone();
        let (question, yes) = if plugin.linked {
            (
                "The folder of this plugin is a link. Only the link goes, and its files stay. What you granted it is taken back.",
                "Remove link",
            )
        } else if from_registry {
            (
                "This deletes its folder and takes back what you granted it. You can install it again from kura, without changes you made to it.",
                "Delete folder",
            )
        } else {
            (
                "This deletes its folder and takes back what you granted it. kage did not install it, so it cannot bring it back.",
                "Delete folder",
            )
        };
        plugin_row = column().width(pct(100.0)).child(plugin_row).child(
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
                    label(if plugin.requests.is_empty() && grants.is_empty() {
                        "This plugin asks for no capabilities."
                    } else {
                        "The capabilities this plugin asks for. It loads once it has them all."
                    })
                    .font_size(12.0)
                    .text_color(KAGE_MUTED),
                )
                .child(chips)
                .child(show(
                    move || several,
                    move || {
                        let (store, name) = (Rc::clone(&all_store), all_name.clone());
                        let missing = missing.clone();
                        row().child(form_button("Grant all", Press::Plain, move || {
                            let path = ["plugins", "capabilities", &name];
                            store.borrow_mut().config_list(&path, &missing, true);
                        }))
                    },
                ))
                .child(ask_first("Remove plugin", question, yes, move || {
                    remove_store.borrow_mut().remove_plugin(&remove_name);
                })),
        );
    }
    plugin_row
}

/// One capability a plugin may be granted, accent-filled with a check when
/// it is, and pressing it flips the grant.
fn grant_chip(cap: String, granted: bool, on_press: impl Fn() + 'static) -> Element<Panel> {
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
        .accessible_label(cap.clone())
        .accessible_checked(move || Checked::from(granted))
        .activate_on_keys()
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
    let result = match read {
        Ok(result) => result,
        Err(why) => {
            return section
                .child(note(format!("The registry cannot be read: {why}")))
                .into_any();
        }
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
    section = section.child(match outcome {
        None => note(format!("Installing {name}\u{2026}")).into_any(),
        Some(Err(why)) => install_failed(store, name, &why, registry_install).into_any(),
        Some(Ok(done)) => {
            let verb = match &done.previous {
                Some(previous) if previous != &done.version => {
                    format!("Updated {name} from {previous} to {}", done.version)
                }
                _ => format!("Installed {name} {}", done.version),
            };
            label(format!("{verb}. It loads with the next session."))
                .font_size(12.0)
                .text_color(KAGE_OK)
                .into_any()
        }
    });
    section.into_any()
}

/// Why the install of `name` failed. When only something of the user's is
/// in the way, a button replaces it.
fn install_failed(
    store: &Rc<StoreCell>,
    name: String,
    why: &kage_client::RpcError,
    registry_install: RwSignal<Option<(String, u64)>>,
) -> Element<Panel> {
    let replaces = why.code == kage_client::wire::REGISTRY_REPLACES;
    let text = if replaces {
        format!(
            "Not installed, because {}. Replacing deletes what is there now.",
            why.message
        )
    } else {
        format!("{name} was not installed: {}", why.message)
    };
    let store = Rc::clone(store);
    column()
        .gap(Size {
            width: 0.0,
            height: 6.0,
        })
        .child(label(text).font_size(12.0).text_color(ColorToken::ERROR))
        .child(show(
            move || replaces,
            move || {
                let (store, name) = (Rc::clone(&store), name.clone());
                let install = registry_install.clone();
                row().child(form_button("Replace", Press::Danger, move || {
                    let request = store.borrow_mut().install_package(&name, true);
                    install.set(Some((name.clone(), request)));
                }))
            },
        ))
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
            small_badge(format!("Update {latest}"), Tone::warn()).into_any()
        }
        (Some(have), _) => small_badge(format!("Installed {have}"), Tone::ok()).into_any(),
        (None, Some(latest)) => mono_text(latest.clone(), 12.0)
            .text_color(KAGE_INK)
            .into_any(),
        (None, None) => small_badge("Unavailable", Tone::faint()).into_any(),
    };
    let mut title = name_line(
        mono_text(package.name.clone(), 12.0)
            .text_color(KAGE_INK)
            .max_lines(Some(1)),
    );
    for cap in &package.capabilities {
        title = title.child(small_badge(cap.name.clone(), Tone::plain()));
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
        .class(FOCUS_INSIDE)
        .activate_on_keys()
        .role(Role::Button)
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
                .child(title)
                .child(show(
                    move || has_description,
                    move || {
                        label(description.clone())
                            .font_size(12.0)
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
                    .font_size(12.0)
                    .text_color(KAGE_FAINT),
            );
        }
        if let Some(why) = &package.unavailable {
            details = details.child(label(why.clone()).font_size(12.0).text_color(KAGE_WARN));
        }
        if package.capabilities.is_empty() {
            details = details.child(note("Asks for no capabilities."));
        } else {
            details = details.child(note("Asks for:"));
            for cap in &package.capabilities {
                details = details.child(
                    label(format!("{}: {}", cap.name, cap.summary))
                        .font_size(12.0)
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
                    row().child(
                        button(label_text)
                            .primary()
                            .cursor(Cursor::Pointer)
                            .on_press(move || {
                                let request = install_store
                                    .borrow_mut()
                                    .install_package(&install_name, false);
                                install_registry.set(Some((install_name.clone(), request)));
                            }),
                    ),
                );
            }
        }
        row_element = column().width(pct(100.0)).child(row_element).child(details);
    }
    row_element
}
/// What the Connection page says, read from the store in one go.
#[derive(Clone, Debug)]
struct ConnectionFacts {
    /// The engine command on the other end.
    name: &'static str,
    /// Where it runs.
    endpoint: String,
    /// The engine this app starts, when it starts one.
    binary: Option<String>,
    /// How the connection stands, in a word and a color.
    status: (&'static str, ColorToken),
    /// What is known about the connection beside that.
    detail: String,
}

impl ConnectionFacts {
    fn read(store: &crate::store::Store) -> Self {
        use crate::transport::State;

        let link = store.link();
        let state = store.state();
        let (status, trouble) = match store.connect() {
            State::Connected => (("Connected", KAGE_OK), None),
            State::Connecting => (("Connecting", KAGE_WARN), None),
            State::Reconnecting { attempt, .. } => (
                ("Reconnecting", KAGE_WARN),
                Some(format!("Attempt {attempt}")),
            ),
            State::Refused(why) => (("Refused", KAGE_DANGER), Some(why.clone())),
            State::Closed => (("Closed", KAGE_FAINT), None),
        };
        let version = state.agent.as_ref().and_then(|agent| agent.version.clone());
        let load = state.capabilities.as_ref();
        let sessions = super::sidebar::sidebar_entries(store).len();
        let detail: Vec<String> = [
            trouble,
            version.map(|version| format!("kage {version}")),
            Some(match sessions {
                1 => "1 session".to_owned(),
                _ => format!("{sessions} sessions"),
            }),
            state
                .steer_available()
                .then(|| "Can steer a run".to_owned()),
            load.is_some_and(|caps| caps.load_session)
                .then(|| "Can open saved sessions".to_owned()),
        ]
        .into_iter()
        .flatten()
        .collect();
        Self {
            name: link.name,
            endpoint: link.detail.clone(),
            binary: started_binary(store),
            status,
            detail: detail.join(" \u{b7} "),
        }
    }
}

/// The engine this app starts, when it does not connect to a server.
#[cfg(not(target_arch = "wasm32"))]
fn started_binary(store: &crate::store::Store) -> Option<String> {
    if store.link().name != "kage rpc" {
        return None;
    }
    let program = engine_program(store.prefs().kage_path.as_deref());
    Some(if program == "kage" {
        "kage from the PATH".to_owned()
    } else {
        program
    })
}

/// A browser starts no engine.
#[cfg(target_arch = "wasm32")]
fn started_binary(_store: &crate::store::Store) -> Option<String> {
    None
}

/// Connection: how the client reaches the engine, and whether it is up.
fn connection(store: &Rc<StoreCell>, engine_tick: &RwSignal<u64>) -> AnyElement {
    let (tick, now, store) = (engine_tick.clone(), Rc::clone(store), Rc::clone(store));
    rebuild_on(
        move || {
            tick.get();
            format!("{:?}", ConnectionFacts::read(&now.borrow()))
        },
        move || connection_facts(ConnectionFacts::read(&store.borrow())),
    )
    .into_any()
}

/// The Connection page for `facts`.
fn connection_facts(facts: ConnectionFacts) -> AnyElement {
    let value = |text: String| {
        mono_text(text, 12.0)
            .max_width(pct(100.0))
            .text_color(KAGE_INK)
    };
    let mut transport = settings_box().child(preference_row(
        "Connect with",
        "The desktop app starts kage rpc or connects to a server. A browser uses the kage serve it came from.",
        small_badge(facts.name, Tone::ok()),
    ));
    if let Some(binary) = facts.binary {
        transport = transport.child(preference_row(
            "Engine",
            "The kage this app starts: the one shipped beside it, else the one picked at setup.",
            value(binary),
        ));
    }
    transport = transport.child(preference_row(
        "Endpoint",
        "Where the engine runs. The token is never shown.",
        value(facts.endpoint),
    ));
    let (word, color) = facts.status;
    let status = row()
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
        .child(status_dot(color))
        .child(
            column()
                .grow(1.0)
                .min_width(px(0.0))
                .gap(Size {
                    width: 0.0,
                    height: 2.0,
                })
                .child(label(word).font_size(13.0).text_color(KAGE_INK))
                .child(label(facts.detail).font_size(12.0).text_color(KAGE_MUTED)),
        );
    column()
        .gap(Size {
            width: 0.0,
            height: 10.0,
        })
        .child(settings_group("Transport", transport))
        .child(settings_group("Status", settings_box().child(status)))
        .into_any()
}

/// The id of every archived session, with its title and its project.
fn archived_sessions(store: &crate::store::Store) -> Vec<(String, String, String)> {
    let directory = &store.state().directory;
    let archived = store.prefs().archived.iter();
    archived
        .map(|id| {
            let title = store.session_title(id).unwrap_or("Untitled Session");
            let listed = directory.iter().find(|info| info.session_id == *id);
            let project = listed.map(|info| super::bridge::project_name_from(Some(&info.cwd)));
            (
                id.clone(),
                title.to_owned(),
                project.unwrap_or_else(|| "No project".to_owned()),
            )
        })
        .collect()
}

/// Archived Sessions: every archived session, to restore or to delete.
fn archived(store: &Rc<StoreCell>) -> AnyElement {
    let sessions = archived_sessions(&store.borrow());
    if sessions.is_empty() {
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
                    .font_size(13.0)
                    .text_color(KAGE_FAINT),
            )
            .into_any();
    }
    let mut rows = settings_box();
    for (id, title, project) in sessions {
        rows = rows.child(archived_row(store, id, title, project));
    }
    column()
        .gap(Size {
            width: 0.0,
            height: 8.0,
        })
        .child(note(
            "An archived session is only hidden from the list. It stays recorded until you delete it.",
        ))
        .child(rows)
        .into_any()
}

/// The row of the archived session `id`. Delete asks first, and the question
/// takes the place of the buttons.
fn archived_row(
    store: &Rc<StoreCell>,
    id: String,
    title: String,
    project: String,
) -> Element<Panel> {
    let asking = RwSignal::new(false);
    let (closed, opened) = (asking.clone(), asking.clone());
    let delete: Rc<dyn Fn()> = {
        let (store, id) = (Rc::clone(store), id.clone());
        Rc::new(move || store.borrow_mut().delete_session(&id))
    };
    let (store, ask) = (Rc::clone(store), asking.clone());
    let buttons = move || {
        let (store, id, ask) = (Rc::clone(&store), id.clone(), ask.clone());
        row()
            .gap(Size {
                width: 8.0,
                height: 0.0,
            })
            .child(form_button("Restore", Press::Plain, move || {
                store.borrow_mut().restore(&id);
            }))
            .child(form_button("Delete", Press::Danger, move || ask.set(true)))
    };
    let question = move || {
        question_with(
            "Delete this session for good? Its conversation cannot be brought back.",
            "Delete Session",
            &asking,
            &delete,
        )
        .padding_edges(Edges {
            top: 10.0,
            right: 0.0,
            bottom: 0.0,
            left: 0.0,
        })
    };
    column()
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
            row()
                .align_items(Align::Center)
                .gap(Size {
                    width: 12.0,
                    height: 0.0,
                })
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
                                .font_size(13.0)
                                .text_color(KAGE_INK)
                                .max_lines(Some(1)),
                        )
                        .child(
                            label(project)
                                .font_size(12.0)
                                .text_color(KAGE_MUTED)
                                .max_lines(Some(1)),
                        ),
                )
                .child(show(move || !closed.get(), buttons)),
        )
        .child(show(move || opened.get(), question))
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
                                .font_size(16.0)
                                .font_weight(600)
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
                    "Whether this app and the engine work together",
                    label(if gate.is_empty() {
                        "OK".to_owned()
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
                "Engine: nightly {} ({}) published",
                build.date,
                &build.commit[..build.commit.len().min(7)]
            ),
            None => "Engine: no nightly seen yet".to_owned(),
        };
        let desktop_line = match prefs.latest_nightly.as_ref() {
            Some(build) if option_env!("KAGE_BUILD_SHA").is_some_and(|sha| sha == build.commit) => {
                format!("Desktop {desktop}, on the {} nightly", build.date)
            }
            Some(build) => format!("Desktop {desktop}, nightly {} is available", build.date),
            None => "Desktop: no nightly seen yet".to_owned(),
        };
        vec![
            (engine_line, ColorToken::TEXT),
            (desktop_line, ColorToken::TEXT_MUTED),
        ]
    } else {
        let engine_line = match (prefs.latest_version.as_deref(), engine.as_deref()) {
            (Some(latest), Some(now)) if kage_core::build::is_nightly(now) => {
                format!("Engine {now}, the newest release is {latest}")
            }
            (Some(latest), Some(now)) if crate::update::reported_behind(latest, now) => {
                format!("Engine {now}, {latest} is available")
            }
            (Some(latest), Some(now)) => format!("Engine {now}, current with {latest}"),
            (Some(latest), None) => format!("Engine version unknown, {latest} is available"),
            (None, _) => "Engine: no check has run yet".to_owned(),
        };
        let desktop_line = match prefs.latest_version.as_deref() {
            Some(latest) if kage_core::build::is_nightly(desktop) => {
                format!("Desktop {desktop}, the newest release is {latest}")
            }
            Some(latest) if crate::update::reported_behind(latest, desktop) => {
                format!("Desktop {desktop}, {latest} is available")
            }
            Some(latest) => format!("Desktop {desktop}, current with {latest}"),
            None => "Desktop: no check has run yet".to_owned(),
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

/// One Updates button, filled when it is the active channel.
#[cfg(not(target_arch = "wasm32"))]
fn update_button(text: &'static str, accent: bool, press: impl Fn() + 'static) -> Element<Panel> {
    let kind = if accent { Press::Primary } else { Press::Plain };
    form_button(text, kind, press)
}

/// About's Updates card: what the last release check saw, the channel
/// choice, a manual re-check, and a link to the releases page, where a
/// newer build is downloaded by hand.
///
/// The check runs on its own thread, and the channel applies its answer
/// on the UI thread. The web build never checks, so `about` leaves this
/// card out there.
#[cfg(not(target_arch = "wasm32"))]
fn updates_card(store: &Rc<StoreCell>) -> AnyElement {
    let prefs = store.borrow().prefs().clone();
    let nightly = RwSignal::new(prefs.channel == crate::prefs::Channel::Nightly);
    let checking = RwSignal::new(false);
    let lines = RwSignal::new(update_lines(store));

    let apply = {
        let store = Rc::clone(store);
        let checking = checking.clone();
        let lines = lines.clone();
        smudge::core::channel::channel(move |outcome: Option<crate::update::CheckOutcome>| {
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
            lines.set(update_lines(&store));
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
                    let _ = apply.send(crate::update::run_check(&prefs, true));
                })
                .expect("the check thread starts");
        }
    });
    let mut buttons = row().wrap(true).gap(Size {
        width: 8.0,
        height: 8.0,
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
    buttons = buttons.child(
        panel()
            .shrink(0.0)
            .height(px(28.0))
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
            .activate_on_keys()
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
                    .child(label("Releases").font_size(12.0).text_color(KAGE_INK)),
            ),
    );

    let lines_view = {
        let lines = lines.clone();
        for_each(
            move || lines.get().into_iter().enumerate().collect::<Vec<_>>(),
            |(index, _)| *index,
            move |(_, line)| label(line.0).font_size(12.0).text_color(line.1),
        )
        .column()
        .gap(Size {
            width: 0.0,
            height: 2.0,
        })
    };
    settings_box()
        .child(
            column()
                .padding_xy(Size {
                    width: 16.0,
                    height: 12.0,
                })
                .gap(Size {
                    width: 0.0,
                    height: 10.0,
                })
                .border_edges(Edges {
                    top: 1.0,
                    right: 0.0,
                    bottom: 0.0,
                    left: 0.0,
                })
                .border_color(KAGE_SUBTLE)
                .child(
                    column().child(label("Updates").font_size(13.0)).child(
                        note("The public releases, checked at most once a day").font_size(12.0),
                    ),
                )
                .child(lines_view)
                .child(buttons),
        )
        .into_any()
}
