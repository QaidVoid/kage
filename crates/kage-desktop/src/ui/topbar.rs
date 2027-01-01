//! The top chrome above the conversation column.
//!
//! It follows the egui shell's top bar: a 48px strip whose crumbs read at
//! 13px in the palette's muted, ghost and strong inks, the fork and working
//! pills on the soft fill, and 28px ghost toggles at the end. The session
//! menu opens under the ellipsis button as a 220px panel of 28px rows, each
//! led by a 12px icon, with Compact dimmed while a turn runs. The pure
//! helpers are plain functions so a headless test can check what the chrome
//! promises without a window.

use std::cell::RefCell;
use std::rc::Rc;

use smudge::core::clipboard;
use smudge::core::element::Placement;
use smudge::core::input::{Handled, Key};
use smudge::core::semantics::Role;
use smudge::core::style::Edges;
use smudge::core::theme::ColorValue;
use smudge::core::window::Cursor;
use smudge::image::ImageSource;
use smudge::prelude::*;

use super::brand;
use super::bridge::AppState;
use super::kage_palette::{
    KAGE_ACCENT_BD, KAGE_FAINT, KAGE_FILL, KAGE_FILL_HOVER, KAGE_GHOST, KAGE_HOVER, KAGE_INK,
    KAGE_INK_STRONG, KAGE_LINE, KAGE_MENU, KAGE_MUTED, KAGE_SELECTED,
};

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
        .padding_edges(Edges {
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
            button("Close")
                .cursor(Cursor::Pointer)
                .on_press(move || open.set(false))
        })
}

/// The top bar's height, in logical pixels.
pub const TOPBAR_HEIGHT: f32 = 48.0;

/// The crumb text size, the egui shell's 13px small face.
pub const CRUMB_TEXT: f32 = 13.0;
/// The widest the project name gets before the session title.
const CRUMB_PROJECT_MAX: f32 = 160.0;

/// The session menu row's label size, the egui shell's 13px small face.
pub const MENU_TEXT: f32 = 13.0;

/// The pill text size, the egui shell's 12px extra small face.
pub const PILL_TEXT: f32 = 12.0;

/// The pill's height, the egui shell's 24px.
pub const PILL_HEIGHT: f32 = 24.0;

/// The ghost icon button's side, the egui shell's 28px.
pub const GHOST_SIZE: f32 = 28.0;

/// The session menu's width, the egui shell's 220px floor.
pub const MENU_WIDTH: f32 = 220.0;

/// One session menu row's height, the egui shell's 28px.
pub const MENU_ROW_HEIGHT: f32 = 28.0;

/// The session menu's icon side, the egui shell's 12px.
pub const MENU_ICON: f32 = 12.0;

/// The space between the ellipsis button and the menu under it.
pub const MENU_GAP: f32 = 4.0;

/// The inline rename field's width, the egui shell's 260px floor.
pub const RENAME_WIDTH: f32 = 260.0;

/// The inline rename field's vertical padding inside its 2px border,
/// which brings one line of text to the egui shell's 26px input.
const RENAME_PAD_Y: f32 = 2.0;

/// The sidebar toggle's icon name.
pub const SIDEBAR_GLYPH: &str = "panel-left";

/// The workbench toggle's icon name.
pub const WORKBENCH_GLYPH: &str = "panel-right";

/// The ellipsis icon's name.
pub const ELLIPSIS_GLYPH: &str = "ellipsis";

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
/// An external agent keeps its own history, so its sessions go without
/// Rename, Fork, Compact and Export.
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
        "Fork" => "git-fork",
        "Compact" => "layers",
        "Export" => "external-link",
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

/// A Lucide icon tinted with a theme token, held in a fixed box.
fn icon(name: &'static str, size: f32, tint: ColorToken) -> impl IntoElement {
    let source: Rc<RefCell<Option<ImageSource>>> = Rc::new(RefCell::new(None));
    let make = {
        let source = Rc::clone(&source);
        move || {
            let mut slot = source.borrow_mut();
            let image_source = slot.get_or_insert_with(|| brand::icon_image(name)).clone();
            image(move || image_source.image())
                .tint(tint)
                .width(px(size))
                .height(px(size))
        }
    };
    row()
        .width(px(size))
        .height(px(size))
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
    let crumb_shown = crumb_active.clone();
    let rename_text_for_press = state.rename_text.clone();
    let field_text = state.rename_text.clone();
    let field_store = Rc::clone(&state.store);
    let field_commit = state.rename_open.clone();
    let field_cancel = state.rename_open.clone();

    row()
        .align_items(Align::Center)
        .gap(Size {
            width: 8.0,
            height: 0.0,
        })
        .height(px(TOPBAR_HEIGHT))
        .shrink(0.0)
        .padding_edges(Edges {
            top: 0.0,
            right: 10.0,
            bottom: 0.0,
            left: 14.0,
        })
        .child({
            let open = sidebar_open.clone();
            let shown = sidebar_open.clone();
            show(
                move || !shown.get(),
                move || {
                    let open = open.clone();
                    square_button(SIDEBAR_GLYPH, move || open.update(|shown| *shown = !*shown))
                },
            )
        })
        .child(
            show(
                move || !crumb_show.get() && crumb_shown.get().is_some(),
                move || {
                    let store = Rc::clone(&crumb_store);
                    let title_store = Rc::clone(&crumb_store);
                    let titles = crumb_titles.clone();
                    let project = crumb_project.clone();
                    let active = crumb_active.clone();
                    let press_open = crumb_open.clone();
                    let press_text = rename_text_for_press.clone();
                    let press_store = Rc::clone(&store);
                    // A second press inside the window opens the rename field,
                    // standing in for egui's double click.
                    let last_press = RwSignal::new(None::<web_time::Instant>);
                    panel()
                        .min_width(px(0.0))
                        .padding_xy(Size {
                            width: 4.0,
                            height: 2.0,
                        })
                        .corner_radius(RadiusToken::SMALL)
                        .hover(|patch| patch.background(ColorToken::SURFACE_HOVER))
                        .activate_on_keys()
                        .role(Role::Button)
                        .accessible_label("Session title, press twice to rename")
                        .child(
                            row()
                                .gap(Size {
                                    width: 6.0,
                                    height: 0.0,
                                })
                                .align_items(Align::Center)
                                .child(
                                    label(move || {
                                        let data = store.borrow();
                                        let cwd = active
                                            .get()
                                            .as_deref()
                                            .and_then(|id| data.state().session(id))
                                            .and_then(|session| session.cwd.clone());
                                        let fallback = project.get();
                                        project_from_cwd(cwd.as_deref(), &fallback)
                                    })
                                    .font_size(CRUMB_TEXT)
                                    .text_color(KAGE_MUTED)
                                    .max_lines(Some(1))
                                    .max_width(px(CRUMB_PROJECT_MAX))
                                    .shrink(0.0),
                                )
                                .child(label("/").font_size(CRUMB_TEXT).text_color(KAGE_GHOST))
                                .child(
                                    label(move || {
                                        let _ = titles.get();
                                        let data = title_store.borrow();
                                        match data.active_id() {
                                            Some(id) => data.display_title(id),
                                            None => String::new(),
                                        }
                                    })
                                    .font_size(CRUMB_TEXT)
                                    .text_color(KAGE_INK_STRONG)
                                    .max_lines(Some(1))
                                    .min_width(px(0.0)),
                                ),
                        )
                        .cursor(Cursor::Pointer)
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
            )
            .min_width(px(0.0)),
        )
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
                    .width(px(RENAME_WIDTH))
                    .padding_xy(Size {
                        width: 12.0,
                        height: RENAME_PAD_Y,
                    })
                    .background(ColorToken::SURFACE)
                    .border(2.0)
                    .border_color(KAGE_ACCENT_BD)
                    .corner_radius(12.0)
                    .autofocus()
                    .on_focus_within({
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
                        .height(px(PILL_HEIGHT))
                        .padding_xy(Size {
                            width: 9.0,
                            height: 0.0,
                        })
                        .align_items(Align::Center)
                        .background(KAGE_FILL)
                        .corner_radius(PILL_HEIGHT / 2.0)
                        .child(label("fork").font_size(PILL_TEXT).text_color(KAGE_MUTED))
                },
            )
        })
        .child({
            // The working pill: the run's verb, how long it has gone and
            // the tokens it received.
            let pill_store = Rc::clone(&state.store);
            let pill_rows = state.transcript_rows.clone();
            let running = move || {
                let _ = pill_rows.get();
                let data = pill_store.borrow();
                data.active_session()
                    .filter(|session| session.in_flight() || session.compacting)
                    .map(|session| {
                        let elapsed = data
                            .timings(&session.id)
                            .and_then(|times| times.running_for())
                            .unwrap_or_default();
                        (session.compacting, elapsed, session.received())
                    })
            };
            let running_body = running.clone();
            show(
                move || running().is_some(),
                move || {
                    let running = running_body.clone();
                    let beat = super::every_second();
                    let text = move || {
                        beat.get();
                        let (compacting, elapsed, received) = running().unwrap_or_default();
                        format!(
                            "{} {}",
                            if compacting { "Compacting" } else { "Working" },
                            crate::clock::duration(elapsed.as_secs() as i64)
                        ) + &received.map_or_else(String::new, |tokens| {
                            format!(
                                " \u{b7} \u{2193} {} tokens",
                                super::agent_card::short_tokens(tokens)
                            )
                        })
                    };
                    row()
                        .gap(Size {
                            width: 6.0,
                            height: 0.0,
                        })
                        .height(px(PILL_HEIGHT))
                        .padding_xy(Size {
                            width: 9.0,
                            height: 0.0,
                        })
                        .align_items(Align::Center)
                        .shrink(0.0)
                        .background(KAGE_FILL)
                        .corner_radius(PILL_HEIGHT / 2.0)
                        .child(brand::working_mark(14.0))
                        .child(
                            label(text)
                                .font_size(PILL_TEXT)
                                .max_lines(Some(1))
                                .text_color(KAGE_MUTED),
                        )
                },
            )
            .shrink(0.0)
        })
        .child({
            let active = state.active_session.clone();
            let state = Rc::clone(state);
            show(move || active.get().is_some(), move || session_menu(&state)).shrink(0.0)
        })
        .child({
            let open = workbench_open.clone();
            let selected = workbench_open.clone();
            square_button_selected(
                WORKBENCH_GLYPH,
                move || selected.get(),
                move || open.update(|shown| *shown = !*shown),
            )
        })
}

/// A compact square ghost icon button, filled while `selected` holds, as the
/// egui shell fills a toggle while what it opens is visible.
fn square_button_selected(
    name: &'static str,
    selected: impl Fn() -> bool + 'static,
    on_press: impl FnMut() + 'static,
) -> impl IntoElement {
    panel()
        .width(px(GHOST_SIZE))
        .height(px(GHOST_SIZE))
        .shrink(0.0)
        .align_items(Align::Center)
        .justify_content(Justify::Center)
        .focusable()
        .activate_on_keys()
        .role(Role::Button)
        .corner_radius(8.0)
        .background(move || {
            if selected() {
                ColorValue::Token(KAGE_FILL_HOVER)
            } else {
                ColorValue::Literal(Color::TRANSPARENT)
            }
        })
        .hover(|patch| patch.background(KAGE_FILL_HOVER))
        .pressed(|patch| patch.background(KAGE_SELECTED))
        .child(icon(name, 16.0, KAGE_INK))
        .accessible_label(name)
        .cursor(Cursor::Pointer)
        .on_press(on_press)
}

/// A compact square ghost icon button for a control with no selected state.
fn square_button(name: &'static str, on_press: impl FnMut() + 'static) -> impl IntoElement {
    square_button_selected(name, || false, on_press)
}

/// One row of the session menu: a 12px icon, its text and the action it runs,
/// on the egui shell's 28px row with the hover fill inset 4px.
fn menu_row(action: &'static str, enabled: bool, on_press: impl FnMut() + 'static) -> AnyElement {
    let hovered = RwSignal::new(false);
    let fill = hovered.clone();
    let (name, text) = (action_icon(action), action_label(action));
    let ink = if enabled { KAGE_INK } else { KAGE_FAINT };
    row()
        .width(pct(100.0))
        .height(px(MENU_ROW_HEIGHT))
        .padding_xy(Size {
            width: 4.0,
            height: 0.0,
        })
        .align_items(Align::Center)
        .child(
            row()
                .width(pct(100.0))
                .height(pct(100.0))
                .align_items(Align::Center)
                .padding_xy(Size {
                    width: 8.0,
                    height: 0.0,
                })
                .gap(Size {
                    width: 7.0,
                    height: 0.0,
                })
                .corner_radius(6.0)
                .background(move || {
                    if enabled && fill.get() {
                        ColorValue::Token(KAGE_HOVER)
                    } else {
                        ColorValue::Literal(Color::TRANSPARENT)
                    }
                })
                .on_hover(move |inside| hovered.set(inside))
                .child(icon(name, MENU_ICON, ink))
                .child(label(text).font_size(MENU_TEXT).text_color(ink)),
        )
        .activate_on_keys()
        .role(Role::Button)
        .accessible_label(text)
        .disabled(!enabled)
        .cursor(Cursor::Pointer)
        .on_press(on_press)
        .into_any()
}

/// The egui shell's divider: a 1px rule with air above and below.
fn menu_divider() -> impl IntoElement {
    panel()
        .height(px(1.0))
        .margin(px(4.0))
        .background(KAGE_LINE)
}

/// Builds the session menu panel for session `id`, with an icon on every row
/// and Compact dimmed while that session's turn runs.
#[must_use]
pub(super) fn session_menu_panel(id: &str, state: &Rc<AppState>) -> Element<Panel> {
    let (pinned, running, external) = {
        let store = state.store.borrow();
        (
            store.prefs().pinned.contains(id),
            store
                .state()
                .session(id)
                .is_some_and(|session| session.in_flight()),
            store
                .state()
                .session(id)
                .is_some_and(|session| session.external_agent.is_some()),
        )
    };
    let mut panel = column()
        .width(px(MENU_WIDTH))
        .padding_edges(Edges {
            top: 2.0,
            right: 0.0,
            bottom: 2.0,
            left: 0.0,
        })
        .background(KAGE_MENU)
        .border(1.0)
        .border_color(KAGE_LINE)
        .corner_radius(8.0);
    let id = id.to_owned();
    for action in SESSION_MENU_ACTIONS {
        if external && matches!(action, "Rename" | "Fork" | "Compact" | "Export") {
            continue;
        }
        if action == "Close" {
            panel = panel.child(menu_divider());
        }
        let shown = if action == "Pin" && pinned {
            "Unpin"
        } else {
            action
        };
        let enabled = action != "Compact" || !running;
        let (row_state, row_id) = (Rc::clone(state), id.clone());
        let row_open = state.session_menu_open.clone();
        panel = panel.child(menu_row(shown, enabled, move || {
            run_action(&row_state, action, &row_id);
            row_open.set(false);
        }));
    }
    panel
}

/// Runs a menu action against session `id`.
///
/// Actions the store binds to its active session first make `id` active, so
/// a row's menu acts on its own session. Copy session ID copies `id` as it
/// stands, without moving the selection.
fn run_action(state: &AppState, action: &str, id: &str) {
    if matches!(action, "Rename" | "Fork" | "Compact" | "Export" | "Close") {
        let mut store = state.store.borrow_mut();
        if store.active_id() != Some(id) {
            store.set_active(id.to_owned());
        }
    }
    match action {
        "Rename" => {
            let title = state.store.borrow().display_title(id);
            state.refresh();
            state.rename_text.set(title);
            state.rename_open.set(true);
        }
        "CopyId" => {
            clipboard::with(|clipboard| clipboard.set(id.to_owned()));
        }
        _ => {
            let mut store = state.store.borrow_mut();
            match action {
                "Pin" => store.toggle_pin(id),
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
                "Archive" => store.archive(id),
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
        .width(px(GHOST_SIZE))
        .height(px(GHOST_SIZE))
        .align_items(Align::Center)
        .justify_content(Justify::Center)
        .corner_radius(8.0)
        .hover(|p| p.background(KAGE_FILL_HOVER))
        .activate_on_keys()
        .role(Role::Button)
        .accessible_label("Session actions")
        .accessible_expanded(move || expanded.get())
        .cursor(Cursor::Pointer)
        .on_press(move || toggle_open.update(|open| *open = !*open))
        .child(icon(ELLIPSIS_GLYPH, 16.0, KAGE_INK))
        .overlay(menu_open, Placement::BelowEnd, move || {
            let id = state
                .store
                .borrow()
                .active_id()
                .map(str::to_owned)
                .unwrap_or_default();
            // The reference drops its menu 4px under the button; the spacer
            // keeps the gap out of the panel's own edges.
            column()
                .child(panel().height(px(MENU_GAP)).width(px(MENU_WIDTH)))
                .child(session_menu_panel(&id, &state))
        })
}
