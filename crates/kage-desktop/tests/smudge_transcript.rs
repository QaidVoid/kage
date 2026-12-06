//! Headless regressions for reconciliation of the live transcript.

use std::rc::Rc;

use kage_client::Frame;
use kage_desktop::smudge_app::bridge::AppState;
use kage_desktop::smudge_app::theme::theme_for;
use kage_desktop::smudge_app::transcript::transcript;
use kage_desktop::store::Store;
use kage_desktop::transport::Event;
use serde_json::{Value, json};
use smudge::core::app::{App, AppConfig, RepaintMode};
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

fn update(app: &mut App, state: &AppState, value: Value) {
    state.apply_event(&Event::Frame(Frame::Notification {
        method: "session/update".to_owned(),
        params: json!({"sessionId": "test", "update": value}),
    }));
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
