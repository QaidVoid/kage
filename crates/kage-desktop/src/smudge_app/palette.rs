//! The command palette over the shell's actions and the session directory.
//!
//! The pure helpers here name the rows, narrow them by a query and step the
//! highlighted row. The smudge view binds those helpers to the palette's
//! signals: the query field filters, the arrow keys move the highlight,
//! Enter runs the highlighted row and Escape closes the modal. Running a
//! row writes the store or the panel signals the action needs.

use std::cell::RefCell;
use std::rc::Rc;

use smudge::core::element::Value;
use smudge::core::input::{Handled, Key, KeyEvent};
use smudge::prelude::*;

use super::brand;
use super::bridge::{
    AppState, PaletteAction, PaletteCommand, palette_commands, session_titles_from_store,
};
use crate::store::Store;

/// The width of the palette card.
pub const CARD_W: f32 = 620.0;
/// The highest the card grows, leaving room for the footer and the edges.
pub const CARD_MAX_H: f32 = 520.0;
/// The height of the search row.
pub const SEARCH_H: f32 = 56.0;
/// The height of the footer row.
pub const FOOTER_H: f32 = 42.0;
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

/// The footer text as one line, for a screen reader and for tests.
#[must_use]
pub fn footer_text() -> String {
    FOOTER_HINTS
        .iter()
        .map(|(key, word)| format!("{key} {word}"))
        .collect::<Vec<_>>()
        .join("  ")
}

/// One row the palette lists: an app command or a session to follow.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PaletteRow {
    /// An app command.
    Command(PaletteCommand),
    /// A session row: its id and the text shown for it.
    Session { id: String, label: String },
}

impl PaletteRow {
    /// The text the row shows and the query narrows over.
    #[must_use]
    pub fn label(&self) -> &str {
        match self {
            Self::Command(command) => command.label,
            Self::Session { label, .. } => label,
        }
    }

    /// The keycap text at the row's end, when it has one.
    #[must_use]
    pub fn keys(&self) -> Option<&'static str> {
        match self {
            Self::Command(command) => command.keys,
            Self::Session { .. } => None,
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
            Self::Session { .. } => "square-terminal",
        }
    }
}

/// The rows for the palette's state, in display order: the app commands,
/// then the sessions whose label or id matches `query`.
#[must_use]
pub fn palette_rows(
    commands: &[PaletteCommand],
    sessions: &[(String, String)],
    query: &str,
) -> Vec<PaletteRow> {
    let needle = query.trim().to_lowercase();
    let mut rows: Vec<PaletteRow> = commands
        .iter()
        .filter(|command| needle.is_empty() || command.label.to_lowercase().contains(&needle))
        .cloned()
        .map(PaletteRow::Command)
        .collect();
    for (id, label) in sessions {
        if needle.is_empty()
            || label.to_lowercase().contains(&needle)
            || id.to_lowercase().contains(&needle)
        {
            rows.push(PaletteRow::Session {
                id: id.clone(),
                label: label.clone(),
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
    (total > 0).then_some(current.min(total - 1))
}

/// The sessions the palette offers, oldest first: id and display title.
#[must_use]
pub fn session_rows(store: &Store) -> Vec<(String, String)> {
    let state = store.state();
    let mut rows: Vec<(String, String)> = state
        .sessions
        .values()
        .filter(|session| session.parent.is_none())
        .map(|session| (session.id.clone(), store.display_title(&session.id)))
        .collect();
    for info in &state.directory {
        if !state.sessions.contains_key(&info.session_id) {
            let label = info
                .title
                .clone()
                .unwrap_or_else(|| "untitled session".to_owned());
            rows.push((info.session_id.clone(), label));
        }
    }
    rows
}

/// Runs one palette row against `state`, closing the palette first.
fn run_row(state: &Rc<AppState>, row: &PaletteRow, session_rows: &[(String, String)]) {
    state.palette_open.set(false);
    match row {
        PaletteRow::Command(command) => match command.action {
            PaletteAction::NewSession => {
                {
                    let mut store = state.store.borrow_mut();
                    store.new_session();
                    store.show_welcome();
                }
                state.welcome_open.set(true);
                state.active_session.set(None);
                state
                    .session_titles
                    .set(session_titles_from_store(&state.store.borrow()));
            }
            PaletteAction::Swarm => {
                let on = !state.store.borrow().swarm_on();
                state
                    .store
                    .borrow_mut()
                    .set_option("swarm", if on { "on" } else { "off" });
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
                state.store.borrow_mut().set_option("goal", "");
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
            PaletteAction::Settings => state.settings_open.set(true),
            PaletteAction::Theme => {
                use crate::theme::ThemeChoice;

                let mut store = state.store.borrow_mut();
                let next = match &store.prefs().theme {
                    ThemeChoice::Named(name) if name == "kage-dawn" => {
                        let _ = name;
                        ThemeChoice::Named("kage-shadow".to_owned())
                    }
                    _ => ThemeChoice::Named("kage-dawn".to_owned()),
                };
                store.update_prefs(|prefs| prefs.theme = next);
                crate::prefs::save(store.prefs());
            }
        },
        PaletteRow::Session { id, .. } => {
            if session_rows.iter().any(|(known, _)| known == id) {
                state.store.borrow_mut().set_active(id.clone());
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

/// A small bordered key cap.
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

/// The palette modal, mounted over the shell while `palette_open` is true.
#[must_use]
pub fn palette(state: &Rc<AppState>) -> impl IntoElement {
    let open = state.palette_open.clone();
    let close = open.clone();
    let app = Rc::clone(state);

    modal(open, move || {
        let close = close.clone();
        let app = Rc::clone(&app);
        let query = app.palette_query.clone();
        let highlight = app.palette_highlight.clone();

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
        let sessions = session_rows(&store);
        drop(store);

        let rows_query = query.get();
        let rows = palette_rows(&commands, &sessions, &rows_query);
        let session_start = rows
            .iter()
            .position(|row| matches!(row, PaletteRow::Session { .. }));
        let total = rows.len();
        highlight.update(|value| {
            if *value >= total {
                *value = 0;
            }
        });
        let selected = highlight.get().min(total.saturating_sub(1));

        let mut list = column().gap(Size {
            width: 0.0,
            height: 2.0,
        });
        for (index, entry_row) in rows.iter().enumerate() {
            if let Some(title) = section_title(index, session_start, &rows_query) {
                list = list.child(
                    label(title)
                        .text_size(10.0)
                        .weight(FontWeight::SEMI_BOLD)
                        .text_color(ColorToken::TEXT_MUTED)
                        .padding_edges(smudge::core::style::Edges {
                            top: if index == 0 { 4.0 } else { 10.0 },
                            right: 12.0,
                            bottom: 4.0,
                            left: 12.0,
                        }),
                );
            }
            let picked = index == selected;
            let mut entry = row()
                .width(pct(100.0))
                .height(px(36.0))
                .gap(Size {
                    width: 10.0,
                    height: 0.0,
                })
                .align_items(Align::Center)
                .padding_xy(Size {
                    width: 12.0,
                    height: 0.0,
                })
                .corner_radius(6.0)
                .child(icon(
                    entry_row.icon(),
                    if picked {
                        ColorToken::ACCENT
                    } else {
                        ColorToken::TEXT_MUTED
                    },
                    16.0,
                ))
                .child(label(entry_row.label()).text_size(13.0).grow(1.0));
            if let Some(keys) = entry_row.keys() {
                entry = entry.child(keycap(keys));
            }
            let run_app = Rc::clone(&app);
            let run_row_value = entry_row.clone();
            let run_sessions = sessions.clone();
            list = list.child(
                entry
                    .background(if picked {
                        ColorToken::SURFACE_HOVER
                    } else {
                        ColorToken::SURFACE
                    })
                    .on_press(move || run_row(&run_app, &run_row_value, &run_sessions)),
            );
        }
        if rows.is_empty() {
            list = list.child(
                label(EMPTY_TEXT)
                    .text_color(ColorToken::TEXT_MUTED)
                    .padding(px(16.0)),
            );
        }

        let make_key_handler = || {
            let close = close.clone();
            let highlight = highlight.clone();
            let rows_value = rows.clone();
            let app = Rc::clone(&app);
            let sessions = sessions.clone();
            move |event: &KeyEvent| {
                if !event.pressed || event.repeat {
                    return Handled::No;
                }
                match event.key {
                    Key::ArrowUp => {
                        highlight.set(step_highlight(highlight.get(), rows_value.len(), -1));
                        Handled::Yes
                    }
                    Key::ArrowDown => {
                        highlight.set(step_highlight(highlight.get(), rows_value.len(), 1));
                        Handled::Yes
                    }
                    Key::Enter => {
                        if let Some(at) = highlighted(highlight.get(), rows_value.len()) {
                            run_row(&app, &rows_value[at], &sessions);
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
        let on_key = make_key_handler();
        let on_key_first = make_key_handler();

        let mut footer = row().gap(Size {
            width: 14.0,
            height: 0.0,
        });
        for (key, word) in FOOTER_HINTS {
            footer = footer.child(keycap(key)).child(
                label(word)
                    .text_size(11.0)
                    .text_color(ColorToken::TEXT_MUTED),
            );
        }

        column()
            .width(px(CARD_W))
            .height(px(CARD_MAX_H))
            .max_width(pct(94.0))
            .max_height(pct(88.0))
            .background(ColorToken::SURFACE)
            .accessible_label("Command palette")
            .border(1.0)
            .border_color(ColorToken::BORDER)
            .corner_radius(RadiusToken::LARGE)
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
            .child(separator())
            .child(scroll(list).grow(1.0))
            .child(separator())
            .child(
                row()
                    .height(px(FOOTER_H))
                    .align_items(Align::Center)
                    .padding_xy(Size {
                        width: 16.0,
                        height: 0.0,
                    })
                    .child(footer),
            )
    })
}
