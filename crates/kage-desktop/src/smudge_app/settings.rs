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

use smudge::core::theme::ColorValue;
use smudge::prelude::*;
use smudge::widgets::{checkbox, dropdown, switch};

use crate::prefs::Prefs;
use crate::store::Store;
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
            Section::Agents => "Agent and Sessions",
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
    /// Whether the preview splits into a dark and a light half, as System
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
        bg: Color::rgb(23, 21, 29),
        sidebar: Color::rgb(15, 14, 20),
        accent: Color::rgb(242, 166, 90),
    },
    ThemeSwatch {
        name: "kage-shadow",
        label: "kage shadow",
        dark: true,
        split: false,
        bg: Color::rgb(23, 21, 29),
        sidebar: Color::rgb(15, 14, 20),
        accent: Color::rgb(242, 166, 90),
    },
    ThemeSwatch {
        name: "kage-dawn",
        label: "kage dawn",
        dark: false,
        split: false,
        bg: Color::rgb(239, 236, 243),
        sidebar: Color::rgb(226, 222, 232),
        accent: Color::rgb(168, 88, 15),
    },
    ThemeSwatch {
        name: "kimi-dark",
        label: "Kimi dark",
        dark: true,
        split: false,
        bg: Color::rgb(18, 18, 18),
        sidebar: Color::rgb(13, 13, 13),
        accent: Color::rgb(26, 136, 255),
    },
    ThemeSwatch {
        name: "kimi-light",
        label: "Kimi light",
        dark: false,
        split: false,
        bg: Color::rgb(255, 255, 255),
        sidebar: Color::rgb(249, 251, 252),
        accent: Color::rgb(23, 131, 255),
    },
];

/// The two themes the System choice can draw on a desktop.
pub const SYSTEM_THEME_CHOICES: [&str; 2] = ["kage shadow", "kage dawn"];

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
pub const GENERAL_TOGGLES: [GeneralToggle; 7] = [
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
        label: "Vim mode",
        description: "Normal-mode motions over the transcript (j k gg G za / n), a : command line and a modeline. Esc leaves the composer.",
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

/// The vim rows, shown only when Vim mode is on.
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
        column()
            .width(px(900.0))
            .height(px(620.0))
            .max_width(pct(94.0))
            .max_height(pct(92.0))
            .background(ColorToken::SURFACE)
            .accessible_label("Settings")
            .border(1.0)
            .border_color(ColorToken::BORDER)
            .child(
                row()
                    .height(px(52.0))
                    .padding_xy(Size {
                        width: 20.0,
                        height: 0.0,
                    })
                    .align_items(Align::Center)
                    .gap(Size {
                        width: 8.0,
                        height: 0.0,
                    })
                    .child(label("Settings").weight(FontWeight::BOLD))
                    .child(spacer())
                    .child({
                        let close = close.clone();
                        button("Close").on_press(move || close.set(false))
                    }),
            )
            .child(separator())
            .child(
                row()
                    .grow(1.0)
                    .child(nav(&section, &handles))
                    .child(separator())
                    .child(page(&section, &handles)),
            )
    })
}

/// The nav column: one button per section, in order.
fn nav(section: &RwSignal<usize>, handles: &super::bridge::SettingsState) -> Element<Panel> {
    let mut nav = column()
        .width(px(200.0))
        .min_width(px(200.0))
        .padding(px(10.0))
        .gap(Size {
            width: 0.0,
            height: 3.0,
        })
        .background(ColorToken::SURFACE);
    let store = Rc::clone(&handles.store);
    for (index, entry) in Section::ALL.iter().enumerate() {
        let picked = section.clone();
        let store = Rc::clone(&store);
        let selected = section.clone();
        let is_selected = selected.clone();
        nav = nav.child(
            button(entry.label())
                .width(pct(100.0))
                .background(move || {
                    ColorValue::from(if is_selected.get() == index {
                        ColorToken::SURFACE_SELECTED
                    } else {
                        ColorToken::SURFACE
                    })
                })
                .on_press(move || {
                    let section = Section::at(index);
                    if section.reads_config() {
                        let mut store = store.borrow_mut();
                        store.ask_config();
                        store.ask_models();
                        store.ask_engine_options();
                    }
                    picked.set(index);
                }),
        );
    }
    nav
}

/// The page column: one section at a time, scrolling on its own.
///
/// The `show` condition reads the section signal, so a nav press rebuilds
/// just the page while the nav and the dialog chrome stay mounted.
fn page(section: &RwSignal<usize>, handles: &super::bridge::SettingsState) -> Element<ScrollView> {
    let visible = section.clone();
    let build_index = section.clone();
    let handles = handles.clone();
    scroll(
        show(
            move || visible.get() < Section::ALL.len(),
            move || {
                let index = build_index.get();
                page_content(index, &handles)
            },
        )
        .padding(px(24.0))
        .column()
        .gap(Size {
            width: 0.0,
            height: 14.0,
        }),
    )
    .grow(1.0)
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
            height: 14.0,
        })
        .child(
            label(section.label())
                .weight(FontWeight::BOLD)
                .text_size(18.0),
        )
        .child(separator())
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

/// A labeled row: the name and control in two grid cells.
fn settings_row(
    name: impl Into<String>,
    hint: impl Into<String>,
    control: impl IntoElement,
) -> Element<Panel> {
    column().child(
        grid([Track::Px(200.0), Track::Fr(1.0)])
            .gap(Size {
                width: 12.0,
                height: 4.0,
            })
            .child(
                column()
                    .child(label(name.into()))
                    .child(label(hint.into()).text_color(ColorToken::TEXT_MUTED)),
            )
            .child(control),
    )
}

/// One half of a theme preview: a sidebar strip, the main surface and a
/// small accent bar, as the egui card painted.
fn swatch_half(swatch: ThemeSwatch) -> impl IntoElement {
    row()
        .grow(1.0)
        .height(pct(100.0))
        .child(
            panel()
                .width(px(18.0))
                .height(pct(100.0))
                .background(swatch.sidebar),
        )
        .child(
            panel()
                .row()
                .grow(1.0)
                .height(pct(100.0))
                .align_items(Align::Center)
                .justify_content(Justify::Center)
                .background(swatch.bg)
                .child(
                    panel()
                        .width(px(30.0))
                        .height(px(7.0))
                        .background(swatch.accent)
                        .corner_radius(3.5),
                ),
        )
}

/// The preview inside one theme card. System splits into the two kage
/// surfaces; every other card shows its own surface.
fn swatch_preview(swatch: ThemeSwatch) -> impl IntoElement {
    let mut preview = row()
        .width(pct(100.0))
        .height(px(44.0))
        .corner_radius(6.0)
        .clip(true);
    if swatch.split {
        preview = preview
            .child(swatch_half(THEME_SWATCHES[1]))
            .child(swatch_half(THEME_SWATCHES[2]));
    } else {
        preview = preview.child(swatch_half(swatch));
    }
    preview
}

/// One theme card: a preview over its label, outlined in the accent while
/// it is the stored choice.
fn theme_card(swatch: ThemeSwatch, index: usize, theme: RwSignal<usize>) -> impl IntoElement {
    let picked = theme.clone();
    let selected = theme.clone();
    panel()
        .column()
        .width(px(120.0))
        .padding(px(6.0))
        .gap(Size {
            width: 0.0,
            height: 4.0,
        })
        .background(ColorToken::SURFACE)
        .border(1.5)
        .border_color(move || {
            ColorValue::from(if selected.get() == index {
                ColorToken::ACCENT
            } else {
                ColorToken::BORDER
            })
        })
        .corner_radius(8.0)
        .focusable()
        .accessible_label(swatch.label)
        .on_press(move || picked.set(index))
        .child(swatch_preview(swatch))
        .child(
            label(swatch.label)
                .text_size(11.0)
                .text_color(ColorToken::TEXT),
        )
}

/// General: theme cards, the two System picks and the app's chat toggles.
fn general(
    store: &Rc<RefCell<Store>>,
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

    let mut cards = row().gap(Size {
        width: 8.0,
        height: 0.0,
    });
    for (index, swatch) in THEME_SWATCHES.iter().copied().enumerate() {
        cards = cards.child(theme_card(swatch, index, theme.clone()));
    }

    let mut toggles = column().gap(Size {
        width: 0.0,
        height: 6.0,
    });
    for spec in GENERAL_TOGGLES {
        let toggle = RwSignal::new(toggle_value(&prefs, spec.label));
        let toggle_read = toggle.clone();
        let store = Rc::clone(store);
        commit(toggle_read, move |value| {
            let mut store = store.borrow_mut();
            store.update_prefs(|prefs| set_toggle_value(prefs, spec.label, value));
            crate::prefs::save(store.prefs());
        });
        toggles = toggles.child(
            column()
                .gap(Size {
                    width: 0.0,
                    height: 2.0,
                })
                .child(switch(spec.label, toggle))
                .child(
                    label(spec.description)
                        .text_size(11.0)
                        .text_color(ColorToken::TEXT_MUTED),
                ),
        );
    }

    let dark_choice = system_dark.clone();
    let light_choice = system_light.clone();
    column()
        .gap(Size {
            width: 0.0,
            height: 12.0,
        })
        .child(label("Appearance").weight(FontWeight::SEMI_BOLD))
        .child(cards)
        .child(settings_row(
            "System on a dark desktop",
            "The theme System draws when the desktop is dark.",
            dropdown(
                || {
                    SYSTEM_THEME_CHOICES
                        .iter()
                        .map(|name| (*name).to_owned())
                        .collect()
                },
                dark_choice,
            )
            .accessible_label("System on a dark desktop"),
        ))
        .child(settings_row(
            "System on a light desktop",
            "The theme System draws when the desktop is light.",
            dropdown(
                || {
                    SYSTEM_THEME_CHOICES
                        .iter()
                        .map(|name| (*name).to_owned())
                        .collect()
                },
                light_choice,
            )
            .accessible_label("System on a light desktop"),
        ))
        .child(label("Input and chat").weight(FontWeight::SEMI_BOLD))
        .child(toggles)
        .into_any()
}

/// Agent and Sessions: the engine's options, each written back on change.
///
/// The rows read the options signal, so a fresh answer from the engine
/// redraws the page. Each row is keyed by name so a value updates in place.
fn agents(store: &Rc<RefCell<Store>>, options: &RwSignal<Vec<OptionRow>>) -> AnyElement {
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
fn option_row(store: &Rc<RefCell<Store>>, option: OptionRow) -> Element<Panel> {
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

/// Model Providers: the providers `models()` reports and a key field saved
/// through `save_key`.
fn providers(store: &Rc<RefCell<Store>>, providers: &RwSignal<Vec<ProviderRow>>) -> AnyElement {
    let waiting = providers.clone();
    let build_condition = providers.clone();
    let build_rows = providers.clone();
    let store = Rc::clone(store);
    column()
        .child(show(
            move || waiting.read(|providers| providers.is_empty()),
            || note("No providers reported yet. Open a connection and the engine will list them."),
        ))
        .child(show(
            move || !build_condition.read(|providers| providers.is_empty()),
            move || {
                let mut rows = column().gap(Size {
                    width: 0.0,
                    height: 8.0,
                });
                for provider in build_rows.read(|providers| providers.clone()) {
                    let key = RwSignal::new(String::new());
                    let store = Rc::clone(&store);
                    let id = provider.id.clone();
                    rows = rows.child(
                        column()
                            .child(
                                label(format!(
                                    "{} \u{b7} {} models",
                                    provider.name, provider.model_count
                                ))
                                .weight(FontWeight::SEMI_BOLD),
                            )
                            .child(label(id.clone()).text_color(ColorToken::TEXT_MUTED))
                            .child(
                                row()
                                    .gap(Size {
                                        width: 8.0,
                                        height: 0.0,
                                    })
                                    .child(text_input(key.clone()).password(true).width(px(240.0)))
                                    .child({
                                        let store = Rc::clone(&store);
                                        let id = id.clone();
                                        button("Save key").on_press(move || {
                                            let value = key.get();
                                            let key = if value.trim().is_empty() {
                                                None
                                            } else {
                                                Some(value)
                                            };
                                            store.borrow_mut().save_key(&id, key);
                                        })
                                    }),
                            ),
                    );
                }
                column()
                    .child(note(
                        "Keys are saved in the engine's credential store, not in this client's settings.",
                    ))
                    .child(rows)
            },
        ))
        .into_any()
}

/// MCP Servers: configured names and the status the session reported.
fn mcp(
    store: &Rc<RefCell<Store>>,
    config_ready: &RwSignal<bool>,
    servers: &RwSignal<Vec<McpRow>>,
) -> AnyElement {
    let waiting = config_ready.clone();
    let empty = servers.clone();
    let build_waiting = config_ready.clone();
    let build_empty = servers.clone();
    let build_servers = servers.clone();
    let mut content = column().gap(Size {
        width: 0.0,
        height: 8.0,
    });
    content = content.child(show(
        move || !waiting.get(),
        || note("Reading the engine's configuration\u{2026}"),
    ));
    content = content.child(show(
        move || build_waiting.get() && empty.read(|servers| servers.is_empty()),
        || note("No MCP servers configured yet."),
    ));
    content = content.child(show(
        move || !build_empty.read(|servers| servers.is_empty()),
        move || {
            let mut rows = column().gap(Size {
                width: 0.0,
                height: 6.0,
            });
            for server in build_servers.read(|servers| servers.clone()) {
                let status = server.status.unwrap_or_else(|| "status unknown".to_owned());
                rows = rows.child(
                    column()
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
            rows
        },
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

/// Permissions: the session's mode and the rules in the config snapshot.
fn permissions(
    store: &Rc<RefCell<Store>>,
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
    let configured = rules.read(|rules| !rules.is_empty());
    if !configured {
        content = content.child(note("No tool rules configured."));
    } else {
        let mut rows = column().gap(Size {
            width: 0.0,
            height: 6.0,
        });
        for rule in rules.read(|rules| rules.clone()) {
            rows = rows.child(
                column()
                    .child(
                        label(format!("{} \u{b7} {}", rule.tool, rule.default))
                            .weight(FontWeight::SEMI_BOLD),
                    )
                    .child(
                        label(format!(
                            "allow: {}    deny: {}",
                            rule.allow.join(", "),
                            rule.deny.join(", ")
                        ))
                        .text_color(ColorToken::TEXT_MUTED),
                    ),
            );
        }
        content = content
            .child(label("Tool rules").weight(FontWeight::SEMI_BOLD))
            .child(rows);
    }
    content.child(note(
        "Rules are saved to config.toml under [permissions]. Deny beats allow, and the mode decides what no rule matches.",
    )).into_any()
}

/// The config option with `id`, when the store has one.
fn options_for(
    store: &Rc<RefCell<Store>>,
    id: &str,
) -> Option<kage_client::wire::SessionConfigOption> {
    store.borrow().composer_option(id)
}

/// Plugins: the directory, installed names and the grants in config.toml.
fn plugins(
    store: &Rc<RefCell<Store>>,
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
    let store_install = Rc::clone(store);
    let install_source = source.clone();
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
                        let source = install_source.get();
                        if !source.trim().is_empty() {
                            store.borrow_mut().install_plugin(&source, false);
                        }
                    })
                }),
        );
    if plugins.read(|plugins| plugins.is_empty()) {
        return content.child(note("No plugins configured.")).into_any();
    }
    let mut rows = column().gap(Size {
        width: 0.0,
        height: 6.0,
    });
    for plugin in plugins.read(|plugins| plugins.clone()) {
        let store = Rc::clone(store);
        rows = rows.child(
            row()
                .gap(Size {
                    width: 10.0,
                    height: 0.0,
                })
                .align_items(Align::Center)
                .child(label(format!(
                    "{} \u{b7} {} \u{b7} {}",
                    plugin.name,
                    match plugin.enabled {
                        Some(true) => "loads",
                        Some(false) => "disabled",
                        None => "not installed",
                    },
                    if plugin.grants.is_empty() {
                        "no grants".to_owned()
                    } else {
                        plugin.grants.join(", ")
                    }
                )))
                .child({
                    let name = plugin.name.clone();
                    button("Remove").on_press(move || {
                        store.borrow_mut().remove_plugin(&name);
                    })
                }),
        );
    }
    content.child(rows).into_any()
}

/// Connection: the link, the engine binary and the live status.
fn connection(store: &Rc<RefCell<Store>>) -> AnyElement {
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

/// Keyboard: the bindings as labeled rows.
fn keyboard(store: &Rc<RefCell<Store>>) -> AnyElement {
    let enter_sends = store.borrow().prefs().enter_sends;
    let vim = store.borrow().prefs().vim;
    let mut content = column().gap(Size {
        width: 0.0,
        height: 12.0,
    });
    content = content
        .child(label("Shortcuts").weight(FontWeight::SEMI_BOLD))
        .child(shortcut_rows(&SHORTCUTS));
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
    content = content
        .child(label("Composer").weight(FontWeight::SEMI_BOLD))
        .child(shortcut_rows(&composer));
    if vim {
        content = content
            .child(label("Vim mode (on)").weight(FontWeight::SEMI_BOLD))
            .child(shortcut_rows(&VIM_SHORTCUTS));
    } else {
        content = content.child(note("Vim mode is off; turn it on under General."));
    }
    content.into_any()
}

/// One table of bindings, as labeled rows when a table is impractical.
fn shortcut_rows(rows: &[Shortcut]) -> impl IntoElement {
    let mut table = grid([Track::Px(280.0), Track::Fr(1.0)]).gap(Size {
        width: 10.0,
        height: 4.0,
    });
    for row in rows {
        table = table
            .child(label(row.label))
            .child(label(row.keys).text_color(ColorToken::TEXT_MUTED));
    }
    table
}

/// Archived Sessions: every archived id with a Restore button.
fn archived(store: &Rc<RefCell<Store>>) -> AnyElement {
    let ids: Vec<String> = store.borrow().prefs().archived.iter().cloned().collect();
    if ids.is_empty() {
        return note("Nothing archived. Archive a session from its \u{2026} menu.").into_any();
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
fn about(store: &Rc<RefCell<Store>>) -> AnyElement {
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
    column()
        .gap(Size {
            width: 0.0,
            height: 10.0,
        })
        .child(label("kage").text_size(22.0).weight(FontWeight::BOLD))
        .child(settings_row(
            "Desktop",
            "This client.",
            label(env!("KAGE_VERSION")),
        ))
        .child(settings_row(
            "Engine",
            "Reported by the agent.",
            label(engine),
        ))
        .child(settings_row(
            "Protocol",
            "The Agent Client Protocol.",
            label(protocol),
        ))
        .child(settings_row(
            "Compatibility",
            "What the initialize answer passed.",
            label(if gate.is_empty() {
                "ok".to_owned()
            } else {
                gate
            }),
        ))
        .into_any()
}
