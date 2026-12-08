//! Headless regressions for reconciliation of the live transcript.

use std::rc::Rc;

use kage_client::Frame;
use kage_desktop::store::Store;
use kage_desktop::transport::Event;
use kage_desktop::ui::bridge::AppState;
use kage_desktop::ui::theme::theme_for;
use kage_desktop::ui::transcript::transcript;
use serde_json::{Value, json};
use smudge::core::app::{App, AppConfig, RepaintMode};
use smudge::core::geometry::Point;
use smudge::core::input::InputEvent;
use smudge::core::semantics::SemanticsNode;
use smudge::prelude::*;

fn mount() -> (App, Rc<AppState>) {
    TextSystem::bundled_only().install();
    let mut store = Store::empty();
    store.new_session();
    let id = store
        .take_outgoing()
        .into_iter()
        .find_map(|frame| match frame {
            Frame::Request { id, method, .. } if method == "session/new" => Some(id),
            _ => None,
        })
        .expect("the session open is sent");
    store.absorb(Frame::Success {
        id,
        result: json!({"sessionId": "test"}),
    });
    let state = Rc::new(AppState::new(store));
    let build = Rc::clone(&state);
    let mut app = App::new(
        AppConfig {
            viewport: Size::new(800.0, 600.0),
            scale: 1.0,
            clear_color: Color::WHITE,
            repaint: RepaintMode::Damage,
        },
        move || transcript(&build).into_any(),
    );
    app.set_theme(theme_for(true));
    (app, state)
}

/// Applies `value` and lets the view settle: the transcript list mounts
/// rows once it has measured its viewport, a frame after it first lays
/// out.
fn update(app: &mut App, state: &AppState, value: Value) {
    state.apply_event(&Event::Frame(Frame::Notification {
        method: "session/update".to_owned(),
        params: json!({"sessionId": "test", "update": value}),
    }));
    app.frame();
    app.frame();
}

fn text(app: &mut App, state: &AppState, text: &str) {
    update(
        app,
        state,
        json!({"sessionUpdate": "agent_message_chunk", "content": {"type": "text", "text": text}}),
    );
}

fn node(app: &App, text: &str) -> SemanticsNode {
    let nodes = app.semantics_nodes();
    nodes
        .into_iter()
        .find(|node| node.label.as_deref() == Some(text) || node.value.as_deref() == Some(text))
        .unwrap_or_else(|| panic!("missing {text:?}"))
}

#[test]
fn streaming_text_updates_without_replacing_completed_markdown_blocks() {
    let (mut app, state) = mount();
    text(&mut app, &state, "# Result\n\nOne");
    let heading = node(&app, "Result").id;
    node(&app, "One");
    text(&mut app, &state, " two");
    assert_eq!(node(&app, "Result").id, heading);
    node(&app, "One two");
}

#[test]
fn a_late_tool_update_redraws_the_earlier_row() {
    let (mut app, state) = mount();
    update(
        &mut app,
        &state,
        json!({"sessionUpdate": "tool_call", "toolCallId": "call", "title": "shell", "status": "pending"}),
    );
    text(&mut app, &state, "Following text");
    let following = node(&app, "Following text").id;
    update(
        &mut app,
        &state,
        json!({"sessionUpdate": "tool_call_update", "toolCallId": "call", "status": "completed",
        "content": [{"type": "content", "content": {"type": "text", "text": "Late tool output"}}]}),
    );
    node(&app, "Late tool output");
    assert_eq!(node(&app, "Following text").id, following);
}

#[test]
fn a_media_row_reports_invalid_base64_without_projecting_the_blob_as_text() {
    let (mut app, state) = mount();
    update(
        &mut app,
        &state,
        json!({"sessionUpdate": "agent_message_chunk", "content": {"type": "image", "mimeType": "image/png", "data": "not base64!"}}),
    );
    node(&app, "image/png: invalid base64 data");
    assert_eq!(state.lines(), vec!["Media (image/png)"]);
}

#[test]
fn scrolling_to_the_top_of_a_windowed_load_brings_the_older_page_in_place() {
    let (mut app, state) = mount();
    for turn in 0..30 {
        update(
            &mut app,
            &state,
            json!({"sessionUpdate": "user_message_chunk", "content": {"type": "text", "text": format!("prompt {turn}")}}),
        );
        text(&mut app, &state, &format!("reply {turn}"));
    }
    update(
        &mut app,
        &state,
        json!({"sessionUpdate": "session_info_update", "historyCursor": 10, "historyEnd": 70}),
    );
    let _ = state.store.borrow_mut().take_outgoing();

    app.handle_event(InputEvent::PointerMoved {
        position: Point { x: 400.0, y: 300.0 },
    });
    app.handle_event(InputEvent::Wheel {
        delta: Point {
            x: 0.0,
            y: -100_000.0,
        },
    });
    for _ in 0..4 {
        app.frame();
    }
    let asked = state
        .store
        .borrow_mut()
        .take_outgoing()
        .into_iter()
        .find_map(|frame| match frame {
            Frame::Request { id, method, params } if method == "_kage/session/history" => {
                Some((id, params))
            }
            _ => None,
        })
        .expect("reaching the top asks for the older page");
    assert_eq!(asked.1["cursor"], 10);
    let before = node(&app, "prompt 0").bounds;

    state.apply_event(&Event::Frame(Frame::Success {
        id: asked.0,
        result: json!({"updates": [
            {"sessionUpdate": "user_message_chunk", "content": {"type": "text", "text": "older prompt"}},
            {"sessionUpdate": "agent_message_chunk", "content": {"type": "text", "text": "older reply"}},
        ]}),
    }));
    app.frame();
    app.frame();
    let after = node(&app, "prompt 0").bounds;
    assert!(
        (after.y0 - before.y0).abs() < 16.0,
        "the rows in view stay put, moving only by the measured height of a \
         landed row above them: {before:?} to {after:?}"
    );
    assert!(node(&app, "older reply").bounds.y1 <= after.y0);
    assert_eq!(state.lines()[..2], ["older prompt", "older reply"]);
}
