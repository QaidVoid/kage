//! The top chrome above the three-pane split.
//!
//! It shows a small muted breadcrumb for the active session, an ellipsis menu
//! of session actions and two panel toggles at the far right of a 48px bar.
//! The breadcrumb and the menu labels are pure helpers so a headless test can
//! check what the chrome promises without a window.

use std::cell::RefCell;
use std::rc::Rc;

use smudge::core::clipboard;
use smudge::core::element::Placement;
use smudge::core::input::{Handled, Key};
use smudge::core::semantics::Role;
use smudge::image::ImageSource;
use smudge::prelude::*;

use super::brand;
use super::bridge::AppState;

/// The separator between the project and the session title.
pub const CRUMB_SEPARATOR: &str = " / ";

/// The accessible label of the session action menu's icon.
pub const MENU_GLYPH: &str = "\u{b7}\u{b7}\u{b7}";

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

/// How close two presses must be to count as a double press, since
/// smudge reports presses without a click count.
pub const DOUBLE_PRESS: std::time::Duration = std::time::Duration::from_millis(400);

/// The seven session actions the menu carried before inline rename joined it.
/// Kept for callers that still enumerate the older set; the menu itself draws
/// [`SESSION_MENU_ACTIONS`].
pub const MENU_ACTIONS: [&str; 7] = [
    "Pin", "Fork", "Compact", "Export", "CopyId", "Close", "Archive",
];

/// The full session menu order: Rename leads, as the reference menu does.
pub const SESSION_MENU_ACTIONS: [&str; 8] = [
    "Rename", "Pin", "Fork", "Compact", "Export", "CopyId", "Close", "Archive",
];

/// The Lucide icon each action leads with, in the same order as
/// [`MENU_ACTIONS`]. The names are the ones the brand module can rasterize.
pub fn action_icon(action: &str) -> &'static str {
    match action {
        "Rename" => "pencil",
        "Pin" => "pin",
        "Unpin" => "pin-off",
        "Fork" => "git-branch",
        "Compact" => "layers",
        "Export" => "download",
        "CopyId" => "copy",
        "Close" => "x",
        "Archive" => "archive",
        _ => "circle",
    }
}

/// The row text each action shows.
pub fn action_label(action: &'static str) -> &'static str {
    match action {
        "Rename" => "Rename",
        "Pin" => "Pin",
        "Unpin" => "Unpin",
        "Fork" => "Fork session",
        "Compact" => "Compact now",
        "Export" => "Export markdown",
        "CopyId" => "Copy session ID",
        "Close" => "Close session",
        "Archive" => "Archive",
        other => other,
    }
}

/// What a key press means while the inline rename field has focus.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RenameOutcome {
    /// Enter: send the new title to the store.
    Commit,
    /// Escape: close the field without a request.
    Cancel,
    /// Any other key: let the field edit its text.
    Edit,
}

/// Maps a key to the rename field's outcome.
#[must_use]
pub fn rename_key(key: &Key) -> RenameOutcome {
    match key {
        Key::Enter => RenameOutcome::Commit,
        Key::Escape => RenameOutcome::Cancel,
        _ => RenameOutcome::Edit,
    }
}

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
/// writes, so the menu, the rename field and the toggles live for the whole
/// app.
#[must_use]
pub fn topbar(state: &Rc<AppState>) -> impl IntoElement {
    let sidebar_open = state.sidebar_open.clone();
    let workbench_open = state.workbench_open.clone();

    let crumb_store = Rc::clone(&state.store);
    let crumb_active = state.active_session.clone();
    let crumb_titles = state.session_titles.clone();
    let crumb_project = state.project_name.clone();
    let crumb_open = state.rename_open.clone();

    let field_open = state.rename_open.clone();
    let crumb_show = crumb_open.clone();
    let rename_text_for_press = state.rename_text.clone();
    let field_text = state.rename_text.clone();
    let field_store = Rc::clone(&state.store);
    let field_commit = state.rename_open.clone();
    let field_cancel = state.rename_open.clone();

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
        .child(show(
            move || !crumb_show.get(),
            move || {
                let store = Rc::clone(&crumb_store);
                let project = crumb_project.clone();
                let active = crumb_active.clone();
                let titles = crumb_titles.clone();
                // A second press inside the window opens the rename field,
                // standing in for egui's double click.
                let last_press = RwSignal::new(None::<web_time::Instant>);
                let press_open = crumb_open.clone();
                let press_text = rename_text_for_press.clone();
                let press_store = Rc::clone(&store);
                panel()
                    .padding_xy(Size {
                        width: 4.0,
                        height: 2.0,
                    })
                    .corner_radius(RadiusToken::SMALL)
                    .hover(|patch| patch.background(ColorToken::SURFACE_HOVER))
                    .focusable()
                    .role(Role::Button)
                    .accessible_label("Session title, press twice to rename")
                    .child(
                        label(move || {
                            let store = store.borrow();
                            let fallback = project.get();
                            let id = active.get();
                            let (cwd, title) = id
                                .as_deref()
                                .and_then(|id| store.state().session(id))
                                .map(|session| {
                                    (session.cwd.clone(), store.display_title(&session.id))
                                })
                                .unwrap_or_else(|| (None, String::new()));
                            let _ = &titles;
                            breadcrumb(&project_from_cwd(cwd.as_deref(), &fallback), &title)
                        })
                        .text_size(11.0)
                        .text_color(ColorToken::TEXT_MUTED),
                    )
                    .on_press(move || {
                        let id = press_store.borrow().active_id().map(str::to_owned);
                        let Some(id) = id else {
                            return;
                        };
                        let now = web_time::Instant::now();
                        let twice = last_press
                            .get()
                            .is_some_and(|at| now.duration_since(at) < DOUBLE_PRESS);
                        last_press.set(Some(now));
                        if twice {
                            press_text.set(press_store.borrow().display_title(&id));
                            press_open.set(true);
                        }
                    })
                    .into_any()
            },
        ))
        .child(show(
            move || field_open.get(),
            move || {
                let text = field_text.clone();
                let store = Rc::clone(&field_store);
                let commit_open = field_commit.clone();
                let cancel_open = field_cancel.clone();
                let finished = RwSignal::new(false);
                text_input(text.clone())
                    .placeholder("Session title")
                    .width(px(320.0))
                    .height(px(28.0))
                    .padding_xy(Size {
                        width: 8.0,
                        height: 0.0,
                    })
                    .background(ColorToken::SURFACE)
                    .border(1.0)
                    .border_color(ColorToken::ACCENT)
                    .corner_radius(6.0)
                    .autofocus()
                    .on_focus({
                        let text = text.clone();
                        let store = Rc::clone(&store);
                        let commit_open = commit_open.clone();
                        let finished = finished.clone();
                        move |focused| {
                            if focused || finished.get() {
                                return;
                            }
                            finished.set(true);
                            let title = text.get();
                            store.borrow_mut().rename(&title);
                            commit_open.set(false);
                        }
                    })
                    .on_key_first(move |event| {
                        if !event.pressed {
                            return Handled::No;
                        }
                        match rename_key(&event.key) {
                            RenameOutcome::Commit => {
                                finished.set(true);
                                let title = text.get();
                                store.borrow_mut().rename(&title);
                                commit_open.set(false);
                                Handled::Yes
                            }
                            RenameOutcome::Cancel => {
                                finished.set(true);
                                cancel_open.set(false);
                                Handled::Yes
                            }
                            RenameOutcome::Edit => Handled::No,
                        }
                    })
                    .into_any()
            },
        ))
        .child(spacer().grow(1.0))
        .child({
            // The fork pill: this session came from another one.
            let pill_store = Rc::clone(&state.store);
            let pill_active = state.active_session.clone();
            show(
                move || {
                    let id = pill_active.get();
                    let parent = id
                        .as_deref()
                        .and_then(|id| pill_store.borrow().fork_parent(id).map(str::to_owned));
                    parent.is_some()
                },
                || {
                    row()
                        .padding_xy(Size {
                            width: 9.0,
                            height: 4.0,
                        })
                        .background(ColorToken::SURFACE_HOVER)
                        .corner_radius(12.0)
                        .child(
                            label("fork")
                                .text_size(11.0)
                                .text_color(ColorToken::TEXT_MUTED),
                        )
                },
            )
        })
        .child({
            // The working pill: the run's verb and how long it has gone.
            let pill_store = Rc::clone(&state.store);
            let pill_rows = state.transcript_rows.clone();
            let running = move || {
                let _ = pill_rows.get();
                let data = pill_store.borrow();
                data.active_session()
                    .filter(|session| session.running || session.in_turn || session.compacting)
                    .map(|session| {
                        let elapsed = data
                            .timings(&session.id)
                            .and_then(|times| times.running_for())
                            .unwrap_or_default();
                        (session.compacting, elapsed)
                    })
            };
            let running_body = running.clone();
            show(
                move || running().is_some(),
                move || {
                    let (compacting, elapsed) = running_body().unwrap_or_default();
                    row()
                        .gap(Size {
                            width: 6.0,
                            height: 0.0,
                        })
                        .align_items(Align::Center)
                        .padding_xy(Size {
                            width: 9.0,
                            height: 4.0,
                        })
                        .background(ColorToken::SURFACE_HOVER)
                        .corner_radius(12.0)
                        .child(brand::working_mark(14.0))
                        .child(
                            label(format!(
                                "{} {}",
                                if compacting { "Compacting" } else { "Working" },
                                crate::clock::duration(elapsed.as_secs() as i64)
                            ))
                            .text_size(11.0)
                            .text_color(ColorToken::TEXT_MUTED),
                        )
                },
            )
        })
        .child({
            let active = state.active_session.clone();
            let state = Rc::clone(state);
            show(move || active.get().is_some(), move || session_menu(&state))
        })
        .child({
            let shown = sidebar_open.clone();
            let open = sidebar_open.clone();
            show(
                move || !shown.get(),
                move || {
                    let open = open.clone();
                    square_button(SIDEBAR_GLYPH, move || open.update(|shown| *shown = !*shown))
                },
            )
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

/// One row of the session menu: its icon, its text and the action it runs.
fn menu_row(action: &'static str, on_press: impl FnMut() + 'static) -> impl IntoElement {
    row()
        .width(pct(100.0))
        .height(px(30.0))
        .padding_xy(Size {
            width: 10.0,
            height: 0.0,
        })
        .gap(Size {
            width: 8.0,
            height: 0.0,
        })
        .align_items(Align::Center)
        .corner_radius(RadiusToken::SMALL)
        .hover(|p| p.background(ColorToken::SURFACE_HOVER))
        .focusable()
        .role(Role::Button)
        .accessible_label(action_label(action))
        .on_press(on_press)
        .child(icon(action_icon(action), ColorToken::TEXT_MUTED))
        .child(
            label(action_label(action))
                .text_size(13.0)
                .text_color(ColorToken::TEXT),
        )
}

/// Builds the session menu panel with an icon on every row.
fn menu_panel(state: &Rc<AppState>) -> Element<Panel> {
    let mut panel = column()
        .width(px(210.0))
        .padding(px(4.0))
        .gap(Size {
            width: 0.0,
            height: 1.0,
        })
        .background(super::kage_palette::KAGE_MENU)
        .border(1.0)
        .border_color(ColorToken::BORDER)
        .corner_radius(8.0);
    let pinned = {
        let store = state.store.borrow();
        store
            .active_id()
            .is_some_and(|id| store.prefs().pinned.contains(id))
    };
    for action in SESSION_MENU_ACTIONS {
        if action == "Close" {
            panel = panel.child(separator());
        }
        let shown = if action == "Pin" && pinned {
            "Unpin"
        } else {
            action
        };
        let state = Rc::clone(state);
        panel = panel.child(menu_row(shown, move || run_action(&state, action)));
    }
    panel
}

/// Runs a menu action against the active session.
fn run_action(state: &AppState, action: &str) {
    state.session_menu_open.set(false);
    let Some(id) = state.store.borrow().active_id().map(str::to_owned) else {
        return;
    };
    match action {
        "Rename" => {
            let title = state.store.borrow().display_title(&id);
            state.rename_text.set(title);
            state.rename_open.set(true);
        }
        "CopyId" => {
            clipboard::with(|clipboard| clipboard.set(id));
        }
        _ => {
            let mut store = state.store.borrow_mut();
            match action {
                "Pin" => store.toggle_pin(&id),
                "Fork" => {
                    store.fork(None);
                }
                "Compact" => {
                    store.compact();
                }
                "Export" => {
                    store.export();
                }
                "Close" => store.close_active(),
                "Archive" => store.archive(&id),
                _ => {}
            }
            drop(store);
            state.refresh();
        }
    }
}

/// Builds the ellipsis menu as a smudge popup overlay so every row can
/// carry an icon.
fn session_menu(state: &Rc<AppState>) -> impl IntoElement + use<> {
    let toggle_open = state.session_menu_open.clone();
    let menu_open = state.session_menu_open.clone();
    let expanded = menu_open.clone();
    let state = Rc::clone(state);
    panel()
        .row()
        .width(px(24.0))
        .height(px(24.0))
        .align_items(Align::Center)
        .justify_content(Justify::Center)
        .corner_radius(RadiusToken::SMALL)
        .hover(|p| p.background(ColorToken::SURFACE_HOVER))
        .focusable()
        .role(Role::Button)
        .accessible_label("Session actions")
        .accessible_expanded(move || expanded.get())
        .on_press(move || toggle_open.update(|open| *open = !*open))
        .child(icon(ELLIPSIS_GLYPH, ColorToken::TEXT_MUTED))
        .overlay(menu_open, Placement::BelowEnd, move || menu_panel(&state))
}
