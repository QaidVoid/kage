//! The session list on the left of the window.
//!
//! The layout follows the shadow-shell chrome: a brand row, two actions with
//! visible keycaps, a `SESSIONS` section, project groups with their session
//! rows, and a connection footer. Every row reads its data from shared
//! signals, so a change to the store refreshes the list without a rebuild of
//! the whole window. Pressing a session row selects it in the store, and the
//! secondary buttons open search, settings or a new session.

use std::rc::Rc;

use smudge::prelude::*;

use super::bridge::AppState;
use super::images;

/// The brand row's version, stamped from the package Cargo manifest.
pub const VERSION: &str = env!("CARGO_PKG_VERSION");

/// The glyph shown until the brand icon's pixels are ready.
pub const BRAND_GLYPH: &str = "◆";

/// The New session action's keycap.
pub const NEW_KEYCAP: &str = "Ctrl+N";

/// The Search action's keycap.
pub const SEARCH_KEYCAP: &str = "Ctrl+K";

/// The section header above the project groups.
pub const SECTION_TITLE: &str = "SESSIONS";

/// The glyph on the section header's trailing list-menu button.
pub const LIST_MENU_GLYPH: &str = "≡";

/// The glyph on a group's add button.
pub const ADD_GLYPH: &str = "+";

/// The footer's first line when the store names no link.
pub const FOOTER_NAME: &str = "replay";

/// The footer's second line when the store names no link.
pub const FOOTER_DETAIL: &str = "recorded transcript";

/// One session row of the grouped list.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SessionEntry {
    /// The store's id, used to select the row.
    pub id: String,
    /// The title shown in the row.
    pub title: String,
}

/// One project group in the sidebar's session list.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SessionGroup {
    /// The short project name, as the group header shows it.
    pub name: String,
    /// The sessions under this project, in store order.
    pub entries: Vec<SessionEntry>,
}

impl SessionGroup {
    /// The count the group header shows beside its name.
    #[must_use]
    pub fn count(&self) -> usize {
        self.entries.len()
    }
}

/// Short label for a session's project, used as the group header.
#[must_use]
pub fn group_name(cwd: Option<&str>, fallback: &str) -> String {
    cwd.and_then(|dir| {
        std::path::Path::new(dir)
            .file_name()
            .and_then(std::ffi::OsStr::to_str)
            .filter(|name| !name.is_empty())
    })
    .unwrap_or(fallback)
    .to_owned()
}

/// Groups sessions by their working directory, keeping store order.
///
/// The store's directory order is newest first, so the first group is the
/// most recently used project. A session with no directory joins the
/// fallback group, which keeps every title visible before the engine answers
/// a directory listing.
#[must_use]
pub fn group_sessions(
    sessions: &[(String, Option<String>, String)],
    fallback: &str,
) -> Vec<SessionGroup> {
    let mut groups: Vec<SessionGroup> = Vec::new();
    for (id, cwd, title) in sessions {
        let name = group_name(cwd.as_deref(), fallback);
        let entry = SessionEntry {
            id: id.clone(),
            title: title.clone(),
        };
        match groups.iter_mut().find(|group| group.name == name) {
            Some(group) => group.entries.push(entry),
            None => groups.push(SessionGroup {
                name,
                entries: vec![entry],
            }),
        }
    }
    groups
}

/// Whether `entry` is the row marked as selected.
#[must_use]
pub fn is_selected(entry: &SessionEntry, active: Option<&str>) -> bool {
    active.is_some_and(|id| id == entry.id)
}

/// The two lines the footer shows for a link.
///
/// An empty line falls back to the replay link, so the footer is never blank
/// while the transport is still starting.
#[must_use]
pub fn footer_lines(name: &str, detail: &str) -> [String; 2] {
    let name = if name.trim().is_empty() {
        FOOTER_NAME
    } else {
        name
    };
    let detail = if detail.trim().is_empty() {
        FOOTER_DETAIL
    } else {
        detail
    };
    [name.to_owned(), detail.to_owned()]
}

/// A small bordered label used for the shortcut keycaps.
fn keycap(text: &'static str) -> impl IntoElement {
    row()
        .padding_xy(Size {
            width: 5.0,
            height: 1.0,
        })
        .border(1.0)
        .border_color(ColorToken::BORDER)
        .corner_radius(RadiusToken::SMALL)
        .child(
            label(text)
                .text_size(10.0)
                .text_color(ColorToken::TEXT_MUTED),
        )
}

/// A compact square button for an icon-only action.
fn icon_button(glyph: &'static str) -> Element<smudge::core::widget::Panel> {
    button("")
        .width(px(23.0))
        .height(px(20.0))
        .padding(px(0.0))
        .child(label(glyph).text_size(11.0))
}

/// The brand mark: the bundled icon decoded through smudge's image loader,
/// with a glyph in its place while the decoder works or when it fails.
fn brand_mark() -> impl IntoElement {
    stack()
        .width(px(16.0))
        .height(px(16.0))
        .child(show(
            move || images::load_bytes(crate::assets::ICON_PNG).is_some(),
            move || {
                image(move || images::load_bytes(crate::assets::ICON_PNG))
                    .width(px(16.0))
                    .height(px(16.0))
                    .corner_radius(RadiusToken::SMALL)
            },
        ))
        .child(show(
            move || images::load_bytes(crate::assets::ICON_PNG).is_none(),
            move || {
                label(BRAND_GLYPH)
                    .text_size(11.0)
                    .text_color(ColorToken::ACCENT)
            },
        ))
}

/// Builds the sidebar: brand, actions, grouped sessions and a connection
/// footer. `state` owns every signal handler, so the listeners live as long
/// as the app does.
#[must_use]
pub fn sidebar(state: &AppState) -> impl IntoElement {
    let store = Rc::clone(&state.store);
    let titles = state.session_titles.clone();
    let find_open = state.find_panel_open.clone();
    let search_open = state.search_open.clone();
    let sidebar_open = state.sidebar_open.clone();
    let settings_open = state.settings_open.clone();
    let active = state.active_session.clone();
    let connect = state.connect.clone();
    let project = state.project_name.clone();
    let link = state.store.borrow().link().clone();
    let lines = footer_lines(link.name, &link.detail);
    let footer_top = lines[0].clone();
    let footer_bottom = lines[1].clone();

    // The title signal is the only reactive source: the store is read when
    // it changes. Reading the signal inside `for_each` keeps the rows in
    // step with every store refresh.
    let group_store = Rc::clone(&store);
    let groups = move || {
        let _ = titles.get();
        let fallback = project.get();
        let store = group_store.borrow();
        let sessions: Vec<(String, Option<String>, String)> = store
            .state()
            .sessions
            .values()
            .map(|session| {
                (
                    session.id.clone(),
                    session.cwd.clone(),
                    store.display_title(&session.id),
                )
            })
            .collect();
        group_sessions(&sessions, &fallback)
    };

    column()
        .width(px(200.0))
        .min_width(px(200.0))
        .height(pct(100.0))
        .background(ColorToken::SURFACE)
        .child(
            row()
                .align_items(Align::Center)
                .gap(Size {
                    width: 5.0,
                    height: 0.0,
                })
                .padding_edges(smudge::core::style::Edges {
                    top: 12.0,
                    right: 8.0,
                    bottom: 12.0,
                    left: 12.0,
                })
                .child(brand_mark())
                .child(label("kage").weight(FontWeight::BOLD).text_size(14.0))
                .child(
                    label(VERSION)
                        .text_size(11.0)
                        .text_color(ColorToken::TEXT_MUTED),
                )
                .child(spacer().grow(1.0))
                .child({
                    let open = sidebar_open.clone();
                    icon_button("▢").on_press(move || open.update(|shown| *shown = !*shown))
                }),
        )
        .child(
            column()
                .padding_edges(smudge::core::style::Edges {
                    top: 0.0,
                    right: 8.0,
                    bottom: 8.0,
                    left: 8.0,
                })
                .gap(Size {
                    width: 0.0,
                    height: 4.0,
                })
                .child({
                    let store = Rc::clone(&store);
                    action_row("New session", NEW_KEYCAP, "✎", move || {
                        store.borrow_mut().new_session();
                    })
                })
                .child({
                    let find = find_open.clone();
                    let search = search_open.clone();
                    action_row("Search", SEARCH_KEYCAP, "⌕", move || {
                        search.set(true);
                        find.set(true);
                    })
                }),
        )
        .child(
            row()
                .align_items(Align::Center)
                .padding_edges(smudge::core::style::Edges {
                    top: 6.0,
                    right: 12.0,
                    bottom: 6.0,
                    left: 12.0,
                })
                .child(
                    label(SECTION_TITLE)
                        .text_size(10.0)
                        .weight(FontWeight::SEMI_BOLD)
                        .text_color(ColorToken::TEXT_MUTED),
                )
                .child(spacer().grow(1.0))
                .child(
                    label(LIST_MENU_GLYPH)
                        .text_size(11.0)
                        .text_color(ColorToken::TEXT_MUTED),
                ),
        )
        .child(
            scroll(
                for_each(
                    groups,
                    |group| group.name.clone(),
                    move |group| {
                        let store = Rc::clone(&store);
                        let active = active.clone();
                        let count = group.count();
                        let name = group.name.clone();
                        let mut list = column().gap(Size {
                            width: 0.0,
                            height: 2.0,
                        });
                        list = list.child(
                            row()
                                .align_items(Align::Center)
                                .gap(Size {
                                    width: 4.0,
                                    height: 0.0,
                                })
                                .padding_xy(Size {
                                    width: 10.0,
                                    height: 4.0,
                                })
                                .child(label("▸").text_size(9.0).text_color(ColorToken::TEXT_MUTED))
                                .child(label(name).text_size(12.0))
                                .child(spacer().grow(1.0))
                                .child(
                                    label(format!("{count}"))
                                        .text_size(10.0)
                                        .text_color(ColorToken::TEXT_MUTED),
                                )
                                .child({
                                    let store = Rc::clone(&store);
                                    icon_button(ADD_GLYPH).on_press(move || {
                                        store.borrow_mut().new_session();
                                    })
                                }),
                        );
                        for entry in group.entries {
                            let store = Rc::clone(&store);
                            let selected = is_selected(&entry, active.get().as_deref());
                            list = list.child(
                                row()
                                    .width(pct(100.0))
                                    .padding_edges(smudge::core::style::Edges {
                                        top: 5.0,
                                        right: 10.0,
                                        bottom: 5.0,
                                        left: 20.0,
                                    })
                                    .corner_radius(RadiusToken::SMALL)
                                    .background(if selected {
                                        ColorToken::SURFACE_SELECTED
                                    } else {
                                        ColorToken::SURFACE
                                    })
                                    .hover(|patch| patch.background(ColorToken::SURFACE_HOVER))
                                    .child(
                                        label(entry.title.clone())
                                            .text_size(12.0)
                                            .max_lines(Some(1)),
                                    )
                                    .on_press(move || {
                                        store.borrow_mut().set_active(entry.id.clone());
                                    }),
                            );
                        }
                        list
                    },
                )
                .column()
                .gap(Size {
                    width: 0.0,
                    height: 6.0,
                }),
            )
            .grow(1.0),
        )
        .child(
            row()
                .align_items(Align::Center)
                .gap(Size {
                    width: 8.0,
                    height: 0.0,
                })
                .padding_edges(smudge::core::style::Edges {
                    top: 10.0,
                    right: 8.0,
                    bottom: 10.0,
                    left: 12.0,
                })
                .border_edges(smudge::core::style::Edges {
                    top: 1.0,
                    right: 0.0,
                    bottom: 0.0,
                    left: 0.0,
                })
                .border_color(ColorToken::BORDER)
                .child(
                    row()
                        .width(px(8.0))
                        .height(px(8.0))
                        .corner_radius(8.0)
                        .background(move || {
                            let token = if connect.get().is_connected() {
                                ColorToken::SUCCESS
                            } else {
                                ColorToken::WARNING
                            };
                            smudge::core::theme::ColorValue::from(token)
                        }),
                )
                .child(
                    column()
                        .gap(Size {
                            width: 0.0,
                            height: 2.0,
                        })
                        .child(label(footer_top).text_size(11.0))
                        .child(
                            label(footer_bottom)
                                .text_size(10.0)
                                .text_color(ColorToken::TEXT_MUTED),
                        ),
                )
                .child(spacer().grow(1.0))
                .child({
                    let open = settings_open.clone();
                    icon_button("⚙").on_press(move || open.set(true))
                }),
        )
}

/// An action row: a leading glyph, its label, and a keycap on the right.
fn action_row(
    text: &'static str,
    key: &'static str,
    glyph: &'static str,
    on_press: impl FnMut() + 'static,
) -> impl IntoElement {
    panel()
        .width(pct(100.0))
        .padding_xy(Size {
            width: 8.0,
            height: 5.0,
        })
        .corner_radius(RadiusToken::SMALL)
        .hover(|patch| patch.background(ColorToken::SURFACE_HOVER))
        .child(
            row()
                .align_items(Align::Center)
                .gap(Size {
                    width: 8.0,
                    height: 0.0,
                })
                .child(
                    label(glyph)
                        .text_size(12.0)
                        .text_color(ColorToken::TEXT_MUTED),
                )
                .child(label(text).text_size(12.0))
                .child(spacer().grow(1.0))
                .child(keycap(key)),
        )
        .on_press(on_press)
}
