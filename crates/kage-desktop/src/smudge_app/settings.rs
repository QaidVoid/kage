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

use std::cell::RefCell;
use std::rc::Rc;

use smudge::core::element::Value;
use smudge::core::input::{Handled, Key};
use smudge::core::semantics::{Checked, Role};
use smudge::core::style::{Edges, Length};
use smudge::core::theme::ColorValue;
use smudge::core::window::Cursor;
use smudge::prelude::*;
use smudge::widgets::{ImageExt, checkbox, dropdown, switch};

use super::StoreCell;
use super::kage_palette::{
    KAGE_ACCENT, KAGE_ACCENT_SOFT, KAGE_BG, KAGE_DANGER, KAGE_DANGER_BD, KAGE_DANGER_SOFT,
    KAGE_FAINT, KAGE_FILL, KAGE_FILL_HOVER, KAGE_INK, KAGE_INK_STRONG, KAGE_LINE, KAGE_LINE_STRONG,
    KAGE_MUTED, KAGE_OK, KAGE_OK_BD, KAGE_OK_SOFT, KAGE_RAISED, KAGE_SELECTED, KAGE_SIDEBAR,
    KAGE_SUBTLE, KAGE_SURFACE, KAGE_WARN, KAGE_WARN_BD, KAGE_WARN_SOFT,
};
use crate::prefs::Prefs;
use crate::theme::ThemeChoice;
#[cfg(not(target_arch = "wasm32"))]
use crate::transport::stdio::engine_program;

use super::bridge::{AppState, McpRow, OptionRow, PluginRow, ProviderRow, ToolRuleRow};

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
pub const SYSTEM_THEME_NAMES: [&str; 4] =
    ["kage-shadow", "kage-dawn", "kimi-dark", "kimi-light"];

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

/// The shortcuts this smudge shell actually binds, in nav order.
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
fn icon_at(
    svg: &'static str,
    size: f32,
    tint: impl Into<Value<ColorValue>>,
) -> impl IntoElement {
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
            Some(_) => Self::warn(),
            None => Self {
                fg: KAGE_FAINT,
                bg: KAGE_FILL,
                line: KAGE_SUBTLE,
            },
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
fn initials_tile(text: &str) -> Element<Panel> {
    let letters: String = text
        .chars()
        .filter(char::is_ascii_alphabetic)
        .take(2)
        .collect::<String>()
        .to_uppercase();
    panel()
        .shrink(0.0)
        .width(px(28.0))
        .height(px(28.0))
        .align_items(Align::Center)
        .justify_content(Justify::Center)
        .background(KAGE_FILL)
        .corner_radius(8.0)
        .child(
            label(letters)
                .text_size(10.5)
                .weight(FontWeight::BOLD)
                .text_color(KAGE_MUTED),
        )
}

/// A faint 12px count line over one boxed list, such as `Ready \u{b7} 3`.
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
                .text_size(12.0)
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
            row()
                .height(px(26.0))
                .align_items(Align::Center)
                .child(
                    label(title)
                        .text_size(13.0)
                        .weight(FontWeight::SEMI_BOLD)
                        .text_color(KAGE_INK_STRONG)
                        .grow(1.0),
                )
                .child(button(action).on_press(on_press)),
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
                        top: 24.0,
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
        Section::Agents => agents(store, &handles.engine_options).into_any(),
        Section::Providers => providers(store, &handles.providers).into_any(),
        Section::Mcp => mcp(store, &handles.config_ready, &handles.mcp_servers).into_any(),
        Section::Permissions => {
            permissions(store, &handles.permission_mode, &handles.tool_rules).into_any()
        }
        Section::Plugins => plugins(store, &handles.plugin_dir, &handles.plugins).into_any(),
        Section::Connection => connection(store).into_any(),
        Section::Keyboard => keyboard(store).into_any(),
        Section::Archived => archived(store).into_any(),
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

/// A labeled hint row under a heading.
fn note(text: impl Into<String>) -> Element<Label> {
    label(text.into()).text_color(ColorToken::TEXT_MUTED)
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

/// A labeled row that stacks the control beneath its label on narrow pages.
fn settings_row(
    name: impl Into<String>,
    hint: impl Into<String>,
    control: impl IntoElement,
) -> Element<Panel> {
    row()
        .wrap(true)
        .gap(Size {
            width: 12.0,
            height: 4.0,
        })
        .child(
            column()
                .width(px(200.0))
                .max_width(pct(100.0))
                .child(label(name.into()))
                .child(label(hint.into()).text_color(ColorToken::TEXT_MUTED)),
        )
        .child(
            column()
                .basis(px(160.0))
                .grow(1.0)
                .min_width(px(0.0))
                .child(control),
        )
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
        .background(ColorToken::SURFACE)
        .border(1.0)
        .border_color(KAGE_SUBTLE)
        .corner_radius(12.0)
        .clip(true)
}

/// A bordered row, with the control taking its own space at the right.
fn preference_row(name: &str, hint: &str, control: impl IntoElement) -> Element<Panel> {
    row()
        .min_height(px(65.0))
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
                .min_width(px(0.0))
                .child(label(name.to_owned()).text_size(13.0))
                .child(note(hint).text_size(12.0)),
        )
        .child(control)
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
    let side = value.clone();
    let track = value.clone();
    let checked = value.clone();
    let indicator = row()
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
            ColorValue::from(if track.get() {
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
        );
    preference_row(spec.label, spec.description, indicator)
        .role(Role::Switch)
        .accessible_label(spec.label)
        .accessible_description(spec.description)
        .accessible_checked(move || Checked::from(checked.get()))
        .focusable()
        .cursor(Some(Cursor::Pointer))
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
    let theme_select = |name, hint, selected: RwSignal<usize>| {
        preference_row(
            name,
            hint,
            dropdown(
                || {
                    SYSTEM_THEME_CHOICES
                        .iter()
                        .map(|name| (*name).to_owned())
                        .collect()
                },
                selected,
            )
            .width(px(150.0))
            .shrink(0.0)
            .accessible_label(name),
        )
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

/// Agent and Sessions: the engine's options, each written back on change.
///
/// The rows read the options signal, so a fresh answer from the engine
/// redraws the page. Each row is keyed by name so a value updates in place.
fn agents(store: &Rc<StoreCell>, options: &RwSignal<Vec<OptionRow>>) -> AnyElement {
    let waiting = options.clone();
    let build_condition = options.clone();
    let build_rows = options.clone();
    let store = Rc::clone(store);
    column()
        .child(show(
            move || waiting.read(|options| options.is_empty()),
            || note("Reading the engine's options\u{2026}"),
        ))
        .child(show(
            move || !build_condition.read(|options| options.is_empty()),
            move || {
                let mut rows = column().gap(Size {
                    width: 0.0,
                    height: 6.0,
                });
                for option in build_rows.read(|options| options.clone()) {
                    rows = rows.child(option_row(&store, option));
                }
                column()
                    .child(note("These live in the user config.toml; a project config wins. Changes apply to sessions started afterwards."))
                    .child(rows)
            },
        ))
        .into_any()
}

/// One engine-option row, with the control that writes it back.
fn option_row(store: &Rc<StoreCell>, option: OptionRow) -> Element<Panel> {
    let name = option.name.clone();
    let value = option.value.clone();
    let control = if !option.choices.is_empty() {
        let choices = option.choices.clone();
        let selected = RwSignal::new(
            choices
                .iter()
                .position(|choice| choice == &value)
                .unwrap_or(0),
        );
        let choices_read = choices.clone();
        let store = Rc::clone(store);
        let name_write = name.clone();
        commit(selected.clone(), move |index| {
            if let Some(choice) = choices_read.get(index) {
                store
                    .borrow_mut()
                    .set_engine_option(&name_write, serde_json::Value::from(choice.clone()));
            }
        });
        dropdown(move || choices.clone(), selected).into_any()
    } else if value == "true" || value == "false" {
        let on = RwSignal::new(value == "true");
        let store = Rc::clone(store);
        let name_write = name.clone();
        commit(on.clone(), move |value| {
            store
                .borrow_mut()
                .set_engine_option(&name_write, serde_json::Value::from(value));
        });
        switch("", on).into_any()
    } else {
        let text = RwSignal::new(value);
        let store = Rc::clone(store);
        let name_write = name.clone();
        commit(text.clone(), move |value| {
            store
                .borrow_mut()
                .set_engine_option(&name_write, serde_json::Value::from(value));
        });
        text_input(text).into_any()
    };
    settings_row(option.label, option.doc, control)
}

/// Model Providers: the configured providers with their key state, an
/// editor for each one, and the ACP agents the config lists.
///
/// A row shows what the snapshot knows and opens the form prefilled. A new
/// provider is added from the registered ones or as a custom entry. Every
/// write goes through `_kage/config/set`, and the page redraws from the
/// snapshot the engine answers with.
fn providers(store: &Rc<StoreCell>, providers: &RwSignal<Vec<ProviderRow>>) -> AnyElement {
    ProviderPanel::new(Rc::clone(store), providers.clone()).view()
}

/// The signals the providers page shares, cloned into each closure.
#[derive(Clone)]
struct ProviderPanel {
    store: Rc<StoreCell>,
    /// The bridge's provider list, read only as the refresh tick.
    providers: RwSignal<Vec<ProviderRow>>,
    editing: RwSignal<bool>,
    id: RwSignal<String>,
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
    acp_open: RwSignal<Option<String>>,
    acp_command: RwSignal<String>,
    acp_args: RwSignal<String>,
    acp_env: RwSignal<String>,
}

impl ProviderPanel {
    fn new(store: Rc<StoreCell>, providers: RwSignal<Vec<ProviderRow>>) -> Self {
        Self {
            store,
            providers,
            editing: RwSignal::new(false),
            id: RwSignal::new(String::new()),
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
            acp_open: RwSignal::new(None),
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
        self.providers.read(|_| ());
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
                    .map(|model| match model.context {
                        Some(context) => format!("{} | {} | {context}", model.id, model.name),
                        None => format!("{} | {}", model.id, model.name),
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
        self.id.set(row.id);
        self.kind.set(kind);
        self.url.set(url);
        self.key_from.set("env".to_owned());
        self.key_env.set(env);
        self.headers.set(headers);
        self.models.set(models);
        self.key.set(String::new());
        self.error.set(None);
        self.test.set(None);
        self.save.set(None);
        self.editing.set(true);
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
        let existing = self
            .store
            .borrow()
            .config()
            .and_then(|config| {
                path.iter()
                    .skip(1)
                    .try_fold(config, |at, part| at.get(part))
            })
            .cloned()
            .unwrap_or_else(|| serde_json::json!({}));
        let mut entry = existing.as_object().cloned().unwrap_or_default();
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
            let parsed: Vec<serde_json::Value> = self
                .models
                .get()
                .lines()
                .filter_map(|line| {
                    let mut parts = line.split('|').map(str::trim);
                    let id = parts.next().filter(|id| !id.is_empty())?;
                    let mut model = serde_json::json!({ "id": id });
                    if let Some(name) = parts.next().filter(|name| !name.is_empty()) {
                        model["name"] = serde_json::json!(name);
                    }
                    if let Some(context) = parts.next().and_then(|c| c.parse::<u64>().ok()) {
                        model["context"] = serde_json::json!(context);
                    }
                    Some(model)
                })
                .collect();
            put(&mut entry, "models", Some(serde_json::json!(parsed)));
        }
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
        self.editing.set(false);
    }

    fn delete(&self) {
        let id = self.id.get();
        let path = super::settings_data::provider_path(&id, self.registered.get());
        let path_refs: Vec<&str> = path.iter().map(String::as_str).collect();
        self.store.borrow_mut().config_set(&path_refs, None);
        self.store.borrow_mut().save_key(&id, None);
        self.editing.set(false);
    }

    fn view(&self) -> AnyElement {
        let this = self.clone();
        column()
            .gap(Size {
                width: 0.0,
                height: 10.0,
            })
            .child(show(
                {
                    let editing = self.editing.clone();
                    move || !editing.get()
                },
                {
                    let this = this.clone();
                    move || this.list()
                },
            ))
            .child(show(
                {
                    let editing = self.editing.clone();
                    move || editing.get()
                },
                {
                    let this = this.clone();
                    move || this.form()
                },
            ))
            .into_any()
    }

    fn list(&self) -> AnyElement {
        let this = self.clone();
        column()
            .gap(Size {
                width: 0.0,
                height: 8.0,
            })
            .child(
                row()
                    .align_items(Align::Center)
                    .child(label("Providers").weight(FontWeight::SEMI_BOLD))
                    .child(spacer().grow(1.0))
                    .child(button("Add provider").on_press({
                        let choosing = self.choosing.clone();
                        move || choosing.set(true)
                    })),
            )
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
            .child(this.groups())
            .child(this.acp_section())
            .child(note("Providers kage registers itself become usable with a key; edits to them are saved as overrides. Custom providers are saved whole under [providers.custom] in config.toml. Keys stay with the engine."))
            .into_any()
    }

    fn groups(&self) -> AnyElement {
        let this = self.clone();
        let mut list = column().gap(Size {
            width: 0.0,
            height: 8.0,
        });
        for (title, needs) in [("Ready", false), ("Needs a key", true)] {
            list = list.child(show(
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
                            .gap(Size {
                                width: 0.0,
                                height: 4.0,
                            })
                            .child(
                                label(move || format!("{title} \u{b7} {}", count()))
                                    .text_size(10.0)
                                    .weight(FontWeight::SEMI_BOLD)
                                    .text_color(ColorToken::TEXT_MUTED),
                            )
                            .child(for_each(rows, |row| row.id.clone(), {
                                let this = this.clone();
                                move |entry| this.row(entry)
                            }))
                    }
                },
            ));
        }
        list.into_any()
    }

    fn row(&self, entry: super::settings_data::ProviderRow) -> AnyElement {
        let this = self.clone();
        let protocol = entry.protocol.clone().unwrap_or_default();
        let has_protocol = entry.protocol.is_some();
        let meta = {
            let mut parts = Vec::new();
            if let Some(url) = &entry.base_url {
                parts.push(url.clone());
            }
            parts.push(match entry.models.len() {
                0 => "no models listed".to_owned(),
                1 => "1 model".to_owned(),
                n => format!("{n} models"),
            });
            if !entry.headers.is_empty() {
                parts.push(format!("headers: {}", entry.headers.join(", ")));
            }
            parts.join(" \u{b7} ")
        };
        let key_line = entry.key_line();
        let key_tone = Tone::key(&entry);
        let label_text = entry.label.clone();
        let custom = entry.custom;
        column()
            .gap(Size {
                width: 0.0,
                height: 2.0,
            })
            .width(pct(100.0))
            .padding(px(8.0))
            .corner_radius(6.0)
            .hover(|patch| patch.background(ColorToken::SURFACE_HOVER))
            .focusable()
            .accessible_label(label_text.clone())
            .on_press(move || this.open(entry.clone()))
            .child(
                row()
                    .gap(Size {
                        width: 6.0,
                        height: 0.0,
                    })
                    .align_items(Align::Center)
                    .child(label(label_text).weight(FontWeight::SEMI_BOLD))
                    .child(show(move || has_protocol, {
                        let protocol = protocol.clone();
                        move || small_badge(protocol.clone(), Tone::plain())
                    }))
                    .child(show(
                        move || custom,
                        || small_badge("config.toml".to_owned(), Tone::plain()),
                    ))
                    .child(spacer().grow(1.0))
                    .child(small_badge(key_line, key_tone)),
            )
            .child(
                label(meta)
                    .text_size(11.0)
                    .text_color(ColorToken::TEXT_MUTED),
            )
            .into_any()
    }

    fn chooser(&self) -> AnyElement {
        let this = self.clone();
        let snapshot = self.snapshot();
        let known: Vec<String> = self.detail_rows().into_iter().map(|row| row.id).collect();
        let mut chips = row().gap(Size {
            width: 6.0,
            height: 0.0,
        });
        for (id, key) in &snapshot.provider_keys {
            if known.contains(id) {
                continue;
            }
            let chip = super::settings_data::ProviderRow {
                id: id.clone(),
                label: key.name.clone().unwrap_or_else(|| id.clone()),
                protocol: None,
                base_url: None,
                key_env: Some(key.env.clone()),
                key_source: Some(key.source.clone()),
                headers: Vec::new(),
                models: Vec::new(),
                custom: false,
            };
            let open = this.clone();
            let name = key.name.clone().unwrap_or_else(|| id.clone());
            chips = chips.child(button(name).on_press(move || open.open(chip.clone())));
        }
        let open = this.clone();
        let cancel = self.choosing.clone();
        column()
            .gap(Size {
                width: 0.0,
                height: 6.0,
            })
            .child(
                row()
                    .align_items(Align::Center)
                    .gap(Size {
                        width: 8.0,
                        height: 0.0,
                    })
                    .child(label("Add provider").weight(FontWeight::SEMI_BOLD))
                    .child(spacer().grow(1.0))
                    .child(button("Cancel").on_press(move || cancel.set(false))),
            )
            .child(note("A provider kage knows: give it a key."))
            .child(chips)
            .child(
                button("Custom provider (OpenAI-compatible endpoint)").on_press(move || {
                    open.open(super::settings_data::ProviderRow {
                        id: String::new(),
                        label: String::new(),
                        protocol: None,
                        base_url: None,
                        key_env: None,
                        key_source: None,
                        headers: Vec::new(),
                        models: Vec::new(),
                        custom: true,
                    });
                }),
            )
            .into_any()
    }

    fn form(&self) -> AnyElement {
        let this = self.clone();
        let new = self.id.get().is_empty();
        let registered = self.registered.get();
        let id = self.id.get();
        let test = {
            let this = self.clone();
            move || {
                this.providers.read(|_| ());
                let Some(request) = this.test.get() else {
                    return label(String::new());
                };
                let text = match this.store.borrow().test_result(request) {
                    None => "Testing the connection\u{2026}".to_owned(),
                    Some(result) if result.ok => {
                        format!("Connected: {} models", result.models.len())
                    }
                    Some(result) => format!("Failed: {}", result.message),
                };
                label(text).text_size(11.0)
            }
        };
        let saved = {
            let this = self.clone();
            move || {
                this.providers.read(|_| ());
                let Some(request) = this.save.get() else {
                    return label(String::new());
                };
                let text = match this.store.borrow().write_outcome(request) {
                    None => "Saving\u{2026}".to_owned(),
                    Some(Ok(())) => "Saved.".to_owned(),
                    Some(Err(why)) => format!("Not saved: {why}"),
                };
                label(text).text_size(11.0)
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
                        label(if new {
                            "New provider".to_owned()
                        } else {
                            format!("Provider {id}")
                        })
                        .weight(FontWeight::SEMI_BOLD),
                    )
                    .child(spacer().grow(1.0))
                    .child(button("Back").on_press(move || back.set(false))),
            )
            .child(show(move || new, {
                let id = self.id.clone();
                move || {
                    settings_row(
                        "Name",
                        "The id in config.toml and model names.",
                        text_input(id.clone()),
                    )
                }
            }))
            .child(settings_row(
                "API protocol",
                "How the endpoint speaks.",
                row()
                    .gap(Size {
                        width: 6.0,
                        height: 0.0,
                    })
                    .child(segment("openai", self.kind.clone()))
                    .child(segment("anthropic", self.kind.clone()))
                    .child(segment("gemini", self.kind.clone())),
            ))
            .child(settings_row(
                "Base URL",
                "The endpoint root.",
                text_input(self.url.clone()),
            ))
            .child(settings_row(
                "Key source",
                "An environment variable, a key typed once, or none.",
                row()
                    .gap(Size {
                        width: 6.0,
                        height: 0.0,
                    })
                    .child(segment("env", key_from.clone()))
                    .child(segment("paste", key_from.clone()))
                    .child(segment("none", key_from)),
            ))
            .child(show(
                {
                    let this = this.clone();
                    move || this.key_from.get() == "env"
                },
                {
                    let env = self.key_env.clone();
                    move || {
                        settings_row(
                            "API key variable",
                            "Read from the engine's environment.",
                            text_input(env.clone()),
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
                            text_input(key.clone()).password(true),
                        )
                    }
                },
            ))
            .child(settings_row(
                "Headers",
                "One Name: value per line.",
                text_area(self.headers.clone()).min_lines(2),
            ))
            .child(show(move || !registered, {
                let models = self.models.clone();
                move || {
                    settings_row(
                        "Models",
                        "One per line: id | name | context.",
                        text_area(models.clone()).min_lines(2),
                    )
                }
            }))
            .child(show(
                {
                    let error = error.clone();
                    move || error.get().is_some()
                },
                move || {
                    label(error.get().unwrap_or_default())
                        .text_size(11.0)
                        .text_color(ColorToken::ERROR)
                },
            ))
            .child(test())
            .child(saved())
            .child(
                row()
                    .gap(Size {
                        width: 8.0,
                        height: 0.0,
                    })
                    .child(button("Test connection").on_press(do_test.clone()))
                    .child(button("Save").primary().on_press(do_save.clone()))
                    .child(show(move || !new, {
                        let do_delete = do_delete.clone();
                        move || {
                            let pressed = do_delete.clone();
                            button("Delete").on_press(pressed)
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
                            height: 4.0,
                        })
                        .child(
                            label(format!("ACP agents \u{b7} {count}"))
                                .text_size(10.0)
                                .weight(FontWeight::SEMI_BOLD)
                                .text_color(ColorToken::TEXT_MUTED),
                        )
                        .child(rows)
                }
            }))
            .child(show(
                {
                    let open = self.acp_open.clone();
                    move || open.get().is_some()
                },
                {
                    let this = this.clone();
                    move || this.acp_form()
                },
            ))
            .into_any()
    }

    fn acp_rows(&self) -> AnyElement {
        let this = self.clone();
        let agents = self.snapshot().acp.agents;
        let mut rows = column().gap(Size {
            width: 0.0,
            height: 4.0,
        });
        for (name, agent) in agents {
            let line = std::iter::once(agent.command.clone())
                .chain(agent.args.iter().cloned())
                .collect::<Vec<_>>()
                .join(" ");
            let open = this.acp_open.clone();
            let command = this.acp_command.clone();
            let args = this.acp_args.clone();
            let env = this.acp_env.clone();
            let id = name.clone();
            let set_command = agent.command.clone();
            let set_args = agent.args.join(" ");
            let set_env = agent
                .env
                .iter()
                .map(|(key, value)| format!("{key}={value}"))
                .collect::<Vec<_>>()
                .join("\n");
            rows = rows.child(
                row()
                    .width(pct(100.0))
                    .padding(px(6.0))
                    .corner_radius(6.0)
                    .hover(|patch| patch.background(ColorToken::SURFACE_HOVER))
                    .focusable()
                    .gap(Size {
                        width: 8.0,
                        height: 0.0,
                    })
                    .align_items(Align::Center)
                    .on_press(move || {
                        command.set(set_command.clone());
                        args.set(set_args.clone());
                        env.set(set_env.clone());
                        open.set(Some(id.clone()));
                    })
                    .child(label(format!("acp:{name}")).weight(FontWeight::SEMI_BOLD))
                    .child(
                        label(line)
                            .text_size(11.0)
                            .text_color(ColorToken::TEXT_MUTED),
                    ),
            );
        }
        rows.into_any()
    }

    fn acp_form(&self) -> AnyElement {
        let name = self.acp_open.get().unwrap_or_default();
        let save_name = self.acp_open.clone();
        let close_name = self.acp_open.clone();
        let command = self.acp_command.clone();
        let args = self.acp_args.clone();
        let env = self.acp_env.clone();
        let store = Rc::clone(&self.store);
        let delete_store = Rc::clone(&self.store);
        let delete_name = self.acp_open.clone();
        column()
            .gap(Size {
                width: 0.0,
                height: 6.0,
            })
            .padding(px(8.0))
            .border(1.0)
            .border_color(ColorToken::BORDER)
            .corner_radius(6.0)
            .child(label(format!("ACP agent {name}")).weight(FontWeight::SEMI_BOLD))
            .child(settings_row(
                "Command",
                "The executable.",
                text_input(command.clone()),
            ))
            .child(settings_row(
                "Args",
                "Separated by spaces.",
                text_input(args.clone()),
            ))
            .child(settings_row(
                "Env",
                "One KEY=value per line.",
                text_area(env.clone()).min_lines(2),
            ))
            .child(
                row()
                    .gap(Size {
                        width: 8.0,
                        height: 0.0,
                    })
                    .child(button("Save").primary().on_press({
                        let command = command.clone();
                        let args = args.clone();
                        let env = env.clone();
                        move || {
                            let env_map: std::collections::BTreeMap<String, String> = env
                                .get()
                                .lines()
                                .filter_map(|line| line.split_once('='))
                                .map(|(key, value)| {
                                    (key.trim().to_owned(), value.trim().to_owned())
                                })
                                .collect();
                            let entry = serde_json::json!({
                                "command": command.get(),
                                "args": args
                                    .get()
                                    .split_whitespace()
                                    .collect::<Vec<_>>(),
                                "env": env_map,
                            });
                            let agent = save_name.get().unwrap_or_default();
                            store
                                .borrow_mut()
                                .config_set(&["acp", "agents", &agent], Some(entry));
                        }
                    }))
                    .child(button("Delete").on_press(move || {
                        let agent = delete_name.get().unwrap_or_default();
                        delete_store
                            .borrow_mut()
                            .config_set(&["acp", "agents", &agent], None);
                    }))
                    .child(button("Cancel").on_press(move || close_name.set(None))),
            )
            .into_any()
    }
}

/// A one-of-N chip: accented when `selected` holds `value`, plain else,
/// and pressing it writes `value` into `selected`.
fn segment(value: &'static str, selected: RwSignal<String>) -> impl IntoElement {
    let chosen = selected.clone();
    let picked = selected.clone();
    let is_on = move || chosen.get() == value;
    button(value)
        .on_press(move || picked.set(value.to_owned()))
        .background(move || {
            ColorValue::from(if is_on() {
                ColorToken::SURFACE_HOVER
            } else {
                ColorToken::SURFACE
            })
        })
}

/// MCP Servers: the configured servers with their status, an editor for
/// each one, and the sampling switch.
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
    };

    let waiting = config_ready.clone();
    let ready = config_ready.clone();
    let mut content = column().gap(Size {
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
                let mut rows = column().gap(Size {
                    width: 0.0,
                    height: 6.0,
                });
                let list = servers.read(|servers| servers.clone());
                if list.is_empty() {
                    rows = rows.child(note("No MCP servers configured yet."));
                }
                for server in list {
                    let status = server
                        .status
                        .clone()
                        .unwrap_or_else(|| "status unknown".to_owned());
                    let open = handle.clone();
                    let entry = server.clone();
                    rows = rows.child(
                        column()
                            .width(pct(100.0))
                            .padding(px(6.0))
                            .corner_radius(6.0)
                            .hover(|patch| patch.background(ColorToken::SURFACE_HOVER))
                            .focusable()
                            .accessible_label(server.name.clone())
                            .on_press(move || open.open(&entry.name))
                            .child(
                                label(format!(
                                    "{} \u{b7} {} \u{b7} {}{}",
                                    server.name,
                                    server.transport,
                                    status,
                                    if server.disabled {
                                        " \u{b7} disabled"
                                    } else {
                                        ""
                                    }
                                ))
                                .weight(FontWeight::SEMI_BOLD),
                            )
                            .child(label(server.target).text_color(ColorToken::TEXT_MUTED)),
                    );
                }
                let add = handle.clone();
                rows.child(button("Add server").on_press(move || {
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
    let allow_sampling = store
        .borrow()
        .config()
        .and_then(|config| config.get("mcp"))
        .and_then(|mcp| mcp.get("allowSampling"))
        .and_then(serde_json::Value::as_bool)
        .unwrap_or(false);
    let sampling = RwSignal::new(allow_sampling);
    let store_sampling = Rc::clone(store);
    commit(sampling.clone(), move |on| {
        store_sampling
            .borrow_mut()
            .config_set(&["mcp", "allowSampling"], Some(serde_json::Value::from(on)));
    });
    content
        .child(separator())
        .child(checkbox(
            "Allow servers to sample on the default model",
            sampling,
        ))
        .into_any()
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
}

impl McpPanel {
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
        self.args.set(entry.args.join(" "));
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
        let id = self.name.get();
        let new = id.is_empty();
        let show_transport = self.transport.clone();
        let save_line = {
            let this = self.clone();
            move || {
                let Some(request) = this.save.get() else {
                    return label(String::new());
                };
                let text = match this.store.borrow().write_outcome(request) {
                    None => "Saving\u{2026}".to_owned(),
                    Some(Ok(())) => "Saved.".to_owned(),
                    Some(Err(why)) => format!("Not saved: {why}"),
                };
                label(text).text_size(11.0)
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
                    let args: Vec<&str> = args_text.split_whitespace().collect();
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
                this.editing.set(false);
            }
        };
        let do_delete = {
            let this = self.clone();
            move || {
                let name = this.name.get();
                this.store
                    .borrow_mut()
                    .config_set(&["mcp", "servers", &name], None);
                this.editing.set(false);
            }
        };
        let back = self.editing.clone();
        column()
            .gap(Size {
                width: 0.0,
                height: 6.0,
            })
            .padding(px(8.0))
            .border(1.0)
            .border_color(ColorToken::BORDER)
            .corner_radius(6.0)
            .child(
                row()
                    .align_items(Align::Center)
                    .child(
                        label(if new {
                            "New MCP server".to_owned()
                        } else {
                            format!("MCP server {id}")
                        })
                        .weight(FontWeight::SEMI_BOLD),
                    )
                    .child(spacer().grow(1.0))
                    .child(button("Back").on_press(move || back.set(false))),
            )
            .child(settings_row(
                "Name",
                "The key under [mcp.servers].",
                text_input(self.name.clone()),
            ))
            .child(settings_row(
                "Transport",
                "How the client reaches the server.",
                row()
                    .gap(Size {
                        width: 6.0,
                        height: 0.0,
                    })
                    .child(segment("stdio", self.transport.clone()))
                    .child(segment("http", self.transport.clone())),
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
                            .gap(Size {
                                width: 0.0,
                                height: 6.0,
                            })
                            .child(settings_row(
                                "Command",
                                "The executable that starts the server.",
                                text_input(command.clone()),
                            ))
                            .child(settings_row(
                                "Args",
                                "Separated by spaces.",
                                text_input(args.clone()),
                            ))
                            .child(settings_row(
                                "Env",
                                "One KEY=value per line.",
                                text_area(env.clone()).min_lines(2),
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
                            .gap(Size {
                                width: 0.0,
                                height: 6.0,
                            })
                            .child(settings_row(
                                "URL",
                                "The endpoint.",
                                text_input(url.clone()),
                            ))
                            .child(settings_row(
                                "Headers",
                                "One Name: value per line.",
                                text_area(headers.clone()).min_lines(2),
                            ))
                    }
                },
            ))
            .child(settings_row(
                "Disabled",
                "Configured but not started.",
                switch("disabled", self.disabled.clone()),
            ))
            .child(save_line())
            .child(
                row()
                    .gap(Size {
                        width: 8.0,
                        height: 0.0,
                    })
                    .child(button("Save").primary().on_press(do_save.clone()))
                    .child(show(move || !new, {
                        let do_delete = do_delete.clone();
                        move || {
                            let pressed = do_delete.clone();
                            button("Delete").on_press(pressed)
                        }
                    })),
            )
            .into_any()
    }
}

/// Permissions: the session's mode and the rules in the config snapshot,
/// edited in place.
///
/// A rule's default is one of three chips, each glob is a chip that removes
/// itself when pressed, a `+` opens a field that adds one, and the whole
/// rule can be removed. Every write goes through `_kage/config/set`.
fn permissions(
    store: &Rc<StoreCell>,
    mode: &RwSignal<Option<String>>,
    rules: &RwSignal<Vec<ToolRuleRow>>,
) -> AnyElement {
    let mut content = column().gap(Size {
        width: 0.0,
        height: 12.0,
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
        content = content.child(settings_row(
            "Permission mode",
            "Applies to the active session, or to the next one when none is open.",
            dropdown(
                move || choices.iter().map(|choice| choice.name.clone()).collect(),
                selected,
            ),
        ));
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
                .grow(1.0)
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

    let rules_view = {
        let store = Rc::clone(store);
        let rules = rules.clone();
        move || {
            let list = rules.read(|rules| rules.clone());
            let mut rows = column().gap(Size {
                width: 0.0,
                height: 8.0,
            });
            for rule in list {
                rows = rows.child(rule_row(&store, rule));
            }
            rows
        }
    };

    let mcp_rules = {
        let store = Rc::clone(store);
        let rules = rules.clone();
        move || {
            // MCP rules sit beside the tool rules in the same snapshot; the
            // bridge's tool rows carry only tools, so the config is read
            // here for the [permissions.mcp] entries.
            rules.read(|_| ());
            let config = store.borrow();
            let entries: Vec<(String, String)> = config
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
                .unwrap_or_default();
            let mut rows = column().gap(Size {
                width: 0.0,
                height: 4.0,
            });
            for (server, action) in entries {
                let store = Rc::clone(&store);
                let remove = server.clone();
                rows = rows.child(
                    row()
                        .gap(Size {
                            width: 8.0,
                            height: 0.0,
                        })
                        .align_items(Align::Center)
                        .child(
                            label(format!("mcp:{server} \u{b7} {action}"))
                                .text_color(ColorToken::TEXT_MUTED),
                        )
                        .child(spacer().grow(1.0))
                        .child(button("Remove").on_press(move || {
                            store
                                .borrow_mut()
                                .config_set(&["permissions", "mcp", &remove], None);
                        })),
                );
            }
            rows
        }
    };

    content
        .child(
            row()
                .align_items(Align::Center)
                .child(label("Tool rules").weight(FontWeight::SEMI_BOLD))
                .child(spacer().grow(1.0))
                .child(button("Add rule").on_press(add_button)),
        )
        .child(show(
            {
                let adding = adding.clone();
                move || adding.get()
            },
            move || row().child(make_field()),
        ))
        .child(rules_view())
        .child(mcp_rules())
        .child(note(
            "Rules are saved to config.toml under [permissions]. Deny beats allow, and the mode decides what no rule matches.",
        ))
        .into_any()
}

/// One tool rule row: its name, the default chips, the glob chips with a
/// `+` to add one, and a remove button.
fn rule_row(store: &Rc<StoreCell>, rule: ToolRuleRow) -> AnyElement {
    let tool = rule.tool.clone();
    let current = rule.default.clone();
    let mut defaults = row().gap(Size {
        width: 4.0,
        height: 0.0,
    });
    for action in super::settings_data::RULE_ACTIONS {
        let store = Rc::clone(store);
        let tool = tool.clone();
        let rule_now = rule.clone();
        let on = current == action || (current.is_empty() && action == "allow");
        defaults = defaults.child(
            panel()
                .padding_xy(Size {
                    width: 6.0,
                    height: 1.0,
                })
                .background(if on {
                    ColorToken::SURFACE_HOVER
                } else {
                    ColorToken::SURFACE
                })
                .border(1.0)
                .border_color(ColorToken::BORDER)
                .corner_radius(9.0)
                .focusable()
                .on_press(move || {
                    let mut next = rule_now.clone();
                    action.clone_into(&mut next.default);
                    write_rule(&store, &tool, &next);
                })
                .child(label(action).text_size(10.0).text_color(if on {
                    ColorToken::TEXT
                } else {
                    ColorToken::TEXT_MUTED
                })),
        );
    }

    let add_glob = RwSignal::new(None::<bool>);
    let glob_text = RwSignal::new(String::new());
    let mut globs = row().gap(Size {
        width: 4.0,
        height: 0.0,
    });
    for (deny, globs_list) in [(false, rule.allow.clone()), (true, rule.deny.clone())] {
        for glob in globs_list {
            let store = Rc::clone(store);
            let tool = tool.clone();
            let rule_now = rule.clone();
            let glob_to_remove = glob.clone();
            globs = globs.child(
                panel()
                    .padding_xy(Size {
                        width: 6.0,
                        height: 1.0,
                    })
                    .background(if deny {
                        ColorToken::ERROR_SURFACE
                    } else {
                        ColorToken::SURFACE_HOVER
                    })
                    .corner_radius(9.0)
                    .focusable()
                    .accessible_label(format!("Remove {glob}"))
                    .on_press(move || {
                        let mut next = rule_now.clone();
                        if deny {
                            next.deny.retain(|entry| entry != &glob_to_remove);
                        } else {
                            next.allow.retain(|entry| entry != &glob_to_remove);
                        }
                        write_rule(&store, &tool, &next);
                    })
                    .child(
                        label(format!("{glob} \u{d7}"))
                            .text_size(10.0)
                            .text_color(ColorToken::TEXT_MUTED),
                    ),
            );
        }
    }
    let add_allow = add_glob.clone();
    globs = globs.child(button("+").on_press(move || add_allow.set(Some(false))));
    let add_deny = add_glob.clone();
    globs = globs.child(
        button("-")
            .accessible_label("Add a deny glob")
            .on_press(move || add_deny.set(Some(true))),
    );

    let make_glob_field = {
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
                .grow(1.0)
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
        }
    };
    let remove_store = Rc::clone(store);
    let remove_tool = tool.clone();
    column()
        .gap(Size {
            width: 0.0,
            height: 4.0,
        })
        .padding(px(6.0))
        .corner_radius(6.0)
        .border(1.0)
        .border_color(ColorToken::BORDER)
        .child(
            row()
                .align_items(Align::Center)
                .gap(Size {
                    width: 8.0,
                    height: 0.0,
                })
                .child(
                    label(tool.clone())
                        .weight(FontWeight::SEMI_BOLD)
                        .text_color(ColorToken::TEXT),
                )
                .child(defaults)
                .child(spacer().grow(1.0))
                .child(button("Remove").on_press(move || {
                    remove_store
                        .borrow_mut()
                        .config_set(&["permissions", "tools", &remove_tool], None);
                })),
        )
        .child(globs)
        .child(show(
            move || add_glob.get().is_some(),
            move || row().child(make_glob_field()),
        ))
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
/// and capability grants, and an install field that reports its outcome.
fn plugins(
    store: &Rc<StoreCell>,
    plugin_dir: &RwSignal<Option<String>>,
    plugins: &RwSignal<Vec<PluginRow>>,
) -> AnyElement {
    let dir = plugin_dir.read(|dir| dir.clone()).unwrap_or_else(|| {
        std::path::Path::new(&crate::prefs::display_config_dir())
            .join("plugins")
            .to_string_lossy()
            .into_owned()
    });
    let source = RwSignal::new(String::new());
    let install_id = RwSignal::new(None::<u64>);
    let open_plugin = RwSignal::new(None::<String>);
    let store_install = Rc::clone(store);
    let install_source = source.clone();
    let install_outcome = install_id.clone();
    let outcome_store = Rc::clone(store);
    let plugins_tick = plugins.clone();

    let mut content = column().gap(Size {
        width: 0.0,
        height: 12.0,
    });
    content = content
        .child(settings_row(
            "Plugin directory",
            "Lua plugins load here at session start.",
            label(dir),
        ))
        .child(
            row()
                .gap(Size {
                    width: 8.0,
                    height: 0.0,
                })
                .align_items(Align::Center)
                .child(
                    text_input(source.clone())
                        .placeholder("https://\u{2026} or a local path")
                        .width(px(300.0)),
                )
                .child({
                    let store = Rc::clone(&store_install);
                    button("Install").on_press(move || {
                        let text = install_source.get();
                        if !text.trim().is_empty() {
                            let request = store.borrow_mut().install_plugin(&text, false);
                            install_outcome.set(Some(request));
                        }
                    })
                })
                .child(show(
                    {
                        let install_id = install_id.clone();
                        move || install_id.get().is_some()
                    },
                    {
                        let source = source.clone();
                        let install_id = install_id.clone();
                        move || {
                            button("Cancel").on_press({
                                let source = source.clone();
                                let install_id = install_id.clone();
                                move || {
                                    source.set(String::new());
                                    install_id.set(None);
                                }
                            })
                        }
                    },
                )),
        )
        .child(show(
            {
                let install_id = install_id.clone();
                move || install_id.get().is_some()
            },
            {
                let install_id = install_id.clone();
                move || {
                    plugins_tick.read(|_| ());
                    let Some(request) = install_id.get() else {
                        return label(String::new());
                    };
                    let text = match outcome_store.borrow().write_outcome(request) {
                        None => "Installing\u{2026}".to_owned(),
                        Some(Ok(())) => "Installed.".to_owned(),
                        Some(Err(why)) => format!("Not installed: {why}"),
                    };
                    label(text)
                        .text_size(11.0)
                        .text_color(ColorToken::TEXT_MUTED)
                }
            },
        ));

    // The plugin rows: name, version, load state, the grant chips and a
    // remove button. The grants open under the row.
    let rows_tick = plugins.clone();
    let list = move || {
        rows_tick.read(|_| ());
        let snapshot = store
            .borrow()
            .config()
            .map(super::settings_data::Snapshot::parse)
            .unwrap_or_default();
        let mut rows = column().gap(Size {
            width: 0.0,
            height: 6.0,
        });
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
            let open = open_plugin.clone();
            let open_name = name.clone();
            let expanded = open_plugin.get().as_deref() == Some(name.as_str());
            let mut line = row()
                .gap(Size {
                    width: 8.0,
                    height: 0.0,
                })
                .align_items(Align::Center)
                .child(
                    label(if version.is_empty() {
                        name.clone()
                    } else {
                        format!("{name} \u{b7} {version}")
                    })
                    .weight(FontWeight::SEMI_BOLD),
                );
            if from_registry {
                line = line.child(small_badge("kura".to_owned(), Tone::plain()));
            }
            line = line
                .child(spacer().grow(1.0))
                .child(switch("loads", switch_value.clone()))
                .child(
                    button(if expanded { "Hide" } else { "Grants" }).on_press(move || {
                        open.set(if expanded {
                            None
                        } else {
                            Some(open_name.clone())
                        });
                    }),
                );
            rows = rows.child(
                column()
                    .gap(Size {
                        width: 0.0,
                        height: 3.0,
                    })
                    .child(line)
                    .child(show(
                        move || expanded,
                        {
                            let toggle_store = Rc::clone(store);
                            let name = name.clone();
                            let grants = grants.clone();
                            move || {
                                let mut chips = row().gap(Size {
                                    width: 5.0,
                                    height: 0.0,
                                });
                                for cap in super::settings_data::CAPABILITIES {
                                    let granted = grants.iter().any(|have| have == cap);
                                    let write_store = Rc::clone(&toggle_store);
                                    let write_name = name.clone();
                                    let write_grants = grants.clone();
                                    chips = chips.child(
                                        panel()
                                            .padding_xy(Size {
                                                width: 6.0,
                                                height: 1.0,
                                            })
                                            .background(if granted {
                                                ColorToken::SURFACE_HOVER
                                            } else {
                                                ColorToken::SURFACE
                                            })
                                            .border(1.0)
                                            .border_color(ColorToken::BORDER)
                                            .corner_radius(9.0)
                                            .focusable()
                                            .on_press(move || {
                                                let mut next: Vec<String> = write_grants
                                                    .iter()
                                                    .filter(|have| *have != cap)
                                                    .cloned()
                                                    .collect();
                                                if !granted {
                                                    next.push(cap.to_owned());
                                                }
                                                let value = (!next.is_empty())
                                                    .then(|| serde_json::json!(next));
                                                write_store.borrow_mut().config_set(
                                                    &["plugins", "capabilities", &write_name],
                                                    value,
                                                );
                                            })
                                            .child(
                                                label(cap)
                                                    .text_size(9.5)
                                                    .text_color(if granted {
                                                        ColorToken::TEXT
                                                    } else {
                                                        ColorToken::TEXT_MUTED
                                                    }),
                                            ),
                                    );
                                }
                                let remove_store = Rc::clone(&toggle_store);
                                let remove_name = name.clone();
                                column()
                                    .gap(Size {
                                        width: 0.0,
                                        height: 4.0,
                                    })
                                    .child(
                                        label("Capabilities granted in config.toml. A plugin still asks for each one before it gets it.")
                                            .text_size(11.0)
                                            .text_color(ColorToken::TEXT_MUTED),
                                    )
                                    .child(chips)
                                    .child(
                                        button("Remove plugin").on_press(move || {
                                            remove_store.borrow_mut().remove_plugin(&remove_name);
                                        }),
                                    )
                            }
                        },
                    )),
            );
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
        rows
    };
    content.child(list()).into_any()
}

/// Connection: the link, the engine binary and the live status.
fn connection(store: &Rc<StoreCell>) -> AnyElement {
    let store_ref = store.borrow();
    let link_name = store_ref.link().name;
    let endpoint = store_ref.link().detail.clone();
    let status = store_ref.connect().label();
    let version = store_ref
        .state()
        .agent
        .as_ref()
        .and_then(|agent| agent.version.clone())
        .unwrap_or_else(|| "unknown".to_owned());
    let saved = store_ref.prefs().kage_path.clone();
    drop(store_ref);

    let engine = if link_name == "kage rpc" {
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
            "the browser's WebSocket link".to_owned()
        }
    } else {
        "\u{2014}".to_owned()
    };
    let path = RwSignal::new(saved.unwrap_or_default());
    let store_path = Rc::clone(store);
    let write_path = path.clone();
    column()
        .gap(Size {
            width: 0.0,
            height: 10.0,
        })
        .child(settings_row(
            "Connect with",
            "Chosen when the client starts.",
            label(link_name),
        ))
        .child(settings_row(
            "Status",
            "The last connection the transport reported.",
            label(status),
        ))
        .child(settings_row(
            "Engine",
            "The version the agent announced.",
            label(version),
        ))
        .child(settings_row(
            "Endpoint",
            "The token never appears here.",
            label(endpoint.clone()),
        ))
        .child(settings_row(
            "kage binary",
            "The engine this app spawns when none ships beside it.",
            label(engine),
        ))
        .child(settings_row(
            "Saved engine path",
            "Used on the next launch, then saved to preferences.",
            row()
                .gap(Size {
                    width: 8.0,
                    height: 0.0,
                })
                .child(text_input(path.clone()).width(px(260.0)))
                .child({
                    let store = Rc::clone(&store_path);
                    button("Save").on_press(move || {
                        let value = write_path.get();
                        let value = if value.trim().is_empty() {
                            None
                        } else {
                            Some(value)
                        };
                        let mut store = store.borrow_mut();
                        store.update_prefs(|prefs| prefs.kage_path = value);
                        crate::prefs::save(store.prefs());
                    })
                }),
        ))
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
                    .corner_radius(5.0)
                    .child(note(key).text_size(10.5)),
            );
        }
        table = table.child(
            row()
                .min_height(px(38.0))
                .padding_xy(Size {
                    width: 16.0,
                    height: 7.0,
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
            .child(settings_icon(Section::Archived.icon(), KAGE_FAINT))
            .child(
                label("Nothing archived. Archive a session from its \u{2026} menu.")
                    .text_size(13.0)
                    .text_color(KAGE_FAINT),
            )
            .into_any();
    }
    let mut rows = column().gap(Size {
        width: 0.0,
        height: 6.0,
    });
    for id in ids {
        let title = store
            .borrow()
            .session_title(&id)
            .unwrap_or("untitled session")
            .to_owned();
        let store = Rc::clone(store);
        let restore_id = id.clone();
        rows = rows.child(
            row()
                .gap(Size {
                    width: 8.0,
                    height: 0.0,
                })
                .align_items(Align::Center)
                .child(label(format!("{title} \u{b7} {id}")))
                .child(spacer())
                .child(button("Restore").on_press(move || {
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
    column()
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
                        .height(px(46.0))
                        .shrink(0.0),
                )
                .child(
                    column()
                        .child(
                            label("kage")
                                .text_size(18.0)
                                .weight(FontWeight::BOLD)
                                .text_color(KAGE_INK_STRONG),
                        )
                        .child(
                            note(format!(
                                "desktop {} \u{b7} engine {engine}",
                                env!("KAGE_VERSION")
                            ))
                            .text_size(13.0),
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
        )
        .into_any()
}
