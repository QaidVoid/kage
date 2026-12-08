//! Click the desktop chrome through the mounted shell's pointer routing.

use std::rc::Rc;

use kage_client::{Frame, RequestId};
use kage_desktop::prefs::Prefs;
use kage_desktop::store::Store;
use kage_desktop::transport::Event;
use kage_desktop::ui::bridge::AppState;
use kage_desktop::ui::overlays::Splash;
use kage_desktop::ui::{root_view, theme::theme_for};
use serde_json::json;
use smudge::core::app::{App, AppConfig, RepaintMode};
use smudge::core::clipboard::{Clipboard, MemoryClipboard};
use smudge::core::input::{InputEvent, Key, KeyEvent, Modifiers, PointerButton};
use smudge::core::window::WindowState;
use smudge::prelude::*;

const FIRST_PROMPT: &str = "Original conversation";
const SECOND_PROMPT: &str = "Other conversation";

fn request(frames: Vec<Frame>, name: &str) -> (RequestId, serde_json::Value) {
    frames
        .into_iter()
        .find_map(|frame| match frame {
            Frame::Request { id, method, params } if method == name => Some((id, params)),
            _ => None,
        })
        .unwrap_or_else(|| panic!("expected a {name} request"))
}

fn session_opened(request: RequestId, id: &str) -> Frame {
    Frame::Success {
        id: request,
        result: json!({"sessionId": id}),
    }
}

fn add_conversation(store: &mut Store, id: &str, title: &str, dir: &str) {
    store.set_project(Some(dir.to_owned()));
    store.new_session();
    let (id_requested, _) = request(store.take_outgoing(), "session/new");
    store.absorb(session_opened(id_requested, id));
    store.absorb(Frame::Notification {
        method: "session/update".to_owned(),
        params: json!({"sessionId": id, "update": {
            "sessionUpdate": "user_message_chunk", "content": {"type": "text", "text": title},
        }}),
    });
}

fn shell() -> (App, Rc<AppState>) {
    TextSystem::bundled_only().install();
    let mut store = Store::new("/workspace/default", false).with_prefs(Prefs {
        group_by_project: true,
        ..Prefs::default()
    });
    add_conversation(&mut store, "first", FIRST_PROMPT, "/workspace/front");
    add_conversation(&mut store, "second", SECOND_PROMPT, "/workspace/back");
    store.set_project(None);
    store.set_active("first");
    let (reload, _) = request(store.take_outgoing(), "_kage/session/history");
    store.absorb(Frame::Success {
        id: reload,
        result: json!({"updates": [
            {"sessionUpdate": "user_message_chunk", "content": {"type": "text", "text": FIRST_PROMPT}},
        ]}),
    });
    let state = Rc::new(AppState::new(store));
    state.refresh();
    state.splash.set(Splash::Gone);
    let mounted = Rc::clone(&state);
    let size = Size::new(1100.0, 760.0);
    let mut app = App::new(
        AppConfig {
            viewport: size,
            scale: 1.0,
            clear_color: Color::WHITE,
            repaint: RepaintMode::Damage,
        },
        move || root_view(&mounted),
    );
    app.set_window_state(WindowState::default().with_size(size));
    app.set_theme(theme_for(true));
    app.frame();
    app.frame();
    (app, state)
}

fn click_at(app: &mut App, x: f32, y: f32) {
    let position = Point { x, y };
    app.handle_event(InputEvent::PointerMoved { position });
    app.handle_event(InputEvent::PointerDown {
        position,
        button: PointerButton::Primary,
    });
    app.handle_event(InputEvent::PointerUp {
        position,
        button: PointerButton::Primary,
    });
    app.frame();
}

fn click(app: &mut App, name: &str) {
    click_right_of(app, name, 0.0);
}

fn click_right_of(app: &mut App, name: &str, left: f32) {
    let bounds = app
        .semantics_nodes()
        .into_iter()
        .find(|node| {
            (node.label.as_deref() == Some(name) || node.value.as_deref() == Some(name))
                && node.bounds.x0 >= left
        })
        .unwrap_or_else(|| panic!("missing visible control {name:?}"))
        .bounds;
    assert!(
        bounds.width() > 0.0 && bounds.height() > 0.0,
        "{name:?} has no hit area"
    );
    click_at(
        app,
        bounds.x0 + bounds.width() / 2.0,
        bounds.y0 + bounds.height() / 2.0,
    );
}

fn key(app: &mut App, key: Key) {
    app.handle_event(InputEvent::Key(KeyEvent {
        key,
        pressed: true,
        repeat: false,
        modifiers: Modifiers::default(),
        text: None,
    }));
    app.frame();
}

#[test]
fn sidebar_new_session_waits_for_a_welcome_prompt() {
    let (mut app, state) = shell();
    assert_eq!(state.active_session.get().as_deref(), Some("first"));
    assert!(
        state
            .transcript_lines
            .get()
            .iter()
            .any(|line| line == FIRST_PROMPT)
    );
    click_at(&mut app, 56.0, 48.0);
    assert!(
        state.welcome_open.get(),
        "clicking New session should replace the active transcript"
    );
    assert_eq!(state.store.borrow().active_id(), None);
    assert!(state.store.borrow_mut().take_outgoing().is_empty());

    let suggestion = "Find the failing tests and fix them";
    click(&mut app, suggestion);
    assert_eq!(state.composer_text.get().to_string(), suggestion);
    click(&mut app, "Send or interrupt");
    let (opening, params) = request(state.store.borrow_mut().take_outgoing(), "session/new");
    assert_eq!(params["cwd"], "/workspace/default");
    state.apply_event(&Event::Frame(session_opened(opening, "fresh")));
    app.frame();
    let (_, params) = request(state.store.borrow_mut().take_outgoing(), "session/prompt");
    assert_eq!(params["sessionId"], "fresh");
    assert_eq!(params["prompt"][0]["text"], suggestion);
    assert_eq!(state.active_session.get().as_deref(), Some("fresh"));
    assert!(state.store.borrow().state().session("first").is_some());
}

#[test]
fn sidebar_search_opens_a_fresh_palette_and_switches_sessions() {
    let (mut app, state) = shell();
    click_at(&mut app, 56.0, 81.0);
    assert!(
        state.palette_open.get(),
        "Search should open the Ctrl+K palette"
    );
    assert!(!state.find_panel_open.get());
    for c in ["o", "t", "h", "e", "r"] {
        key(&mut app, Key::Character(c.to_owned()));
    }
    assert_eq!(state.palette_query.get(), "other");
    click_right_of(&mut app, SECOND_PROMPT, 270.0);
    assert!(!state.palette_open.get());
    assert_eq!(state.active_session.get().as_deref(), Some("second"));
    assert_only_reloads(&state, "second");

    click_at(&mut app, 56.0, 81.0);
    assert!(state.palette_open.get());
    assert_eq!(state.palette_query.get(), "");
    for c in ["n", "e", "w"] {
        key(&mut app, Key::Character(c.to_owned()));
    }
    click_right_of(&mut app, "New session", 270.0);
    assert!(!state.palette_open.get());
    assert!(state.welcome_open.get());
    assert!(state.store.borrow_mut().take_outgoing().is_empty());
}

#[test]
fn clicking_a_sidebar_session_switches_to_it_and_only_reloads_its_window() {
    let (mut app, state) = shell();
    click(&mut app, SECOND_PROMPT);
    assert_eq!(state.active_session.get().as_deref(), Some("second"));
    assert_only_reloads(&state, "second");
}

/// Asserts that the switch to the idle session `id`, which let go of its
/// transcript when it was left, sent nothing but the ask for its latest
/// window.
fn assert_only_reloads(state: &AppState, id: &str) {
    let outgoing = state.store.borrow_mut().take_outgoing();
    assert!(
        matches!(outgoing.as_slice(), [Frame::Request { method, params, .. }]
            if method == "_kage/session/history" && params["sessionId"] == id),
        "{outgoing:?}"
    );
}

#[test]
fn session_menu_copies_id_then_closes_to_welcome() {
    let (mut app, state) = shell();
    let mut clipboard = MemoryClipboard::default();
    app.set_clipboard(Box::new(clipboard.clone()));
    click(&mut app, "Session actions");
    assert!(state.session_menu_open.get());
    click(&mut app, "Copy session ID");
    assert_eq!(clipboard.get().as_deref(), Some("first"));
    assert!(!state.session_menu_open.get());
    click(&mut app, "Session actions");
    click(&mut app, "Close session");
    assert!(!state.session_menu_open.get());
    assert!(state.welcome_open.get());
    assert_eq!(state.active_session.get(), None);
}

#[test]
fn session_menu_rename_cancels_on_escape_and_sends_once_on_enter() {
    let (mut app, state) = shell();
    click(&mut app, "Session actions");
    click(&mut app, "Rename");
    assert!(state.rename_open.get());
    key(&mut app, Key::Character("x".to_owned()));
    assert_ne!(state.rename_text.get(), FIRST_PROMPT);
    key(&mut app, Key::Escape);
    assert!(!state.rename_open.get());
    assert!(state.store.borrow_mut().take_outgoing().is_empty());

    click(&mut app, "Session actions");
    click(&mut app, "Rename");
    assert_eq!(state.rename_text.get(), FIRST_PROMPT);
    key(&mut app, Key::Character("y".to_owned()));
    let title = state.rename_text.get();
    key(&mut app, Key::Enter);
    assert!(!state.rename_open.get());
    let frames = state.store.borrow_mut().take_outgoing();
    assert_eq!(frames.len(), 1);
    let (_, params) = request(frames, "_kage/session/rename");
    assert_eq!(params["title"], title);
    assert_eq!(params["sessionId"], "first");
}

#[test]
fn project_plus_prepares_that_project_without_opening_an_empty_session() {
    let (mut app, state) = shell();
    click(&mut app, "New session in back");
    assert!(state.welcome_open.get());
    assert_eq!(state.project_name.get(), "back");
    assert!(state.store.borrow_mut().take_outgoing().is_empty());
    click(&mut app, SECOND_PROMPT);
    assert_eq!(state.active_session.get().as_deref(), Some("second"));
}

#[test]
fn sidebar_grouping_button_switches_between_projects_and_a_flat_list() {
    let (mut app, _) = shell();
    click(&mut app, "Show as one list");
    assert!(!has_control(&app, "New session in back"));
    assert!(has_control(&app, SECOND_PROMPT));
    click(&mut app, "Group by project");
    assert!(has_control(&app, "New session in back"));
}

#[test]
fn panel_buttons_hide_and_restore_the_sidebar_and_open_the_workbench() {
    let (mut app, state) = shell();
    click(&mut app, "Hide sidebar");
    assert!(!state.sidebar_open.get());
    assert!(!has_control(&app, "New session"));
    click(&mut app, "panel-left");
    assert!(state.sidebar_open.get());
    assert!(has_control(&app, "New session"));
    click(&mut app, "panel-right");
    assert!(state.workbench_open.get());
    click(&mut app, "Close workbench");
    assert!(!state.workbench_open.get());
    click(&mut app, "Settings");
    assert!(state.settings_open.get());
}

fn has_control(app: &App, name: &str) -> bool {
    app.semantics_nodes().iter().any(|node| {
        node.label.as_deref() == Some(name)
            && node.bounds.width() > 0.0
            && node.bounds.height() > 0.0
    })
}

#[test]
fn opening_new_session_from_a_populated_sidebar_focuses_the_visible_draft() {
    let (mut app, state) = shell();
    {
        let mut store = state.store.borrow_mut();
        for n in 0..60 {
            add_conversation(
                &mut store,
                &format!("previous-{n}"),
                &format!("Earlier session {n}"),
                "/workspace/front",
            );
        }
        store.set_active("first");
    }
    state.refresh();
    let size = Size::new(960.0, 640.0);
    app.set_window_state(WindowState::default().with_size(size));
    app.set_viewport(size, 1.0);
    app.frame();

    click(&mut app, "New session");
    assert!(state.sidebar_open.get());
    assert!(state.welcome_open.get());
    let input = app
        .semantics_nodes()
        .into_iter()
        .find(|node| node.role == smudge::core::semantics::Role::MultilineTextInput)
        .expect("the new session has a draft field");
    assert!(input.bounds.x0 > 270.0 && input.bounds.x1 <= size.width);
    assert!(
        input.bounds.y0 > 0.0 && input.bounds.y1 <= size.height,
        "draft bounds: {:?}",
        input.bounds
    );
    key(&mut app, Key::Character("a".to_owned()));
    assert_eq!(state.composer_text.get().to_string(), "a");
}
