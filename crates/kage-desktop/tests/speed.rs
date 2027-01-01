//! How long the window takes for a word that streams in, a typed letter and
//! a turn of the wheel in a long session. The times only mean something in
//! a release build:
//!
//! `cargo test --release -p kage-desktop --test speed -- --ignored --nocapture`

use std::rc::Rc;
use std::time::{Duration, Instant};

use kage_client::Frame;
use kage_desktop::store::Store;
use kage_desktop::transport::{Event, State};
use kage_desktop::ui::bridge::AppState;
use kage_desktop::ui::overlays::Splash;
use kage_desktop::ui::{root_view, theme::theme_for};
use serde_json::{Value, json};
use smudge::core::app::{App, AppConfig, RepaintMode};
use smudge::core::geometry::Point;
use smudge::core::input::{InputEvent, Key, KeyEvent, Modifiers, Pointer};
use smudge::core::window::WindowState;
use smudge::prelude::*;

/// The turns of the session, each a prompt, three calls and an answer.
const TURNS: usize = 1000;
/// One frame at 60 frames a second.
const FRAME: Duration = Duration::from_millis(16);

fn update(update: &Value) -> Frame {
    Frame::Notification {
        method: "session/update".to_owned(),
        params: json!({"sessionId": "s", "update": update}),
    }
}

fn text(kind: &str, message: &str, text: &str) -> Frame {
    update(&json!({
        "sessionUpdate": kind,
        "messageId": message,
        "content": {"type": "text", "text": text},
    }))
}

/// A session of [`TURNS`] turns with 30 KB of tool output in each.
fn long_session() -> Store {
    let mut store = Store::new("/w", false);
    store.set_connect(State::Connected);
    store.new_session();
    let sent = store.take_outgoing();
    let opens = sent.into_iter().find_map(|frame| match frame {
        Frame::Request { id, method, .. } if method == "session/new" => Some(id),
        _ => None,
    });
    store.absorb(Frame::Success {
        id: opens.expect("the session was asked for"),
        result: json!({"sessionId": "s"}),
    });
    let output = "a line of output that a tool printed\n".repeat(280);
    let edit = json!({"path": "src/a.rs", "old": "a\n".repeat(40), "new": "b\n".repeat(40)});
    let calls = [
        ("read", "read", json!({"path": "src/a.rs"})),
        ("shell", "execute", json!({"command": "cargo test"})),
        ("edit", "edit", edit),
    ];
    for turn in 0..TURNS {
        store.absorb(text("user_message_chunk", "", &format!("question {turn}")));
        for (title, kind, input) in &calls {
            store.absorb(update(&json!({
                "sessionUpdate": "tool_call",
                "toolCallId": format!("{title}-{turn}"),
                "title": title,
                "kind": kind,
                "status": "completed",
                "rawInput": input,
                "content": [{"type": "content", "content": {"type": "text", "text": output}}],
            })));
        }
        let answer = "An answer with **some** text. ".repeat(30);
        store.absorb(text("agent_message_chunk", &format!("m{turn}"), &answer));
    }
    store.absorb(text("user_message_chunk", "", "go on"));
    store
}

/// Runs `step` `count` times and checks that half of them fit in a frame.
fn measure(name: &str, count: usize, mut step: impl FnMut(usize)) {
    let mut times: Vec<Duration> = (0..count)
        .map(|at| {
            let start = Instant::now();
            step(at);
            start.elapsed()
        })
        .collect();
    times.sort_unstable();
    let (median, slowest) = (times[count / 2], times[count - 1]);
    println!("{name}: median {median:?}, slowest {slowest:?}");
    assert!(median < FRAME, "{name} takes longer than a frame");
}

#[test]
#[ignore = "measures time, so it needs a release build"]
fn a_long_session_answers_within_a_frame() {
    TextSystem::bundled_only().install();
    let state = Rc::new(AppState::new(long_session()));
    state.refresh();
    state.splash.set(Splash::Gone);
    let mounted = Rc::clone(&state);
    let size = Size::new(1280.0, 800.0);
    let config = AppConfig {
        viewport: size,
        scale: 1.0,
        clear_color: Color::WHITE.into(),
        repaint: RepaintMode::Damage,
    };
    let mut app = App::new(config, move || root_view(&mounted));
    app.set_window_state(WindowState::default().with_size(size));
    theme_for(true).install(&mut app);
    for _ in 0..4 {
        app.frame();
    }

    let word = |at: usize, app: &mut App| {
        let more = if at % 12 == 11 { "word\n\n" } else { "word " };
        let arrived = text("agent_message_chunk", "live", more);
        state.apply_event(&Event::Frame(arrived));
        app.frame();
    };
    measure("a word that streams in", 150, |at| word(at, &mut app));
    state.composer_focus.request_focus(None);
    app.frame();
    measure("a typed letter", 60, |_| {
        app.handle_event(InputEvent::Key(KeyEvent {
            key: Key::Character("x".to_owned()),
            pressed: true,
            repeat: false,
            modifiers: Modifiers::default(),
            text: Some("x".to_owned()),
        }));
        state.refresh_all();
        app.frame();
    });
    app.handle_event(InputEvent::PointerMoved {
        pointer: Pointer::MOUSE,
        position: Point { x: 640.0, y: 400.0 },
    });
    measure("a turn of the wheel", 120, |_| {
        app.handle_event(InputEvent::Wheel {
            delta: Point { x: 0.0, y: -120.0 },
        });
        app.frame();
    });
    for (tab, name) in ["Changes", "Files", "Agents", "Terminal"]
        .iter()
        .enumerate()
    {
        state.workbench_open.set(true);
        state.workbench_tab.set(tab);
        app.frame();
        app.frame();
        let name = format!("a word with {name} open");
        measure(&name, 40, |at| word(at, &mut app));
    }
}
