//! The command palette over the shell's actions, the agent's commands and
//! the session directory.
//!
//! The pure helpers here name the rows, narrow them by a query and step the
//! highlighted row. The smudge view binds those helpers to the palette's
//! signals: the query field filters, the arrow keys move the highlight,
//! Enter runs the highlighted row and Escape closes the modal. Running a
//! row writes the store or the panel signals the action needs.
//!
//! The row list is a live `for_each`, so typing narrows it and the arrow
//! keys move both the fill and the scroll without reopening the palette.

use std::cell::RefCell;
use std::rc::Rc;

use smudge::core::element::Value;
use smudge::core::element::{Layer, Placement};
use smudge::core::geometry::Rect;
use smudge::core::input::{Handled, Key, KeyEvent};
use smudge::core::semantics::Role;
use smudge::core::style::Edges;
use smudge::core::theme::ColorValue;
use smudge::core::window::Cursor;
use smudge::prelude::*;

use super::brand;
use super::bridge::{AppState, PaletteAction, PaletteCommand, palette_commands};
use crate::store::Store;

/// The width of the palette card.
pub const CARD_W: f32 = 620.0;
/// The highest the card grows, leaving room for the footer and the edges.
pub const CARD_MAX_H: f32 = 520.0;
/// The height of the search row.
pub const SEARCH_H: f32 = 56.0;
/// The tallest the list viewport grows: the card's cap minus the search
/// row, the footer and the two separators. A short window shrinks it, so
/// the footer always stays on screen below the clipped rows.
pub const LIST_H: f32 = 428.0;
/// The share of the window's height above the card.
pub const TOP_SHARE: f32 = 0.12;
/// The gap the card keeps from the window's bottom edge.
pub const EDGE: f32 = 16.0;
/// The height of the footer row.
pub const FOOTER_H: f32 = 34.0;
/// The hint text shown in the empty search field.
pub const SEARCH_PLACEHOLDER: &str = "Run a command or switch session";
/// The label of the command section.
pub const COMMANDS_TITLE: &str = "COMMANDS";
/// The label of the session section for an empty query.
pub const RECENT_TITLE: &str = "RECENT SESSIONS";
/// The label of the session section for a typed query.
pub const SESSIONS_TITLE: &str = "SESSIONS";
/// The text shown when no row matches the query.
pub const EMPTY_TEXT: &str = "Nothing matches";
/// The three hints in the footer, as key cap and word pairs.
pub const FOOTER_HINTS: [(&str, &str); 3] = [
    ("\u{2191}\u{2193}", "move"),
    ("Enter", "run"),
    ("Esc", "close"),
];
/// The kind word an agent command row carries.
pub const COMMAND_BADGE: &str = "command";
/// The kind word a session row the connection holds open carries.
pub const SESSION_BADGE: &str = "session";
/// The kind word a session row known only from the directory carries.
pub const RECORDED_BADGE: &str = "recorded";

/// The footer text as one line, for a screen reader and for tests.
#[must_use]
pub fn footer_text() -> String {
    FOOTER_HINTS
        .iter()
        .map(|(key, word)| format!("{key} {word}"))
        .collect::<Vec<_>>()
        .join("  ")
}

/// One row the palette lists: an app command, an agent command or a
/// session to follow.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PaletteRow {
    /// An app command.
    Command(PaletteCommand),
    /// An agent command, run by seeding the composer with `/<name> `.
    AgentCommand {
        /// The command name, without the leading slash.
        name: String,
        /// What the agent described the command as.
        description: String,
    },
    /// A session row: its id, the text shown for it and whether the
    /// connection holds it open.
    Session {
        id: String,
        label: String,
        open: bool,
    },
}

impl PaletteRow {
    /// The text the row shows and the query narrows over.
    #[must_use]
    pub fn label(&self) -> String {
        match self {
            Self::Command(command) => command.label.to_owned(),
            Self::AgentCommand { name, .. } => format!("/{name}"),
            Self::Session { label, .. } => label.clone(),
        }
    }

    /// The keycap text at the row's end, when it has one.
    #[must_use]
    pub fn keys(&self) -> Option<&'static str> {
        match self {
            Self::Command(command) => command.keys,
            Self::AgentCommand { .. } | Self::Session { .. } => None,
        }
    }

    /// The kind word the row carries when it has no keycap. App commands
    /// carry nothing: the reference leaves those rows bare.
    #[must_use]
    pub fn badge(&self) -> Option<&'static str> {
        match self {
            Self::Command(_) => None,
            Self::AgentCommand { .. } => Some(COMMAND_BADGE),
            Self::Session { open: true, .. } => Some(SESSION_BADGE),
            Self::Session { open: false, .. } => Some(RECORDED_BADGE),
        }
    }

    /// The detail line under the label, when the row has one.
    #[must_use]
    pub fn detail(&self) -> String {
        match self {
            Self::Command(_) => String::new(),
            Self::AgentCommand { description, .. } => description.clone(),
            Self::Session { id, .. } => id.clone(),
        }
    }

    /// The icon the row leads with, as a brand icon name.
    #[must_use]
    pub fn icon(&self) -> &'static str {
        match self {
            Self::Command(command) => match command.action {
                PaletteAction::NewSession => "square-pen",
                PaletteAction::Swarm => "waypoints",
                PaletteAction::Plan => "list-todo",
                PaletteAction::Goal => "target",
                PaletteAction::Workbench => "panel-right",
                PaletteAction::Sidebar => "panel-left",
                PaletteAction::Agents => "users",
                PaletteAction::Changes => "file-diff",
                PaletteAction::Settings => "settings",
                PaletteAction::Theme => "moon",
            },
            Self::AgentCommand { .. } => "slash",
            Self::Session { .. } => "message-square",
        }
    }

    /// A stable identity across list rebuilds, for the live list's keys.
    #[must_use]
    fn key(&self) -> String {
        match self {
            Self::Command(command) => format!("command:{}", command.label),
            Self::AgentCommand { name, .. } => format!("agent:{name}"),
            Self::Session { id, .. } => format!("session:{id}"),
        }
    }
}

/// One entry of the live list: a section title or a row with its index
/// among the rows.
#[derive(Debug, Clone, PartialEq, Eq)]
enum PaletteItem {
    Section { title: &'static str, first: bool },
    Row { index: usize, row: PaletteRow },
}

impl PaletteItem {
    fn key(&self) -> String {
        match self {
            Self::Section { title, first } => format!("section:{title}:{first}"),
            Self::Row { index, row } => format!("{}:{index}", row.key()),
        }
    }
}

/// The rows for the palette's state, in display order: the app commands,
/// the agent's commands, then the sessions whose label or id matches
/// `query`.
#[must_use]
pub fn palette_rows(
    commands: &[PaletteCommand],
    agent_commands: &[serde_json::Value],
    sessions: &[(String, String, bool)],
    query: &str,
) -> Vec<PaletteRow> {
    let needle = query.trim().to_lowercase();
    let mut rows: Vec<PaletteRow> = commands
        .iter()
        .filter(|command| needle.is_empty() || command.label.to_lowercase().contains(&needle))
        .cloned()
        .map(PaletteRow::Command)
        .collect();
    for command in agent_commands {
        let Some(name) = command.get("name").and_then(serde_json::Value::as_str) else {
            continue;
        };
        let description = command
            .get("description")
            .and_then(serde_json::Value::as_str)
            .unwrap_or_default();
        if needle.is_empty()
            || name.to_lowercase().contains(&needle)
            || description.to_lowercase().contains(&needle)
        {
            rows.push(PaletteRow::AgentCommand {
                name: name.to_owned(),
                description: description.to_owned(),
            });
        }
    }
    for (id, label, open) in sessions {
        if needle.is_empty()
            || label.to_lowercase().contains(&needle)
            || id.to_lowercase().contains(&needle)
        {
            rows.push(PaletteRow::Session {
                id: id.clone(),
                label: label.clone(),
                open: *open,
            });
        }
    }
    rows
}

/// The section title for a row at `index`, given where sessions start.
#[must_use]
pub fn section_title(
    index: usize,
    session_start: Option<usize>,
    query: &str,
) -> Option<&'static str> {
    if session_start == Some(index) {
        Some(if query.trim().is_empty() {
            RECENT_TITLE
        } else {
            SESSIONS_TITLE
        })
    } else if index == 0 {
        Some(COMMANDS_TITLE)
    } else {
        None
    }
}

/// Steps the highlighted row by `delta`, wrapping at both ends.
///
/// An empty list has no highlight, so it returns zero. A backward step
/// from the first row wraps to the last and a forward step from the last
/// wraps to the first.
#[must_use]
pub fn step_highlight(current: usize, total: usize, delta: isize) -> usize {
    if total == 0 {
        return 0;
    }
    let total = total as isize;
    (((current as isize + delta) % total + total) % total) as usize
}

/// The row index `Enter` runs, clamped to the current row count.
#[must_use]
pub fn highlighted(current: usize, total: usize) -> Option<usize> {
    // `then`, not `then_some`: the argument must not run when there is no
    // row, or `total - 1` underflows on an empty list.
    (total > 0).then(|| current.min(total - 1))
}

/// The sessions the palette offers, oldest first: id, display title and
/// whether the connection holds the session open.
#[must_use]
pub fn session_rows(store: &Store) -> Vec<(String, String, bool)> {
    let state = store.state();
    let mut rows: Vec<(String, String, bool)> = state
        .sessions
        .values()
        .filter(|session| session.parent.is_none())
        .map(|session| (session.id.clone(), store.display_title(&session.id), true))
        .collect();
    for info in &state.directory {
        if !state.sessions.contains_key(&info.session_id) {
            let label = info
                .title
                .clone()
                .unwrap_or_else(|| "untitled session".to_owned());
            rows.push((info.session_id.clone(), label, false));
        }
    }
    rows
}

/// Runs one palette row against `state`, closing the palette first.
fn run_row(state: &Rc<AppState>, row: &PaletteRow, session_rows: &[(String, String, bool)]) {
    state.palette_open.set(false);
    match row {
        PaletteRow::Command(command) => match command.action {
            PaletteAction::NewSession => super::sidebar::open_new_session(state, None),
            PaletteAction::Swarm => {
                let on = !state.store.borrow().swarm_on();
                let asks = on && state.store.borrow().prefs().confirm_swarm;
                if asks {
                    state.swarm_dialog_open.set(true);
                } else {
                    state
                        .store
                        .borrow_mut()
                        .set_option("swarm", if on { "on" } else { "off" });
                }
            }
            PaletteAction::Plan => {
                let mut store = state.store.borrow_mut();
                if store.plan_on() {
                    store.exit_plan();
                } else {
                    store.enter_plan();
                }
            }
            PaletteAction::Goal => {
                // The dialog edits the goal; it is not a clear shortcut.
                state.goal_dialog_open.set(true);
            }
            PaletteAction::Workbench => {
                let open = !state.workbench_open.get();
                state.workbench_open.set(open);
            }
            PaletteAction::Sidebar => {
                let open = !state.sidebar_open.get();
                state.sidebar_open.set(open);
            }
            PaletteAction::Agents => {
                state.workbench_open.set(true);
                state.workbench_tab.set(2);
            }
            PaletteAction::Changes => {
                state.workbench_open.set(true);
                state.workbench_tab.set(0);
            }
            PaletteAction::Settings => state.open_settings(),
            PaletteAction::Theme => {
                // The theme cards live on the General page of settings.
                state.settings_section.set(0);
                state.open_settings();
            }
        },
        PaletteRow::AgentCommand { name, .. } => {
            state.composer_text.set(smudge::text::TextDocument::from(
                format!("/{name} ").as_str(),
            ));
            state.composer_focus.request_focus(None);
        }
        PaletteRow::Session { id, .. } => {
            if session_rows.iter().any(|(known, _, _)| known == id) {
                state.store.borrow_mut().set_active(id.clone());
                state.refresh();
            }
        }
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

/// A small bordered key cap. Shortcuts arrive as `Ctrl+N` and draw as
/// `Ctrl N`.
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
                .text_size(10.5)
                .family(smudge::text::FontFamily::from(
                    smudge::text::GenericFamily::Monospace,
                ))
                .text_color(super::kage_palette::KAGE_FAINT),
        )
}

/// The rounded kind badge at a row's end.
fn badge(text: &'static str) -> Element<Panel> {
    panel()
        .padding_xy(Size {
            width: 8.0,
            height: 2.0,
        })
        .background(super::kage_palette::KAGE_FILL)
        .border(1.0)
        .border_color(ColorToken::BORDER)
        .corner_radius(10.0)
        .child(
            label(text)
                .text_size(10.5)
                .weight(FontWeight::MEDIUM)
                .text_color(ColorToken::TEXT_MUTED),
        )
}

/// One live row: its icon, label, optional detail and its keycap or
/// kind badge. The fill, the icon tint and the reveal all read the
/// highlight signal, so the keyboard moves the selection without a
/// rebuild of the palette.
fn palette_row(
    app: &Rc<AppState>,
    highlight: &RwSignal<usize>,
    index: usize,
    entry_row: PaletteRow,
    sessions: &[(String, String, bool)],
) -> AnyElement {
    let detail = entry_row.detail();
    let height = if detail.is_empty() { 35.0 } else { 47.5 };
    let is_picked = {
        let highlight = highlight.clone();
        move || highlight.get() == index
    };
    let fill = {
        let is_picked = is_picked.clone();
        move || {
            if is_picked() {
                ColorValue::from(ColorToken::SURFACE_HOVER)
            } else {
                ColorValue::from(Color::TRANSPARENT)
            }
        }
    };
    let reveal = move || is_picked().then_some(Rect::new(0.0, 0.0, 1.0, height));

    let mut text = column().grow(1.0);
    text = text.child(label(entry_row.label()).text_size(13.0));
    if !detail.is_empty() {
        text = text.child(
            label(detail)
                .text_size(12.0)
                .text_color(ColorToken::TEXT_MUTED)
                .max_lines(Some(1)),
        );
    }
    let mut entry = row()
        .width(pct(100.0))
        .height(px(height))
        .gap(Size {
            width: 10.0,
            height: 0.0,
        })
        .align_items(Align::Center)
        .padding_xy(Size {
            width: 9.0,
            height: 0.0,
        })
        .corner_radius(8.0)
        .role(Role::Button)
        .accessible_label(entry_row.label())
        .hover(|patch| patch.background(ColorToken::SURFACE_HOVER))
        .child(icon(
            entry_row.icon(),
            super::kage_palette::KAGE_FAINT,
            14.0,
        ))
        .child(text);
    if let Some(keys) = entry_row.keys() {
        entry = entry.child(keycap(keys.replace('+', " ")));
    } else if let Some(kind) = entry_row.badge() {
        entry = entry.child(badge(kind));
    }
    let run_app = Rc::clone(app);
    let run_sessions = sessions.to_vec();
    entry
        .background(fill)
        .reveal(reveal)
        .cursor(Cursor::Pointer)
        .on_press(move || run_row(&run_app, &entry_row, &run_sessions))
        .into_any()
}

/// The palette modal, mounted over the shell while `palette_open` is true.
///
/// It hangs near the window's top rather than centered, so it mounts its
/// own dialog layer over a backdrop instead of a centered `modal`.
#[must_use]
pub fn palette(state: &Rc<AppState>) -> impl IntoElement {
    let open = state.palette_open.clone();
    let close = open.clone();
    let app = Rc::clone(state);

    let modal_open = open.clone();
    let dialog = move || {
        // The reference sets its query field in a 15px face, so the
        // palette's text reads it from the ambient style.
        provide_text_style(TextStyle {
            size: 15.0,
            ..current_text_style()
        });
        let close = close.clone();
        let app = Rc::clone(&app);
        let query = app.palette_query.clone();
        let highlight = app.palette_highlight.clone();

        let (commands, agent_commands, sessions) = {
            let store = app.store.borrow();
            let active = store.active_session();
            let commands = palette_commands(
                active.is_some(),
                store.plan_on(),
                active.is_some_and(|session| {
                    session
                        .config_options
                        .iter()
                        .any(|option| option.id == "swarm" && option.current_value == "on")
                }),
            );
            let agent_commands = store.composer_commands().to_vec();
            let sessions = session_rows(&store);
            (commands, agent_commands, sessions)
        };

        let list = for_each(
            {
                let query = query.clone();
                let commands = commands.clone();
                let agents = agent_commands.clone();
                let sessions = sessions.clone();
                move || {
                    let typed = query.get();
                    let rows = palette_rows(&commands, &agents, &sessions, &typed);
                    let session_start = rows
                        .iter()
                        .position(|row| matches!(row, PaletteRow::Session { .. }));
                    let mut items = Vec::new();
                    for (index, row) in rows.into_iter().enumerate() {
                        if let Some(title) = section_title(index, session_start, &typed) {
                            items.push(PaletteItem::Section {
                                title,
                                first: index == 0,
                            });
                        }
                        items.push(PaletteItem::Row { index, row });
                    }
                    items
                }
            },
            PaletteItem::key,
            {
                let app = Rc::clone(&app);
                let highlight = highlight.clone();
                let sessions = sessions.clone();
                move |item| match item {
                    PaletteItem::Section { title, .. } => column()
                        .width(pct(100.0))
                        .padding_edges(smudge::core::style::Edges {
                            top: 6.0,
                            right: 15.0,
                            bottom: 3.0,
                            left: 15.0,
                        })
                        .child(
                            label(title)
                                .text_size(11.0)
                                .weight(FontWeight::SEMI_BOLD)
                                .text_color(super::kage_palette::KAGE_FAINT),
                        )
                        .into_any(),
                    PaletteItem::Row { index, row } => {
                        palette_row(&app, &highlight, index, row, &sessions)
                    }
                }
            },
        )
        .column()
        .gap(Size {
            width: 0.0,
            height: 0.0,
        });

        let empty = {
            let query = query.clone();
            let commands = commands.clone();
            let agents = agent_commands.clone();
            let sessions = sessions.clone();
            show(
                move || palette_rows(&commands, &agents, &sessions, &query.get()).is_empty(),
                || {
                    label(EMPTY_TEXT)
                        .text_size(13.0)
                        .text_color(super::kage_palette::KAGE_FAINT)
                        .padding(px(24.0))
                },
            )
        };

        let key_handler = {
            let close = close.clone();
            let highlight = highlight.clone();
            let app = Rc::clone(&app);
            let key_commands = commands.clone();
            let key_agents = agent_commands.clone();
            let key_sessions = sessions.clone();
            let key_query = query.clone();
            move |event: &KeyEvent| {
                if !event.pressed || event.repeat {
                    return Handled::No;
                }
                // A key that edits the query starts the highlight over at
                // the top, since the row list under it is about to change.
                if matches!(event.key, Key::Character(_) | Key::Backspace | Key::Delete)
                    && !event.modifiers.control
                    && !event.modifiers.alt
                    && !event.modifiers.meta
                {
                    highlight.set(0);
                }
                let rows =
                    palette_rows(&key_commands, &key_agents, &key_sessions, &key_query.get());
                match event.key {
                    Key::ArrowUp => {
                        highlight.set(step_highlight(highlight.get(), rows.len(), -1));
                        Handled::Yes
                    }
                    Key::ArrowDown => {
                        highlight.set(step_highlight(highlight.get(), rows.len(), 1));
                        Handled::Yes
                    }
                    Key::Enter => {
                        if let Some(at) = highlighted(highlight.get(), rows.len()) {
                            run_row(&app, &rows[at], &key_sessions);
                        }
                        Handled::Yes
                    }
                    Key::Escape => {
                        close.set(false);
                        Handled::Yes
                    }
                    _ => Handled::No,
                }
            }
        };
        let on_key = key_handler.clone();
        let on_key_first = key_handler;

        let mut footer = row().gap(Size {
            width: 14.0,
            height: 0.0,
        });
        for (key, word) in FOOTER_HINTS {
            footer = footer.child(
                row()
                    .gap(Size {
                        width: 4.0,
                        height: 0.0,
                    })
                    .align_items(Align::Center)
                    .child(keycap(key))
                    .child(
                        label(word)
                            .text_size(11.0)
                            .text_color(super::kage_palette::KAGE_FAINT),
                    ),
            );
        }

        let card = column()
            .width(px(CARD_W))
            .max_width(pct(94.0))
            .max_height(px(CARD_MAX_H))
            .shrink(1.0)
            .background(super::kage_palette::KAGE_BG)
            .accessible_label("Command palette")
            .border(1.0)
            .border_color(ColorToken::BORDER)
            .corner_radius(12.0)
            .on_key(on_key)
            .child(
                row()
                    .height(px(SEARCH_H))
                    .align_items(Align::Center)
                    .gap(Size {
                        width: 10.0,
                        height: 0.0,
                    })
                    .padding_xy(Size {
                        width: 16.0,
                        height: 0.0,
                    })
                    .child(icon("search", ColorToken::TEXT_MUTED, 16.0))
                    .child(
                        text_input(query)
                            .placeholder(SEARCH_PLACEHOLDER)
                            .grow(1.0)
                            .autofocus()
                            .on_key_first(on_key_first),
                    ),
            )
            .child(separator().background(super::kage_palette::KAGE_SUBTLE))
            .child(
                scroll(
                    column()
                        .width(pct(100.0))
                        .padding_xy(Size {
                            width: 6.0,
                            height: 0.0,
                        })
                        .child(list)
                        .child(empty),
                )
                .max_height(px(LIST_H))
                .shrink(1.0),
            )
            .child(separator().background(super::kage_palette::KAGE_SUBTLE))
            .child(
                row()
                    .height(px(FOOTER_H))
                    .align_items(Align::Center)
                    .padding_xy(Size {
                        width: 16.0,
                        height: 0.0,
                    })
                    .child(footer),
            );
        card.role(Role::Dialog).trap_focus().autofocus_first()
    };
    panel()
        .absolute()
        .width(px(0.0))
        .height(px(0.0))
        .overlay_in(Layer::Dialog, modal_open, Placement::Cover, move || {
            panel()
                .column()
                .background(ColorToken::BACKDROP)
                .align_items(Align::Center)
                .padding_edges(Edges {
                    top: 0.0,
                    right: 0.0,
                    bottom: EDGE,
                    left: 0.0,
                })
                .child(panel().height(pct(TOP_SHARE * 100.0)).shrink(0.0))
                .child(dialog())
        })
}
