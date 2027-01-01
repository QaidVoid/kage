//! Click the desktop chrome through the mounted shell's pointer routing.

use std::cell::RefCell;
use std::rc::Rc;

use kage_client::wire::BlobContent;
use kage_client::{Draft, Frame, MAX_PROMPT_BYTES, RequestId};
use kage_desktop::prefs::Prefs;
use kage_desktop::store::Store;
use kage_desktop::transport::{Event, State};
use kage_desktop::ui::bridge::AppState;
use kage_desktop::ui::overlays::Splash;
use kage_desktop::ui::{root_view, theme::theme_for};
use serde_json::json;
use smudge::core::app::{App, AppConfig, RepaintMode};
use smudge::core::channel::UiSender;
use smudge::core::clipboard::{Clipboard, MemoryClipboard, PastedImage, Reading};
use smudge::core::dropped_file::DroppedFile;
use smudge::core::input::{InputEvent, Key, KeyEvent, Modifiers, PointerButton};
use smudge::core::semantics::Checked;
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

/// An engine version long enough to crowd the sidebar header.
const VERSION_SHOWN: &str = "0.15.2 (abc1234 2026-12-08)";

fn shell() -> (App, Rc<AppState>) {
    shell_of_engine(None)
}

/// Mounts the shell on a store whose engine, when `version` is given,
/// reported that version in its handshake.
fn shell_of_engine(version: Option<&str>) -> (App, Rc<AppState>) {
    TextSystem::bundled_only().install();
    let mut store = Store::new("/workspace/default", false).with_prefs(Prefs {
        group_by_project: true,
        ..Prefs::default()
    });
    store.set_connect(State::Connected);
    if let Some(version) = version {
        store.handshake(false);
        let (asked, _) = request(store.take_outgoing(), "initialize");
        store.absorb(Frame::Success {
            id: asked,
            result: json!({
                "protocolVersion": 1,
                "agentCapabilities": {},
                "agentInfo": {"name": "kage", "version": version},
            }),
        });
        store.take_outgoing();
    }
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
            clear_color: Color::WHITE.into(),
            repaint: RepaintMode::Damage,
        },
        move || root_view(&mounted),
    );
    app.set_window_state(WindowState::default().with_size(size));
    theme_for(true).install(&mut app);
    app.frame();
    app.frame();
    (app, state)
}

fn click_at(app: &mut App, x: f32, y: f32) {
    press_at(app, x, y);
    app.frame();
}

/// Clicks without drawing a frame after it.
fn press_at(app: &mut App, x: f32, y: f32) {
    let position = Point { x, y };
    app.handle_event(InputEvent::PointerMoved {
        pointer: smudge::core::input::Pointer::MOUSE,
        position,
    });
    app.handle_event(InputEvent::PointerDown {
        pointer: smudge::core::input::Pointer::MOUSE,
        position,
        button: PointerButton::Primary,
    });
    app.handle_event(InputEvent::PointerUp {
        pointer: smudge::core::input::Pointer::MOUSE,
        position,
        button: PointerButton::Primary,
    });
}

fn shows(app: &App, name: &str) -> bool {
    app.semantics_nodes()
        .iter()
        .any(|node| node.label.as_deref() == Some(name) || node.value.as_deref() == Some(name))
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
    let text = match &key {
        Key::Character(typed) => Some(typed.clone()),
        _ => None,
    };
    app.handle_event(InputEvent::Key(KeyEvent {
        key,
        pressed: true,
        repeat: false,
        modifiers: Modifiers::default(),
        text,
    }));
    app.frame();
}

#[test]
fn sidebar_new_session_waits_for_a_welcome_prompt() {
    let (mut app, state) = shell();
    assert_eq!(state.active_session.get().as_deref(), Some("first"));
    assert!(state.lines().iter().any(|line| line == FIRST_PROMPT));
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
    assert!(!state.find_open.get());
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

#[test]
fn the_panel_toggles_draw_their_icons_centered() {
    let (mut app, _) = shell();
    let (width, height) = (1100_u32, 760_u32);
    let mut renderer = smudge_cpu::CpuRenderer::new(width, height);
    app.set_repaint_mode(RepaintMode::Full);
    let boxes = ["panel-right", "Hide sidebar"].map(|name| {
        let bounds = app
            .semantics_nodes()
            .into_iter()
            .find(|node| node.label.as_deref() == Some(name))
            .unwrap_or_else(|| panic!("missing {name:?}"))
            .bounds;
        (
            name,
            (bounds.x0.ceil() as u32, bounds.y0.ceil() as u32),
            (bounds.x1.floor() as u32, bounds.y1.floor() as u32),
        )
    });
    let ink_of = |pixels: &[u8], (x0, y0): (u32, u32), (x1, y1): (u32, u32)| {
        let at = |x: u32, y: u32| {
            let i = ((y * width + x) * 4) as usize;
            [pixels[i], pixels[i + 1], pixels[i + 2]]
        };
        let ground = at(x0, y0);
        (y0..y1)
            .flat_map(|y| (x0..x1).map(move |x| (x, y)))
            .filter(|&(x, y)| at(x, y).iter().zip(ground).any(|(a, b)| a.abs_diff(b) > 40))
            .collect::<Vec<(u32, u32)>>()
    };
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
    let pixels = loop {
        renderer.render(&app.frame());
        let pixels = renderer.pixels().to_vec();
        let drawn = boxes
            .iter()
            .all(|&(_, start, end)| !ink_of(&pixels, start, end).is_empty());
        if drawn || std::time::Instant::now() > deadline {
            break pixels;
        }
        std::thread::sleep(std::time::Duration::from_millis(5));
    };
    for (name, (x0, y0), (x1, y1)) in boxes {
        let ink = ink_of(&pixels, (x0, y0), (x1, y1));
        assert!(!ink.is_empty(), "{name:?} draws no icon");
        let span = |pick: fn(&(u32, u32)) -> u32| {
            let values = ink.iter().map(pick);
            (values.clone().min().unwrap(), values.max().unwrap())
        };
        let (ix0, ix1) = span(|p| p.0);
        let (iy0, iy1) = span(|p| p.1);
        let ink_center = ((ix0 + ix1) as f32 / 2.0, (iy0 + iy1) as f32 / 2.0);
        let box_center = ((x0 + x1 - 1) as f32 / 2.0, (y0 + y1 - 1) as f32 / 2.0);
        assert!(
            (ink_center.0 - box_center.0).abs() <= 1.0
                && (ink_center.1 - box_center.1).abs() <= 1.0,
            "{name:?} ink centers at {ink_center:?} in a box centered at {box_center:?}"
        );
    }
}

#[test]
fn a_focused_panel_toggle_shows_its_focus_ring() {
    let (mut app, _) = shell();
    let (width, height) = (1100_u32, 760_u32);
    let mut renderer = smudge_cpu::CpuRenderer::new(width, height);
    app.set_repaint_mode(RepaintMode::Full);
    let toggle = app
        .semantics_nodes()
        .into_iter()
        .find(|node| node.label.as_deref() == Some("panel-right"))
        .expect("the topbar has its panel toggle");
    let beside = |renderer: &smudge_cpu::CpuRenderer| {
        let pixels = renderer.pixels();
        let (x0, x1) = (
            toggle.bounds.x0.ceil() as u32,
            toggle.bounds.x1.floor() as u32,
        );
        let y = (toggle.bounds.y0 + toggle.bounds.y1) as u32 / 2;
        [x0 - 3, x1 + 2].map(|x| {
            let i = ((y * width + x) * 4) as usize;
            [pixels[i], pixels[i + 1], pixels[i + 2]]
        })
    };
    for _ in 0..2 {
        renderer.render(&app.frame());
    }
    let resting = beside(&renderer);
    for _ in 0..100 {
        if app.focused() == Some(toggle.id) {
            break;
        }
        key(&mut app, Key::Tab);
    }
    assert_eq!(app.focused(), Some(toggle.id), "Tab reaches the toggle");
    for _ in 0..2 {
        renderer.render(&app.frame());
    }
    let focused = beside(&renderer);
    assert!(
        resting.iter().zip(focused).all(|(a, b)| a != &b),
        "the focus draws a ring on both sides: {resting:?} to {focused:?}"
    );
}

#[test]
fn the_sidebar_fills_the_width_its_divider_gives_it() {
    let (mut app, state) = shell_of_engine(Some(VERSION_SHOWN));
    state.sidebar_ratio.set(420.0 / 1100.0);
    app.frame();
    app.frame();
    let toggle = app
        .semantics_nodes()
        .into_iter()
        .find(|node| node.label.as_deref() == Some("Hide sidebar"))
        .expect("the sidebar header has its toggle")
        .bounds;
    assert!(
        toggle.x1 > 380.0 && toggle.x1 <= 420.0,
        "the header's right edge follows the divider: {toggle:?}"
    );

    state.sidebar_ratio.set(200.0 / 1100.0);
    app.frame();
    app.frame();
    let toggle = app
        .semantics_nodes()
        .into_iter()
        .find(|node| node.label.as_deref() == Some("Hide sidebar"))
        .expect("the sidebar header has its toggle")
        .bounds;
    assert!(
        toggle.x1 <= 200.0,
        "at its narrowest the header still keeps its toggle inside: {toggle:?}"
    );
    let version = app
        .semantics_nodes()
        .into_iter()
        .find(|node| node.value.as_deref() == Some(VERSION_SHOWN))
        .expect("the header shows the engine's version")
        .bounds;
    assert!(
        version.y1 - version.y0 < 20.0,
        "a long version keeps one line in the header: {version:?}"
    );
}

#[test]
fn feedback_typed_into_an_approval_is_sent_on_enter() {
    let (mut app, state) = shell();
    state.store.borrow_mut().absorb(Frame::Request {
        id: RequestId::Number(900),
        method: "session/request_permission".to_owned(),
        params: json!({"sessionId": "first",
        "toolCall": {"toolCallId": "ask", "title": "bash", "status": "pending"},
        "options": [
            {"optionId": "allow", "name": "Allow", "kind": "allow_once"},
            {"optionId": "reject", "name": "Reject", "kind": "reject_once"}
        ]}),
    });
    state.refresh();
    app.frame();
    app.frame();
    click(&mut app, "Reject with feedback...");
    for typed in ["n", "o"] {
        key(&mut app, Key::Character(typed.to_owned()));
    }
    key(&mut app, Key::Enter);
    let answer = state
        .store
        .borrow_mut()
        .take_outgoing()
        .into_iter()
        .find_map(|frame| match frame {
            Frame::Success {
                id: RequestId::Number(900),
                result,
            } => Some(result),
            _ => None,
        })
        .expect("Enter answers the approval");
    assert_eq!(answer["outcome"]["optionId"], "reject");
    assert!(answer.to_string().contains("\"no\""), "{answer}");
}

/// Shows the ask `id` of kage about running `cargo test -q`.
fn show_ask(app: &mut App, state: &AppState, session: &str, id: u64) {
    show_ask_about(app, state, session, id, "cargo test -q");
}

/// Shows the ask `id` of kage about running `command`.
fn show_ask_about(app: &mut App, state: &AppState, session: &str, id: u64, command: &str) {
    state.store.borrow_mut().absorb(Frame::Request {
        id: RequestId::Number(id),
        method: "session/request_permission".to_owned(),
        params: json!({"sessionId": session,
        "toolCall": {
            "toolCallId": "ask", "title": "shell", "status": "pending",
            "rawInput": {"command": command},
            "_meta": {"kage": {"approval": {"editable": true, "table": "commands", "rules": ["cargo test"]}}}
        },
        "options": [
            {"optionId": "allow", "name": "Allow", "kind": "allow_once"},
            {"optionId": "allow_always", "name": "Always", "kind": "allow_always"},
            {"optionId": "reject", "name": "Reject", "kind": "reject_once"}
        ]}),
    });
    state.refresh();
    app.frame();
    app.frame();
}

/// Shows the review `id` of a plan that the call `plan` holds.
fn show_plan(app: &mut App, state: &AppState, id: u64) {
    let input = json!({"plan": "# Split it\n\nMove the retry logic out."});
    let mut store = state.store.borrow_mut();
    store.absorb(Frame::Notification {
        method: "session/update".to_owned(),
        params: json!({"sessionId": "first", "update": {
            "sessionUpdate": "tool_call", "toolCallId": "plan", "title": "exit_plan",
            "kind": "other", "status": "pending", "rawInput": input}}),
    });
    store.absorb(Frame::Request {
        id: RequestId::Number(id),
        method: "session/request_permission".to_owned(),
        params: json!({"sessionId": "first",
        "toolCall": {"toolCallId": "plan", "title": "exit_plan", "rawInput": input},
        "options": [
            {"optionId": "approve", "name": "Approve", "kind": "allow_once"},
            {"optionId": "revise", "name": "Revise", "kind": "reject_once"},
            {"optionId": "reject", "name": "Reject", "kind": "reject_once"}
        ]}),
    });
    drop(store);
    state.refresh();
    app.frame();
    app.frame();
}

#[test]
fn find_offers_to_search_the_messages_that_are_not_loaded() {
    let (mut app, state) = shell();
    let said = |text: String| {
        json!({"sessionUpdate": "agent_message_chunk", "messageId": text,
            "content": {"type": "text", "text": text}})
    };
    let mut updates: Vec<_> = (0..60).map(|at| said(format!("reply {at}"))).collect();
    updates.push(json!({"sessionUpdate": "session_info_update", "historyCursor": 10}));
    for update in updates {
        state.store.borrow_mut().absorb(Frame::Notification {
            method: "session/update".to_owned(),
            params: json!({"sessionId": "first", "update": update}),
        });
    }
    state.refresh_all();
    app.frame();
    state.store.borrow_mut().take_outgoing();
    chord(&mut app, "f");
    type_text(&mut app, "needle");
    app.frame();
    assert!(shows(&app, "Earlier messages are not loaded."));

    click(&mut app, "Search Them Too");
    let mut page = |cursor: u64, text: &str, next: Option<u64>| {
        let asked = state.store.borrow_mut().take_outgoing();
        let (id, params) = request(asked, "_kage/session/history");
        assert_eq!(params["cursor"], cursor);
        state.apply_event(&Event::Frame(Frame::Success {
            id,
            result: json!({"updates": [said(text.to_owned())], "cursor": next}),
        }));
        app.frame();
    };
    page(10, "the needle", Some(5));
    page(5, "the start", None);
    assert!(!shows(&app, "Loading earlier messages\u{2026}"));
    assert!(shows(&app, "1 / 1"));
}

#[test]
fn the_folder_browser_finds_back_from_a_wrong_path_and_opens_only_real_folders() {
    let (mut app, state) = shell();
    let asked =
        |state: &AppState| request(state.store.borrow_mut().take_outgoing(), "_kage/folders");
    let refuse = |state: &AppState, id: RequestId| {
        state.apply_event(&Event::Frame(Frame::Failure {
            id,
            error: kage_client::RpcError::new(-32602, "No such folder"),
        }));
    };
    let project = state.project_name.get();
    state.open_folder_browser();
    asked(&state);
    state.folder_browser_path.set("/work/gone".to_owned());
    app.frame();
    app.frame();
    click(&mut app, "Open");
    let (open, params) = asked(&state);
    assert_eq!(params["path"], "/work/gone");
    refuse(&state, open);
    app.frame();
    assert!(shows(&app, "No such folder"));
    assert_eq!(state.project_name.get(), project);

    click(&mut app, "Up");
    let (up, params) = asked(&state);
    assert_eq!(params["path"], "/work");
    refuse(&state, up);
    app.frame();
    click(&mut app, "Home");
    let (home, params) = asked(&state);
    assert!(params["path"].is_null());
    let listing = |path: &str| json!({"path": path, "folders": ["kage"], "parent": "/"});
    state.apply_event(&Event::Frame(Frame::Success {
        id: home,
        result: listing("/home"),
    }));
    app.frame();
    click(&mut app, "kage");
    let (folder, params) = asked(&state);
    assert_eq!(params["path"], "/home/kage");
    state.apply_event(&Event::Frame(Frame::Success {
        id: folder,
        result: listing("/home/kage"),
    }));
    app.frame();
    click(&mut app, "Open");
    let (open, _) = asked(&state);
    state.apply_event(&Event::Frame(Frame::Success {
        id: open,
        result: listing("/home/kage"),
    }));
    assert!(!state.folder_browser_open.get());
    assert_eq!(state.store.borrow().session_dir(), Some("/home/kage"));
}

#[test]
fn compact_now_works_once_the_run_it_was_opened_in_ends() {
    let (mut app, state) = shell();
    state.store.borrow_mut().prompt("Take your time");
    let (run, _) = request(state.store.borrow_mut().take_outgoing(), "session/prompt");
    state.refresh();
    state.gauge_open.set(true);
    app.frame();
    app.frame();
    assert!(shows(&app, "Wait until the run ends to compact."));
    state.apply_event(&Event::Frame(Frame::Success {
        id: run,
        result: json!({"stopReason": "end_turn"}),
    }));
    app.frame();
    app.frame();
    click(&mut app, "Compact now");
    request(
        state.store.borrow_mut().take_outgoing(),
        "_kage/session/compact",
    );
}

#[test]
fn an_ask_of_an_agent_marks_its_session_and_the_folded_project() {
    let (mut app, state) = shell();
    let marks = |app: &App| {
        let nodes = app.semantics_nodes().into_iter();
        nodes
            .filter(|node| node.value.as_deref() == Some("Approve"))
            .count()
    };
    let child = json!({"sessionUpdate": "subagent_update", "subagentSessionId": "child",
        "state": "running"});
    state.store.borrow_mut().absorb(Frame::Notification {
        method: "session/update".to_owned(),
        params: json!({"sessionId": "second", "update": child}),
    });
    show_ask(&mut app, &state, "child", 901);
    assert_eq!(marks(&app), 1, "the session of the agent waits");
    click(&mut app, "back");
    app.frame();
    assert!(!shows(&app, "Other conversation"));
    assert_eq!(marks(&app), 1, "its folded project says so");
}

#[test]
fn a_plan_is_open_while_it_waits_and_takes_the_keys_of_its_answers() {
    let (mut app, state) = shell();
    show_plan(&mut app, &state, 901);
    assert!(shows(&app, "Move the retry logic out."));
    past_type_ahead(&mut app);
    type_text(&mut app, "2");
    app.frame();
    type_text(&mut app, "smaller steps");
    key(&mut app, Key::Enter);
    let answer = answer_to(&state, 901).expect("the revision goes out");
    assert_eq!(answer["outcome"]["optionId"], "revise");
    assert_eq!(
        answer["_meta"]["kage"]["planReview"]["revision"],
        "smaller steps"
    );

    app.frame();
    show_plan(&mut app, &state, 902);
    past_type_ahead(&mut app);
    type_text(&mut app, "1");
    let answer = answer_to(&state, 902).expect("1 answers the plan");
    assert_eq!(answer["outcome"]["optionId"], "approve");
}

/// Waits until a new approval card takes answers.
fn past_type_ahead(app: &mut App) {
    std::thread::sleep(std::time::Duration::from_millis(450));
    app.frame();
}

/// The answer sent to the ask `id`, if there is one.
fn answer_to(state: &AppState, id: u64) -> Option<serde_json::Value> {
    let sent = state.store.borrow_mut().take_outgoing();
    sent.into_iter().find_map(|frame| match frame {
        Frame::Success { id: to, result } if to == RequestId::Number(id) => Some(result),
        _ => None,
    })
}

/// Shows an ask, presses `letter` on it, types `typed` at the end of the
/// field that opens, presses Enter, and returns the answer.
fn approval_answer(letter: &str, typed: &str) -> serde_json::Value {
    let (mut app, state) = shell();
    show_ask(&mut app, &state, "first", 901);
    past_type_ahead(&mut app);
    type_text(&mut app, letter);
    app.frame();
    key(&mut app, Key::End);
    type_text(&mut app, typed);
    key(&mut app, Key::Enter);
    answer_to(&state, 901).expect("Enter answers the approval")
}

#[test]
fn a_long_command_keeps_its_answers_in_view_over_the_prompt() {
    let (mut app, state) = shell();
    show_ask_about(&mut app, &state, "first", 901, &"echo line\n".repeat(200));
    let nodes = app.semantics_nodes();
    let place = |name: &str| {
        let found = nodes.iter().find(|it| it.label.as_deref() == Some(name));
        found.expect("it is shown").bounds
    };
    let (bar, answer) = (place("Session actions"), place("1. Allow"));
    let send = place("Send or interrupt");
    assert!(
        bar.y1 < answer.y0 && answer.y1 < send.y0,
        "{bar:?} {answer:?} {send:?}"
    );
}

#[test]
fn keys_meant_for_the_prompt_do_not_answer_a_new_approval() {
    let (mut app, state) = shell();
    show_ask(&mut app, &state, "first", 901);
    type_text(&mut app, "y1");
    assert_eq!(answer_to(&state, 901), None);

    let (mut app, state) = shell();
    state.composer_focus.request_focus(None);
    app.frame();
    type_text(&mut app, "ma");
    show_ask(&mut app, &state, "first", 901);
    past_type_ahead(&mut app);
    type_text(&mut app, "ny");
    assert_eq!(answer_to(&state, 901), None);
    assert_eq!(state.composer_text.get().to_string(), "many");
}

#[test]
fn the_field_of_an_approval_belongs_to_what_opened_it() {
    let (mut app, state) = shell();
    show_ask(&mut app, &state, "first", 901);
    click(&mut app, "Edit the command first");
    assert!(shows(&app, "Run it"));
    click(&mut app, "2. Always");
    app.frame();
    assert!(shows(&app, "Save and run"));
    key(&mut app, Key::End);
    type_text(&mut app, "y");
    show_ask(&mut app, &state, "second", 902);
    click(&mut app, SECOND_PROMPT);
    app.frame();
    assert!(!shows(&app, "Save and run"), "the next ask starts closed");
    click(&mut app, "Edit the command first");
    key(&mut app, Key::End);
    type_text(&mut app, "q");
    key(&mut app, Key::Enter);
    let answer = answer_to(&state, 902).expect("Enter answers the approval");
    assert_eq!(answer["outcome"]["optionId"], "allow");
    assert_eq!(
        answer["_meta"]["kage"]["approval"]["command"],
        "cargo test -qq"
    );
}

#[test]
fn the_card_moves_between_open_approvals_and_keeps_what_was_typed() {
    let (mut app, state) = shell();
    show_ask_about(&mut app, &state, "first", 901, "make one");
    assert!(!shows(&app, "1 of 1"), "one approval needs no count");
    show_ask_about(&mut app, &state, "first", 902, "make two");
    assert!(shows(&app, "1 of 2") && shows(&app, "make one"));
    click(&mut app, "Reject with feedback...");
    type_text(&mut app, "use just");

    click(&mut app, "Next approval");
    assert!(shows(&app, "2 of 2") && shows(&app, "make two"));
    show_ask_about(&mut app, &state, "first", 903, "make three");
    assert!(
        shows(&app, "2 of 3") && shows(&app, "make two"),
        "a new approval does not take the place of the one on the card"
    );

    click(&mut app, "Previous approval");
    click(&mut app, "Send feedback");
    let answer = answer_to(&state, 901).expect("the first approval is answered");
    assert!(answer.to_string().contains("use just"), "{answer}");
}

#[test]
fn what_was_typed_for_an_approval_ends_with_the_connection() {
    let (mut app, state) = shell();
    show_ask(&mut app, &state, "first", 901);
    click(&mut app, "Edit the command first");
    assert!(shows(&app, "Run it"));

    state.store.borrow_mut().handshake(true);
    state.refresh();
    app.frame();
    app.frame();
    show_ask_about(&mut app, &state, "first", 901, "make other");
    assert!(shows(&app, "make other"));
    assert!(!shows(&app, "Run it"), "the field of the old approval");
}

/// Shows a question of `session` with two choices that can both be picked.
fn show_question(app: &mut App, state: &AppState, session: &str, id: u64) {
    state.store.borrow_mut().absorb(Frame::Request {
        id: RequestId::Number(id),
        method: "session/request_permission".to_owned(),
        params: json!({"sessionId": session,
        "toolCall": {"toolCallId": "ask", "title": "Sizes: Which ones?", "status": "pending"},
        "options": [
            {"optionId": "choice-0", "name": "Small", "kind": "allow_once"},
            {"optionId": "choice-1", "name": "Huge", "kind": "allow_once"},
            {"optionId": "skip", "name": "Skip", "kind": "reject_once"}
        ],
        "_meta": {"kage": {"question": {"prompt": {
            "header": "Sizes", "question": "Which ones?", "multiSelect": true,
            "options": [{"label": "Small", "description": ""}, {"label": "Huge", "description": ""}]
        }}}}}),
    });
    state.refresh();
    app.frame();
    app.frame();
}

#[test]
fn own_words_go_along_with_the_picked_choices_also_after_a_look_at_another_session() {
    let (mut app, state) = shell();
    show_question(&mut app, &state, "first", 901);
    past_type_ahead(&mut app);
    let ticked = |app: &App| {
        let nodes = app.semantics_nodes();
        let huge = nodes
            .iter()
            .find(|node| node.label.as_deref() == Some("Huge"));
        huge.and_then(|node| node.checked)
    };
    assert_eq!(ticked(&app), Some(Checked::False));
    click(&mut app, "Huge");
    app.frame();
    assert_eq!(ticked(&app), Some(Checked::True));
    click(&mut app, "Answer in your own words...");
    type_text(&mut app, "and medium");

    show_ask(&mut app, &state, "second", 902);
    click(&mut app, SECOND_PROMPT);
    app.frame();
    assert!(shows(&app, "1. Allow"));
    click(&mut app, FIRST_PROMPT);
    app.frame();
    click(&mut app, "Done (2)");
    let answer = answer_to(&state, 901).expect("the question is answered");
    assert_eq!(answer["outcome"]["optionId"], "choice-1");
    assert_eq!(
        answer["_meta"]["kage"]["question"]["answer"],
        json!(["Huge", "and medium"])
    );
}

#[test]
fn a_click_for_one_approval_does_not_answer_the_next() {
    let (mut app, state) = shell();
    show_ask(&mut app, &state, "first", 901);
    show_ask(&mut app, &state, "first", 902);
    click(&mut app, "1. Allow");
    assert_eq!(answer_to(&state, 901), None, "the card only just came up");
    past_type_ahead(&mut app);
    click(&mut app, "1. Allow");
    state.refresh_all();
    app.frame();
    click(&mut app, "1. Allow");
    let sent = state.store.borrow_mut().take_outgoing();
    let answered: Vec<_> = sent
        .iter()
        .filter_map(|frame| match frame {
            Frame::Success { id, .. } => Some(id.clone()),
            _ => None,
        })
        .collect();
    assert_eq!(answered, [RequestId::Number(901)]);
}

#[test]
fn the_prompt_takes_the_keyboard_once_every_approval_is_answered() {
    let (mut app, state) = shell();
    show_ask(&mut app, &state, "first", 901);
    past_type_ahead(&mut app);
    type_text(&mut app, "1");
    assert!(answer_to(&state, 901).is_some());
    state.refresh_all();
    app.frame();
    type_text(&mut app, "next");
    assert_eq!(state.composer_text.get().to_string(), "next");
}

#[test]
fn an_approval_sends_the_edited_command_or_the_edited_rules() {
    let answer = approval_answer("e", "q");
    assert_eq!(answer["outcome"]["optionId"], "allow");
    assert_eq!(
        answer["_meta"]["kage"]["approval"]["command"],
        "cargo test -qq"
    );
    let answer = approval_answer("a", "s");
    assert_eq!(answer["outcome"]["optionId"], "allow_always");
    assert_eq!(
        answer["_meta"]["kage"]["approval"]["rules"],
        json!(["cargo tests"])
    );
}

/// Presses `letter` with Ctrl, or Cmd on macOS, in the focused field.
fn chord(app: &mut App, letter: &str) {
    app.handle_event(InputEvent::Key(KeyEvent {
        key: Key::Character(letter.to_owned()),
        pressed: true,
        repeat: false,
        modifiers: Modifiers {
            control: !cfg!(target_os = "macos"),
            meta: cfg!(target_os = "macos"),
            ..Modifiers::default()
        },
        text: None,
    }));
    app.frame();
}

fn type_text(app: &mut App, text: &str) {
    for typed in text.chars() {
        key(app, Key::Character(typed.to_string()));
    }
}

#[test]
fn a_draft_stays_with_the_session_it_was_typed_in() {
    let (mut app, state) = shell();
    let shown = || state.composer_text.get().to_string();
    state.composer_focus.request_focus(None);
    app.frame();
    type_text(&mut app, "for the first");
    click(&mut app, SECOND_PROMPT);
    assert_eq!(shown(), "");
    state.composer_focus.request_focus(None);
    app.frame();
    type_text(&mut app, "for the second");
    click(&mut app, FIRST_PROMPT);
    assert_eq!(shown(), "for the first");
    click(&mut app, SECOND_PROMPT);
    assert_eq!(shown(), "for the second");
}

#[test]
fn text_typed_while_a_session_opens_goes_along_and_is_not_sent() {
    let (mut app, state) = shell();
    click_at(&mut app, 56.0, 48.0);
    type_text(&mut app, "start");
    key(&mut app, Key::Enter);
    let (opening, _) = request(state.store.borrow_mut().take_outgoing(), "session/new");
    type_text(&mut app, "and then");
    state.apply_event(&Event::Frame(session_opened(opening, "fresh")));
    app.frame();
    assert_eq!(state.composer_text.get().to_string(), "and then");
    let (_, params) = request(state.store.borrow_mut().take_outgoing(), "session/prompt");
    assert_eq!(params["prompt"], json!([{"type": "text", "text": "start"}]));
}

#[test]
fn a_suggestion_turns_off_what_the_one_before_it_turned_on() {
    let (mut app, state) = shell();
    click_at(&mut app, 56.0, 48.0);
    click(&mut app, "Plan the next change before touching code");
    assert!(state.store.borrow().plan_on());
    click(&mut app, "Review every module for unhandled errors");
    assert!(!state.store.borrow().plan_on());
    assert!(
        state.swarm_dialog_open.get(),
        "swarm mode asks first here too"
    );
}

fn say(app: &mut App, state: &AppState, kind: &str, text: &str) {
    state.apply_event(&Event::Frame(Frame::Notification {
        method: "session/update".to_owned(),
        params: json!({"sessionId": "first", "update": {
            "sessionUpdate": kind, "content": {"type": "text", "text": text},
        }}),
    }));
    app.frame();
}

fn forty_turns(app: &mut App, state: &AppState) {
    for turn in 0..40 {
        for kind in ["user_message_chunk", "agent_message_chunk"] {
            say(app, state, kind, &format!("turn {turn}"));
        }
    }
}

#[test]
fn the_keys_scroll_the_conversation_after_a_click_on_a_message_that_leaves_the_view() {
    let (mut app, state) = shell();
    forty_turns(&mut app, &state);
    let press = |app: &mut App, pressed: Key| {
        key(app, pressed);
        app.frame();
        app.frame();
    };
    click(&mut app, "turn 39");
    press(&mut app, Key::Home);
    assert!(shows(&app, "turn 0") && !shows(&app, "turn 39"));
    press(&mut app, Key::PageDown);
    assert!(!shows(&app, "turn 0"));
    press(&mut app, Key::PageUp);
    assert!(shows(&app, "turn 0"));
    for _ in 0..30 {
        press(&mut app, Key::ArrowDown);
    }
    assert!(!shows(&app, "turn 0"));
    press(&mut app, Key::End);
    assert!(shows(&app, "turn 39"));
    say(&mut app, &state, "agent_message_chunk", " and more");
    assert!(shows(&app, "turn 39 and more"), "it follows its end again");
}

#[test]
fn a_sent_prompt_shows_though_the_user_had_scrolled_up() {
    let (mut app, state) = shell();
    forty_turns(&mut app, &state);
    app.handle_event(InputEvent::PointerMoved {
        pointer: smudge::core::input::Pointer::MOUSE,
        position: Point { x: 600.0, y: 300.0 },
    });
    app.handle_event(InputEvent::Wheel {
        delta: Point { x: 0.0, y: -900.0 },
    });
    app.frame();
    app.frame();
    assert!(!shows(&app, "turn 39"));
    state.composer_focus.request_focus(None);
    app.frame();
    type_text(&mut app, "look at this");
    key(&mut app, Key::Enter);
    state.refresh_all();
    app.frame();
    app.frame();
    assert!(shows(&app, "look at this"));
    key(&mut app, Key::PageUp);
    app.frame();
    app.frame();
    assert!(!shows(&app, "look at this"), "a page up from the prompt");
}

#[test]
fn the_menus_over_the_prompt_follow_the_keyboard() {
    let (mut app, state) = shell();
    let shown = || state.composer_text.get().to_string();
    state.composer_focus.request_focus(None);
    app.frame();
    type_text(&mut app, "/pl");
    key(&mut app, Key::Enter);
    assert_eq!(shown(), "/plan ");
    chord(&mut app, "z");
    assert_eq!(shown(), "/pl", "undo takes the pick back");
    key(&mut app, Key::Escape);
    assert!(!shows(&app, "/plan"));
    type_text(&mut app, "a");
    assert!(shows(&app, "/plan"), "typing on opens the menu again");
    chord(&mut app, "z");

    state.draft.set("/re".into());
    app.frame();
    key(&mut app, Key::ArrowDown);
    key(&mut app, Key::Tab);
    assert_eq!(shown(), "/redo ");
    assert!(state.store.borrow_mut().take_outgoing().is_empty());

    state.draft.set("/new".into());
    app.frame();
    key(&mut app, Key::Enter);
    assert!(
        state.welcome_open.get(),
        "a command that is written out runs"
    );
}

#[test]
fn a_file_is_offered_for_the_word_at_the_caret() {
    let (mut app, state) = shell();
    let shown = || state.composer_text.get().to_string();
    state.composer_focus.request_focus(None);
    app.frame();
    type_text(&mut app, "read  today");
    for _ in " today".chars() {
        key(&mut app, Key::ArrowLeft);
    }
    type_text(&mut app, "@s");
    let (id, params) = request(state.store.borrow_mut().take_outgoing(), "_kage/fs");
    assert_eq!(params["op"], "list");
    state.apply_event(&Event::Frame(Frame::Success {
        id,
        result: json!({"op": "list", "truncated": false, "entries": [
            {"path": "src", "kind": "directory", "size": 0},
            {"path": "src/main.rs", "kind": "file", "size": 9},
        ]}),
    }));
    app.frame();
    key(&mut app, Key::Tab);
    assert_eq!(shown(), "read @src/ today", "a folder leads on");
    click(&mut app, "src/main.rs");
    assert_eq!(shown(), "read @src/main.rs today");
    type_text(&mut app, "!");
    assert_eq!(
        shown(),
        "read @src/main.rs! today",
        "the prompt keeps the keyboard after a click in the menu"
    );
}

#[test]
fn a_file_typed_out_is_the_file_enter_sends() {
    let (mut app, state) = shell();
    state.composer_focus.request_focus(None);
    app.frame();
    type_text(&mut app, "@package.json");
    let (id, _) = request(state.store.borrow_mut().take_outgoing(), "_kage/fs");
    let nested = (0..60).map(|at| format!("apps/{at}/package.json"));
    let entries: Vec<_> = nested
        .chain(["package.json".to_owned()])
        .map(|path| json!({"path": path, "kind": "file", "size": 9}))
        .collect();
    state.apply_event(&Event::Frame(Frame::Success {
        id,
        result: json!({"op": "list", "truncated": false, "entries": entries}),
    }));
    app.frame();
    key(&mut app, Key::Enter);
    let (_, params) = request(state.store.borrow_mut().take_outgoing(), "session/prompt");
    assert_eq!(params["prompt"][0]["text"], "@package.json");
}

#[test]
fn typing_goes_to_the_prompt_once_nothing_else_takes_it() {
    let (mut app, state) = shell();
    let types_on = |app: &mut App, after: &str| {
        app.frame();
        app.frame();
        type_text(app, "ab");
        assert_eq!(state.draft.get().text, "ab", "after {after}");
        state.draft.set("".into());
        app.frame();
    };
    assert!(
        app.focused().is_some(),
        "the prompt has the keyboard at the start"
    );
    types_on(&mut app, "the start");
    click(&mut app, SECOND_PROMPT);
    types_on(&mut app, "a click on a session");
    click(&mut app, "Hide sidebar");
    types_on(&mut app, "a click on a button that stays");

    chord(&mut app, "f");
    assert!(state.find_open.get());
    key(&mut app, Key::Escape);
    types_on(&mut app, "closing Find");

    click(&mut app, "Permission mode");
    assert!(state.picker_open.get().is_some());
    key(&mut app, Key::Escape);
    types_on(&mut app, "closing a menu");

    let send = app
        .semantics_nodes()
        .into_iter()
        .find(|node| node.label.as_deref() == Some("Send or interrupt"))
        .unwrap()
        .bounds;
    click_at(&mut app, send.x1 + 4.0, send.y1 + 4.0);
    types_on(&mut app, "a click on the edge of the prompt box");
}

#[test]
fn a_long_prompt_scrolls_and_leaves_the_send_button_in_view() {
    let (mut app, state) = shell();
    state
        .draft
        .set("one more line\n".repeat(60).as_str().into());
    for _ in 0..3 {
        app.frame();
    }
    let bounds_of = |app: &App, wanted: &str| {
        app.semantics_nodes()
            .into_iter()
            .find(|node| node.label.as_deref() == Some(wanted))
            .map(|node| node.bounds)
            .expect("the control is on screen")
    };
    let send = bounds_of(&app, "Send or interrupt");
    assert!(send.y1 < 760.0, "the send button is at {send:?}");
}

#[test]
fn the_up_key_walks_back_through_the_prompts_of_the_session() {
    let (mut app, state) = shell();
    let shown = || state.composer_text.get().to_string();
    for (kind, text) in [
        ("agent_message_chunk", "Done."),
        ("user_message_chunk", "/plan the move"),
        ("agent_message_chunk", "Done."),
        ("user_message_chunk", "line one\nline two"),
    ] {
        state.apply_event(&Event::Frame(Frame::Notification {
            method: "session/update".to_owned(),
            params: json!({"sessionId": "first", "update": {
                "sessionUpdate": kind, "content": {"type": "text", "text": text},
            }}),
        }));
    }
    app.frame();
    type_text(&mut app, "half");
    key(&mut app, Key::ArrowUp);
    assert_eq!(shown(), "line one\nline two");
    key(&mut app, Key::ArrowUp);
    assert_eq!(shown(), "line one\nline two", "the caret moves up first");
    key(&mut app, Key::ArrowUp);
    assert_eq!(shown(), "/plan the move");
    key(&mut app, Key::ArrowUp);
    key(&mut app, Key::ArrowUp);
    assert_eq!(shown(), FIRST_PROMPT, "the oldest one stays");
    for _ in 0..4 {
        key(&mut app, Key::ArrowDown);
    }
    assert_eq!(shown(), "half", "the draft comes back after the newest");

    key(&mut app, Key::ArrowUp);
    click(&mut app, SECOND_PROMPT);
    state.apply_event(&Event::Frame(Frame::Notification {
        method: "session/update".to_owned(),
        params: json!({"sessionId": "second", "update": {
            "sessionUpdate": "user_message_chunk",
            "content": {"type": "text", "text": "sent there"},
        }}),
    }));
    app.frame();
    type_text(&mut app, "other");
    key(&mut app, Key::ArrowUp);
    assert_eq!(shown(), "sent there");
    click(&mut app, FIRST_PROMPT);
    assert_eq!(shown(), "line one\nline two");
    state.composer_focus.request_focus(None);
    app.frame();
    type_text(&mut app, "!");
    let _ = state.store.borrow_mut().take_outgoing();
    key(&mut app, Key::Enter);
    let (_, params) = request(state.store.borrow_mut().take_outgoing(), "session/prompt");
    assert_eq!(params["prompt"][0]["text"], "line one\nline two!");
    assert_eq!(shown(), "half", "sending an earlier prompt keeps the draft");
}

#[test]
fn undo_brings_back_the_prompt_a_suggestion_took_the_place_of() {
    let (mut app, state) = shell();
    click_at(&mut app, 56.0, 48.0);
    type_text(&mut app, "my own words");
    click(&mut app, "Find the failing tests and fix them");
    type_text(&mut app, "!");
    let shown = || state.composer_text.get().to_string();
    assert_eq!(shown(), "Find the failing tests and fix them!");
    chord(&mut app, "z");
    assert_eq!(shown(), "Find the failing tests and fix them");
    chord(&mut app, "z");
    assert_eq!(shown(), "my own words");
}

#[test]
fn an_edited_message_takes_the_place_of_the_earlier_one() {
    let (mut app, state) = shell();
    state.composer_focus.request_focus(None);
    app.frame();
    type_text(&mut app, "for later");
    let edit = |app: &mut App| {
        click_right_of(app, FIRST_PROMPT, 400.0);
        click(app, "Edit and resend");
        state.refresh();
        app.frame();
        type_text(app, "!");
    };
    let shown = || state.composer_text.get().to_string();
    edit(&mut app);
    assert_eq!(shown(), format!("{FIRST_PROMPT}!"));
    click(&mut app, "Cancel");
    assert_eq!(shown(), "for later");

    let _ = state.store.borrow_mut().take_outgoing();
    edit(&mut app);
    let outgoing = || state.store.borrow_mut().take_outgoing();
    let prompts = json!({"prompts": [
        {"at": "first", "prompt": [{"type": "text", "text": FIRST_PROMPT}]},
        {"at": "second", "prompt": [{"type": "text", "text": SECOND_PROMPT}]},
    ]});
    let (id, _) = request(outgoing(), "_kage/session/prompts");
    state.apply_event(&Event::Frame(Frame::Success {
        id,
        result: prompts.clone(),
    }));
    key(&mut app, Key::Enter);
    assert_eq!(shown(), "for later");
    let (asked, _) = request(outgoing(), "_kage/session/rewind");
    state.apply_event(&Event::Frame(Frame::Failure {
        id: asked,
        error: kage_client::RpcError::new(-32603, "a run is in flight"),
    }));
    app.frame();
    assert_eq!(shown(), format!("{FIRST_PROMPT}!"));
    click(&mut app, SECOND_PROMPT);
    assert_eq!(shown(), "");
    click(&mut app, FIRST_PROMPT);
    state.composer_focus.request_focus(None);
    app.frame();

    key(&mut app, Key::Enter);
    assert_eq!(shown(), "for later");
    let (asked, params) = request(outgoing(), "_kage/session/rewind");
    assert_eq!(params["at"], "first");
    state.apply_event(&Event::Frame(Frame::Success {
        id: asked,
        result: json!({"prompt": [{"type": "text", "text": FIRST_PROMPT}]}),
    }));
    app.frame();
    let (_, params) = request(state.store.borrow_mut().take_outgoing(), "session/prompt");
    assert_eq!(params["prompt"][0]["text"], format!("{FIRST_PROMPT}!"));
    assert_eq!(shown(), "for later");
}

#[test]
fn a_prompt_whose_session_does_not_open_comes_back() {
    let (mut app, state) = shell();
    click_at(&mut app, 56.0, 48.0);
    type_text(&mut app, "start");
    key(&mut app, Key::Enter);
    let (opening, _) = request(state.store.borrow_mut().take_outgoing(), "session/new");
    state.apply_event(&Event::Frame(Frame::Failure {
        id: opening,
        error: kage_client::RpcError::new(-32603, "no provider"),
    }));
    app.frame();
    assert_eq!(state.composer_text.get().to_string(), "start");
}

#[test]
fn a_very_large_paste_goes_as_a_file_unless_put_in_the_prompt() {
    let (mut app, state) = shell();
    let big = "line of a log\n".repeat(10_000);
    let mut clipboard = MemoryClipboard::default();
    clipboard.set(big.clone());
    app.set_clipboard(Box::new(clipboard));
    state.composer_focus.request_focus(None);
    app.frame();
    type_text(&mut app, "why? ");
    let paste = |app: &mut App| {
        chord(app, "v");
        app.frame();
        app.frame();
    };
    paste(&mut app);
    let prompt = "why? [paste #1: 136 KB file]";
    assert_eq!(state.composer_text.get().to_string(), prompt);
    key(&mut app, Key::Enter);
    let (_, params) = request(state.store.borrow_mut().take_outgoing(), "session/prompt");
    assert_eq!(params["prompt"][0]["text"], prompt);
    assert_eq!(params["prompt"][1]["resource"]["text"], big);

    paste(&mut app);
    type_text(&mut app, " ");
    paste(&mut app);
    assert!(shows(&app, "Pasted text #2 goes as a file, 136 KB"));
    assert!(shows(&app, "Pasted text #1 goes as a file, 136 KB"));
    click(&mut app, "Remove");
    assert!(!shows(&app, "Pasted text #1 goes as a file, 136 KB"));
    click(&mut app, "Put in prompt");
    assert_eq!(state.composer_text.get().to_string(), format!(" {big}"));
}

/// What another program copied: an image, perhaps with a text beside it.
struct CopiedImage {
    text: Option<String>,
}

const PNG: &[u8] = b"\x89PNG\r\n\x1a\nthe rest of a picture";

impl Clipboard for CopiedImage {
    fn get(&mut self) -> Option<String> {
        self.text.clone()
    }

    fn set(&mut self, text: String) {
        self.text = Some(text);
    }

    fn read_image(&mut self, _types: &'static [&'static str]) -> Reading<PastedImage> {
        Reading::Done(Some(PastedImage::Encoded(PNG.to_vec())))
    }
}

#[test]
fn a_pasted_image_goes_along_with_or_without_words() {
    const LINE: &str = "Image 1 goes with your message, PNG, 29 B";
    let (mut app, state) = shell();
    let _ = state.store.borrow_mut().take_outgoing();
    app.set_clipboard(Box::new(CopiedImage { text: None }));
    state.composer_focus.request_focus(None);
    app.frame();
    chord(&mut app, "v");
    app.frame();
    assert!(shows(&app, LINE));
    click(&mut app, SECOND_PROMPT);
    assert!(!shows(&app, LINE));
    click(&mut app, FIRST_PROMPT);
    assert!(shows(&app, LINE));

    state.composer_focus.request_focus(None);
    app.frame();
    key(&mut app, Key::Enter);
    let (_, params) = request(state.store.borrow_mut().take_outgoing(), "session/prompt");
    assert_eq!(
        params["prompt"].as_array().map(Vec::len),
        Some(1),
        "{params}"
    );
    assert_eq!(params["prompt"][0]["type"], "image");
    assert_eq!(params["prompt"][0]["mimeType"], "image/png");
    assert!(!shows(&app, LINE));

    app.set_clipboard(Box::new(CopiedImage {
        text: Some("cells of a sheet".to_owned()),
    }));
    chord(&mut app, "v");
    app.frame();
    app.frame();
    assert_eq!(state.composer_text.get().to_string(), "cells of a sheet");
    assert!(!shows(&app, LINE));
}

type ImageAnswer = UiSender<Option<PastedImage>>;

/// An image another program hands over only when the test asks it to.
struct LateImage(Rc<RefCell<Option<ImageAnswer>>>);

impl Clipboard for LateImage {
    fn get(&mut self) -> Option<String> {
        None
    }

    fn set(&mut self, _text: String) {}

    fn read_image(&mut self, _types: &'static [&'static str]) -> Reading<PastedImage> {
        let answer = Rc::clone(&self.0);
        Reading::Waits(Box::new(move |sender| {
            answer.replace(Some(sender));
        }))
    }
}

#[test]
fn a_late_image_goes_to_the_prompt_it_was_pasted_into() {
    let (mut app, state) = shell();
    let answer = Rc::default();
    app.set_clipboard(Box::new(LateImage(Rc::clone(&answer))));
    state.composer_focus.request_focus(None);
    app.frame();
    chord(&mut app, "v");
    app.frame();
    click(&mut app, SECOND_PROMPT);
    let answer = answer.borrow_mut().take().expect("the paste asks for it");
    let _ = answer.send(Some(PastedImage::Encoded(PNG.to_vec())));
    app.frame();
    app.frame();
    assert!(state.draft.get().images.is_empty());
    click(&mut app, FIRST_PROMPT);
    assert_eq!(state.draft.get().images.len(), 1);
}

#[test]
fn two_presses_on_remove_take_one_image_out() {
    let (mut app, state) = shell();
    let image = |data: &str| BlobContent {
        data: data.to_owned(),
        mime_type: "image/png".to_owned(),
        uri: None,
    };
    state.draft.set(Draft {
        images: vec![image("AAAA"), image("AAAAAAAA")],
        ..Draft::default()
    });
    app.frame();
    for left in [1, 0] {
        let mut nodes = app.semantics_nodes().into_iter();
        let bounds = nodes
            .find(|node| node.label.as_deref() == Some("Remove"))
            .expect("each image can be removed")
            .bounds;
        for _ in 0..2 {
            press_at(&mut app, bounds.x0 + 4.0, bounds.y0 + 4.0);
        }
        app.frame();
        assert_eq!(state.draft.get().images.len(), left);
    }
}

#[test]
fn a_message_too_large_to_send_stays_in_the_prompt() {
    let (mut app, state) = shell();
    let _ = state.store.borrow_mut().take_outgoing();
    let image = BlobContent {
        data: "A".repeat(MAX_PROMPT_BYTES),
        mime_type: "image/png".to_owned(),
        uri: None,
    };
    state.draft.set(Draft {
        images: vec![image],
        ..Draft::from("look")
    });
    app.set_clipboard(Box::new(CopiedImage { text: None }));
    state.composer_focus.request_focus(None);
    app.frame();
    chord(&mut app, "v");
    app.frame();
    assert_eq!(state.draft.get().images.len(), 1, "there is no room for it");
    key(&mut app, Key::Enter);
    assert!(state.store.borrow_mut().take_outgoing().is_empty());
    assert_eq!(state.draft.get().text, "look");
    let notes = state.store.borrow_mut().take_notes();
    let told = |says: &str| notes.iter().any(|note| note.text.starts_with(says));
    assert!(told(
        "The image is not added: your message would be too large"
    ));
    assert!(told("Your message is too large to send."));

    state.draft.set(Draft::from("look"));
    app.frame();
    key(&mut app, Key::Enter);
    request(state.store.borrow_mut().take_outgoing(), "session/prompt");
}

#[test]
fn dropped_images_join_the_prompt_and_other_files_say_why_not() {
    let (mut app, state) = shell();
    let file =
        |path: &str| DroppedFile::from_path(format!("{}/{path}", env!("CARGO_MANIFEST_DIR")));
    app.handle_event(InputEvent::FileDropped {
        files: vec![file("Cargo.toml"), file("assets/brand/kage-icon.png")],
        position: Point { x: 700.0, y: 300.0 },
    });
    let mut notes = Vec::new();
    for _ in 0..200 {
        app.frame();
        notes.extend(state.store.borrow_mut().take_notes());
        if !notes.is_empty() && shows(&app, "Remove") {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(10));
    }
    assert_eq!(notes.len(), 1);
    assert!(
        notes[0]
            .text
            .starts_with("Cargo.toml is not added: only PNG")
    );
    assert!(shows(&app, "Remove"));
}
