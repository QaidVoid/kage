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
use crate::themes;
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

/// The theme choices the General page offers: System, then the two bundled
/// kage themes. The engine's user themes are not a smudge palette, so they
/// are shown on the Model Providers page only when the engine names them.
#[must_use]
pub fn theme_choices() -> [String; 3] {
    [
        ThemeChoice::System.label(),
        themes::label("kage-shadow"),
        themes::label("kage-dawn"),
    ]
}

/// The stored names of the theme choices, in the same order.
#[must_use]
pub fn theme_names() -> [String; 3] {
    [
        String::from("system"),
        String::from("kage-shadow"),
        String::from("kage-dawn"),
    ]
}

/// The selected theme's index, so a stored name maps onto the dropdown.
#[must_use]
pub fn theme_index(choice: &ThemeChoice) -> usize {
    match choice {
        ThemeChoice::System => 0,
        ThemeChoice::Named(name) if name == "kage-dawn" => 2,
        ThemeChoice::Named(_) => 1,
    }
}

/// The stored theme choice for a dropdown index.
#[must_use]
pub fn theme_choice(index: usize) -> ThemeChoice {
    match index.min(2) {
        0 => ThemeChoice::System,
        1 => ThemeChoice::Named(String::from("kage-shadow")),
        _ => ThemeChoice::Named(String::from("kage-dawn")),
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
        Section::General => general(store).into_any(),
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

/// General: theme, Enter-to-send and the app's chat toggles.
fn general(store: &Rc<RefCell<Store>>) -> AnyElement {
    let prefs = store.borrow().prefs().clone();
    let theme = RwSignal::new(theme_index(&prefs.theme));
    let store_theme = Rc::clone(store);
    commit(theme.clone(), move |index| {
        let mut store = store_theme.borrow_mut();
        store.update_prefs(|prefs| prefs.theme = theme_choice(index));
        crate::prefs::save(store.prefs());
    });

    let mut toggles = column().gap(Size {
        width: 0.0,
        height: 6.0,
    });
    let flips: [(&str, bool, fn(&mut Prefs, bool)); 7] = [
        ("Enter sends", prefs.enter_sends, |prefs, on| {
            prefs.enter_sends = on;
        }),
        ("Smooth streaming", prefs.smooth_stream, |prefs, on| {
            prefs.smooth_stream = on;
        }),
        ("Turn timeline rail", prefs.rail, |prefs, on| {
            prefs.rail = on;
        }),
        ("Context gauge", prefs.fuel, |prefs, on| {
            prefs.fuel = on;
        }),
        ("Swarm constellation", prefs.constellation, |prefs, on| {
            prefs.constellation = on;
        }),
        (
            "Group sessions by project",
            prefs.group_by_project,
            |prefs, on| {
                prefs.group_by_project = on;
            },
        ),
        ("Vim mode", prefs.vim, |prefs, on| {
            prefs.vim = on;
        }),
    ];
    for (name, on, write) in flips {
        let toggle = RwSignal::new(on);
        let toggle_read = toggle.clone();
        let store = Rc::clone(store);
        commit(toggle_read, move |value| {
            let mut store = store.borrow_mut();
            store.update_prefs(|prefs| write(prefs, value));
            crate::prefs::save(store.prefs());
        });
        toggles = toggles.child(switch(name, toggle));
    }

    column()
        .gap(Size {
            width: 0.0,
            height: 12.0,
        })
        .child(label("Appearance").weight(FontWeight::SEMI_BOLD))
        .child(settings_row(
            "Theme",
            "System follows the desktop; the two kage palettes are fixed.",
            dropdown(|| theme_choices().to_vec(), theme.clone()),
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
            || note("Reading the engine's options…"),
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
                                    "{} · {} models",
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
        || note("Reading the engine's configuration…"),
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
                                "{} · {} · {}{}",
                                server.name,
                                server.transport,
                                status,
                                if server.disabled { " · disabled" } else { "" }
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
                        label(format!("{} · {}", rule.tool, rule.default))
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
                        .placeholder("https://… or a local path")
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
                    "{} · {} · {}",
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
        "—".to_owned()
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
        return note("Nothing archived. Archive a session from its … menu.").into_any();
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
                .child(label(format!("{title} · {id}")))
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
    let gate = store_ref.gate().lines().join(" · ");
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
