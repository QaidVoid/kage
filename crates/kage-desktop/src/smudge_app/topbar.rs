//! The top chrome above the three-pane split.
//!
//! It shows a small muted breadcrumb for the active session, an ellipsis menu
//! of session actions and two panel toggles at the far right of a 48px bar.
//! The breadcrumb and the menu labels are pure helpers so a headless test can
//! check what the chrome promises without a window.

use std::cell::RefCell;
use std::rc::Rc;

use smudge::image::ImageSource;
use smudge::prelude::*;
use smudge::widgets::{MenuItem, menu, menu_item, menu_separator};

use super::brand;
use super::bridge::AppState;

/// The separator between the project and the session title.
pub const CRUMB_SEPARATOR: &str = " / ";

/// The accessible label of the session action menu's icon.
pub const MENU_GLYPH: &str = "···";

/// The project label when no session or project is known.
pub const NO_SESSION: &str = "No session";

/// The placeholder shown in the search field before the user types.
pub const SEARCH_PLACEHOLDER: &str = "Search sessions and transcript";

/// The compact search panel opened by the sidebar's Search action.
#[must_use]
pub fn search_panel(state: &AppState) -> impl IntoElement {
    let open = state.search_open.clone();
    let query = state.find_query.clone();
    row()
        .align_items(Align::Center)
        .gap(Size {
            width: 8.0,
            height: 0.0,
        })
        .padding_edges(smudge::core::style::Edges {
            top: 4.0,
            right: 12.0,
            bottom: 4.0,
            left: 12.0,
        })
        .background(ColorToken::SURFACE)
        .child(
            text_input(query.clone())
                .placeholder(SEARCH_PLACEHOLDER)
                .width(px(260.0)),
        )
        .child({
            let open = open.clone();
            button("Close").on_press(move || open.set(false))
        })
}

/// The sidebar toggle's icon name.
pub const SIDEBAR_GLYPH: &str = "panel-left";

/// The workbench toggle's icon name.
pub const WORKBENCH_GLYPH: &str = "panel-right";

/// The ellipsis icon's name.
pub const ELLIPSIS_GLYPH: &str = "ellipsis";

/// The top bar's height, in logical pixels.
pub const TOPBAR_HEIGHT: f32 = 48.0;

/// The session action names, in the order the ellipsis menu shows them.
pub const MENU_ACTIONS: [&str; 7] = [
    "Pin", "Fork", "Compact", "Export", "CopyId", "Close", "Archive",
];

/// Formats the breadcrumb from the active session's project and title.
#[must_use]
pub fn breadcrumb(project: &str, title: &str) -> String {
    match (project.trim(), title.trim()) {
        ("", "") => NO_SESSION.to_owned(),
        ("", title) => title.to_owned(),
        (project, "") => project.to_owned(),
        (project, title) => format!("{project}{CRUMB_SEPARATOR}{title}"),
    }
}

/// The short project name from a session's working directory.
#[must_use]
pub fn project_from_cwd(cwd: Option<&str>, fallback: &str) -> String {
    super::sidebar::group_name(cwd, fallback)
}

/// A 16px Lucide icon tinted with a theme token, held in a fixed box.
fn icon(name: &'static str, tint: ColorToken) -> impl IntoElement {
    let source: Rc<RefCell<Option<ImageSource>>> = Rc::new(RefCell::new(None));
    let make = {
        let source = Rc::clone(&source);
        move || {
            let mut slot = source.borrow_mut();
            let image_source = slot.get_or_insert_with(|| brand::icon_image(name)).clone();
            image(move || image_source.image()).tint(tint)
        }
    };
    row()
        .width(px(16.0))
        .height(px(16.0))
        .align_items(Align::Center)
        .justify_content(Justify::Center)
        .child(make())
}

/// Builds the top bar. Every handler captures clones of the signals it
/// writes, so the menu and the toggles live for the whole app.
#[must_use]
pub fn topbar(state: &AppState) -> impl IntoElement {
    let store = Rc::clone(&state.store);
    let active = state.active_session.clone();
    let titles = state.session_titles.clone();
    let project = state.project_name.clone();
    let sidebar_open = state.sidebar_open.clone();
    let workbench_open = state.workbench_open.clone();
    let menu_open = state.session_menu_open.clone();

    row()
        .align_items(Align::Center)
        .gap(Size {
            width: 10.0,
            height: 0.0,
        })
        .height(px(TOPBAR_HEIGHT))
        .padding_edges(smudge::core::style::Edges {
            top: 0.0,
            right: 16.0,
            bottom: 0.0,
            left: 16.0,
        })
        .border_edges(smudge::core::style::Edges {
            top: 0.0,
            right: 0.0,
            bottom: 1.0,
            left: 0.0,
        })
        .border_color(ColorToken::BORDER)
        .child(
            label(move || {
                let store = store.borrow();
                let fallback = project.get();
                let id = active.get();
                let (cwd, title) = id
                    .as_deref()
                    .and_then(|id| store.state().session(id))
                    .map(|session| (session.cwd.clone(), store.display_title(&session.id)))
                    .unwrap_or_else(|| (None, String::new()));
                let _ = &titles;
                breadcrumb(&project_from_cwd(cwd.as_deref(), &fallback), &title)
            })
            .text_size(11.0)
            .text_color(ColorToken::TEXT_MUTED),
        )
        .child(spacer().grow(1.0))
        .child(session_menu(state, menu_open))
        .child({
            let open = sidebar_open.clone();
            square_button(SIDEBAR_GLYPH, move || open.update(|shown| *shown = !*shown))
        })
        .child({
            let open = workbench_open.clone();
            square_button(WORKBENCH_GLYPH, move || {
                open.update(|shown| *shown = !*shown)
            })
        })
}

/// A compact square icon button for the panel toggles.
fn square_button(name: &'static str, on_press: impl FnMut() + 'static) -> impl IntoElement {
    button("")
        .width(px(24.0))
        .height(px(24.0))
        .padding(px(0.0))
        .child(icon(name, ColorToken::TEXT_MUTED))
        .accessible_label(name)
        .on_press(on_press)
}

/// The ellipsis menu's items, built from the store and the active id.
fn menu_entries(
    store: &Rc<std::cell::RefCell<crate::store::Store>>,
    active: &RwSignal<Option<String>>,
    toasts: &smudge::widgets::Toasts,
) -> Vec<MenuItem> {
    let mut items = Vec::new();
    for name in MENU_ACTIONS {
        let store = Rc::clone(store);
        let active = active.clone();
        let toasts = toasts.clone();
        items.push(menu_item(name, move || {
            let mut store = store.borrow_mut();
            let id = active.get().unwrap_or_default();
            match name {
                "Pin" => {
                    if !id.is_empty() {
                        store.toggle_pin(&id);
                    }
                }
                "Fork" => {
                    store.fork(None);
                }
                "Compact" => {
                    store.compact();
                }
                "Export" => {
                    store.export();
                }
                "CopyId" => {
                    let id = if id.is_empty() {
                        "no active session".to_owned()
                    } else {
                        id
                    };
                    toasts.show_toast(
                        smudge::widgets::Toast::new(format!("Session id: {id}"))
                            .kind(super::overlays::NoticeTone::Info.toast_kind()),
                    );
                }
                "Close" => {
                    store.close_active();
                }
                "Archive" => {
                    if !id.is_empty() {
                        store.archive(&id);
                    }
                }
                _ => {}
            }
        }));
        if name == "Export" {
            items.push(menu_separator());
        }
    }
    items
}

/// Builds the ellipsis menu, using smudge's own menu overlay.
fn session_menu(state: &AppState, menu_open: RwSignal<bool>) -> impl IntoElement {
    let store = Rc::clone(&state.store);
    let active = state.active_session.clone();
    let toasts = state.toasts.clone();
    // The menu's own signal keeps the overlay open; the app's handle lets a
    // shortcut close it later.
    let _ = menu_open;
    let build = move || menu_entries(&store, &active, &toasts);
    menu(MENU_GLYPH, build)
}
