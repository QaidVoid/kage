//! Headless key routing through a mounted desktop shell.

use std::rc::Rc;

use kage_client::Frame;
use kage_client::wire::NoticeTone;
use kage_desktop::prefs::Prefs;
use kage_desktop::store::Store;
use kage_desktop::transport::{Event, State};
use kage_desktop::ui::bridge::AppState;
use kage_desktop::ui::pickers::{PICKER_MODE, PICKER_MODEL};
use kage_desktop::ui::root_view;
use kage_desktop::ui::theme::theme_for;
use smudge::core::app::{App, AppConfig, RepaintMode};
use smudge::core::input::{InputEvent, Key, KeyEvent, Modifiers};
use smudge::core::reactive::prelude::*;
use smudge::prelude::{Color, IntoElement, Size, TextSystem};
use smudge::text::TextDocument;

fn conversation(prefs: Prefs) -> (App, Rc<AppState>) {
    TextSystem::bundled_only().install();
    let mut store = Store::empty().with_prefs(prefs);
    store.set_connect(State::Connected);
    store.new_session();
    let request = store
        .take_outgoing()
        .into_iter()
        .find_map(|frame| match frame {
            Frame::Request { id, method, .. } if method == "session/new" => Some(id),
            _ => None,
        });
    store.absorb(Frame::Success {
        id: request.expect("the fixture opens a session"),
        result: serde_json::json!({
            "sessionId": "test",
            "configOptions": [
                {
                    "id": "mode", "name": "Mode", "type": "select", "currentValue": "accept-edits",
                    "options": [
                        {"value": "ask", "name": "Ask First"},
                        {"value": "accept-edits", "name": "Accept Edits"},
                        {"value": "plan", "name": "Plan"},
                        {"value": "dont-ask", "name": "Don't Ask"},
                        {"value": "bypass", "name": "Bypass Permissions"}
                    ]
                },
                {
                    "id": "model", "name": "Model", "type": "select", "currentValue": "a",
                    "options": [
                        {"value": "a", "name": "Alpha"}, {"value": "b", "name": "Beta"}
                    ]
                }
            ]
        }),
    });
    assert_eq!(store.active_id(), Some("test"));
    let state = Rc::new(AppState::new(store));
    let build_state = Rc::clone(&state);
    let mut app = App::new(
        AppConfig {
            viewport: Size::new(1100.0, 760.0),
            scale: 1.0,
            clear_color: Color::rgb(15, 14, 19).into(),
            repaint: RepaintMode::Damage,
        },
        move || root_view(&build_state).into_any(),
    );
    theme_for(true).install(&mut app);
    app.frame();
    (app, state)
}

fn press(app: &mut App, key: Key, modifiers: Modifiers) {
    send_key(app, key, modifiers, false);
}

fn send_key(app: &mut App, key: Key, modifiers: Modifiers, repeat: bool) {
    app.handle_event(InputEvent::Key(KeyEvent {
        key,
        pressed: true,
        repeat,
        modifiers,
        text: None,
    }));
    app.frame();
}

fn type_key(app: &mut App, key: &str) {
    press(app, Key::Character(key.to_owned()), Modifiers::default());
}

fn control() -> Modifiers {
    Modifiers {
        control: true,
        ..Modifiers::default()
    }
}

#[test]
fn ctrl_k_opens_the_palette_after_focus_is_cleared() {
    let (mut app, state) = conversation(Prefs::default());
    app.clear_focus();
    assert!(app.focused().is_none());
    press(&mut app, Key::Character("k".to_owned()), control());
    assert!(state.palette_open.get());
}

#[test]
fn vim_normal_mode_does_not_capture_find_text() {
    let (mut app, state) = conversation(Prefs {
        vim: true,
        ..Prefs::default()
    });
    type_key(&mut app, "/");
    assert!(state.find_panel_open.get());
    type_key(&mut app, "i");
    assert_eq!(state.find_query.get(), "i");
    assert_eq!(state.vim_mode.get(), kage_desktop::vim::Mode::Normal);
}

#[test]
fn vim_escape_and_insert_restore_composer_keyboard_access() {
    let (mut app, state) = conversation(Prefs {
        vim: true,
        ..Prefs::default()
    });
    type_key(&mut app, "i");
    type_key(&mut app, "a");
    press(&mut app, Key::Escape, Modifiers::default());
    assert!(app.focused().is_none());
    type_key(&mut app, "i");
    type_key(&mut app, "b");
    assert_eq!(state.composer_text.get().to_string(), "ab");
}

#[test]
fn the_vim_cursor_takes_the_conversation_along() {
    let (mut app, state) = conversation(Prefs {
        vim: true,
        ..Prefs::default()
    });
    for turn in 0..40 {
        for (kind, who) in [
            ("user_message_chunk", "prompt"),
            ("agent_message_chunk", "reply"),
        ] {
            state.apply_event(&Event::Frame(Frame::Notification {
                method: "session/update".to_owned(),
                params: serde_json::json!({"sessionId": "test", "update": {
                    "sessionUpdate": kind,
                    "content": {"type": "text", "text": format!("{who} {turn}")},
                }}),
            }));
        }
    }
    let settle = |app: &mut App| {
        for _ in 0..4 {
            app.frame();
        }
    };
    let shows = |app: &App, text: &str| {
        app.semantics_nodes()
            .iter()
            .any(|node| node.value.as_deref() == Some(text) || node.label.as_deref() == Some(text))
    };
    settle(&mut app);
    assert!(shows(&app, "reply 39"));
    type_key(&mut app, "g");
    type_key(&mut app, "g");
    settle(&mut app);
    assert!(shows(&app, "prompt 0"));
    for _ in 0..40 {
        type_key(&mut app, "j");
    }
    settle(&mut app);
    assert!(shows(&app, "prompt 20"), "the cursor stays in view");
    type_key(&mut app, "G");
    settle(&mut app);
    assert!(shows(&app, "reply 39"));
}

#[test]
fn a_click_into_the_prompt_types_in_vim_mode_too() {
    let (mut app, state) = conversation(Prefs {
        vim: true,
        ..Prefs::default()
    });
    assert!(app.focused().is_none());
    let field = app
        .semantics_nodes()
        .into_iter()
        .find(|node| node.role == smudge::core::semantics::Role::MultilineTextInput)
        .expect("the conversation has a prompt");
    app.request_focus(field.id);
    app.frame();
    type_key(&mut app, "j");
    assert_eq!(state.composer_text.get().to_string(), "j");
}

#[test]
fn shift_tab_cycles_mode_without_leaving_the_composer() {
    let (mut app, state) = conversation(Prefs::default());
    state.composer_focus.request_focus(None);
    app.frame();
    press(
        &mut app,
        Key::Tab,
        Modifiers {
            shift: true,
            ..Modifiers::default()
        },
    );
    let frames = state.store.borrow_mut().take_outgoing();
    assert!(
        frames.iter().any(
            |frame| matches!(frame, Frame::Request { method, params, .. }
        if method == "session/set_config_option" && params["value"] == "plan")
        ),
        "{frames:?}"
    );
    type_key(&mut app, "x");
    assert_eq!(state.composer_text.get().to_string(), "x");
}

#[test]
fn permission_search_enter_accepts_the_first_filtered_mode() {
    let (mut app, state) = conversation(Prefs::default());
    state.picker_open.set(Some(PICKER_MODE));
    app.frame();
    type_key(&mut app, "a");
    type_key(&mut app, "s");
    type_key(&mut app, "k");
    assert_eq!(state.picker_query.get(), "ask");
    press(&mut app, Key::Enter, Modifiers::default());
    assert_eq!(state.picker_open.get(), None);
    let frames = state.store.borrow_mut().take_outgoing();
    assert!(
        frames.iter().any(
            |frame| matches!(frame, Frame::Request { method, params, .. }
        if method == "session/set_config_option" && params["value"] == "ask")
        ),
        "{frames:?}"
    );
    type_key(&mut app, "x");
    assert_eq!(state.composer_text.get().to_string(), "x");
}

#[test]
fn model_search_down_and_enter_select_the_highlight() {
    let (mut app, state) = conversation(Prefs::default());
    state.picker_open.set(Some(PICKER_MODEL));
    app.frame();
    press(&mut app, Key::ArrowDown, Modifiers::default());
    press(&mut app, Key::Enter, Modifiers::default());
    assert_eq!(state.picker_open.get(), None);
    let frames = state.store.borrow_mut().take_outgoing();
    assert!(
        frames.iter().any(
            |frame| matches!(frame, Frame::Request { method, params, .. }
        if method == "session/set_config_option" && params["value"] == "b")
        ),
        "{frames:?}"
    );
}

#[test]
fn ctrl_enter_sends_the_draft_when_no_field_is_focused() {
    let (mut app, state) = conversation(Prefs::default());
    state.composer_text.set(TextDocument::from("hello"));
    app.frame();
    app.clear_focus();
    press(&mut app, Key::Enter, control());
    assert_eq!(state.composer_text.get().to_string(), "");
    let frames = state.store.borrow_mut().take_outgoing();
    assert!(
        frames
            .iter()
            .any(|frame| matches!(frame, Frame::Request { method, .. }
        if method == "session/prompt")),
        "{frames:?}"
    );
}

#[test]
fn ctrl_enter_in_find_does_not_send_the_draft() {
    let (mut app, state) = conversation(Prefs::default());
    state
        .composer_text
        .set(TextDocument::from("still composing"));
    press(&mut app, Key::Character("f".to_owned()), control());
    assert!(state.find_panel_open.get());
    press(&mut app, Key::Enter, control());
    assert_eq!(state.composer_text.get().to_string(), "still composing");
    assert!(state.store.borrow_mut().take_outgoing().is_empty());
}

#[test]
fn holding_escape_does_not_count_as_a_second_press() {
    let (mut app, state) = conversation(Prefs::default());
    let _ = state.store.borrow_mut().submit("hello");
    let _ = state.store.borrow_mut().take_outgoing();
    press(&mut app, Key::Escape, Modifiers::default());
    assert!(state.esc_armed.get().is_some());
    send_key(&mut app, Key::Escape, Modifiers::default(), true);
    assert!(state.esc_armed.get().is_some());
    assert!(state.store.borrow_mut().take_outgoing().is_empty());
    press(&mut app, Key::Escape, Modifiers::default());
    assert!(state.esc_armed.get().is_none());
    assert!(
        state
            .store
            .borrow_mut()
            .take_outgoing()
            .iter()
            .any(|frame| matches!(frame,
        Frame::Notification { method, .. } if method == "session/cancel"))
    );
}

#[test]
fn a_short_message_takes_the_place_of_the_key_hints() {
    let (mut app, state) = conversation(Prefs::default());
    let shows = |app: &App, text: &str| {
        app.semantics_nodes()
            .iter()
            .any(|node| [&node.label, &node.value].contains(&&Some(text.to_owned())))
    };
    assert!(shows(&app, "newline"));
    let message = (
        NoticeTone::Warn,
        "There is no session to compact".to_owned(),
    );
    state.flash.set(Some(Rc::new(message)));
    app.frame();
    assert!(shows(&app, "There is no session to compact"));
    assert!(!shows(&app, "newline"));
    state.flash.set(None);
    app.frame();
    assert!(shows(&app, "newline"));
}
