//! Headless regressions for reconciliation of the live transcript.

use std::rc::Rc;
use std::time::Duration;

use kage_client::Frame;
use kage_desktop::store::Store;
use kage_desktop::transport::Event;
use kage_desktop::ui::bridge::AppState;
use kage_desktop::ui::find;
use kage_desktop::ui::theme::theme_for;
use kage_desktop::ui::transcript::transcript;
use serde_json::{Value, json};
use smudge::core::app::{App, AppConfig, RepaintMode};
use smudge::core::geometry::Point;
use smudge::core::input::{InputEvent, Pointer, PointerButton};
use smudge::core::semantics::{Role, SemanticsNode};
use smudge::core::timer::{Clock, VirtualClock};
use smudge::prelude::*;
use web_time::Instant;

fn mount() -> (App, Rc<AppState>) {
    mount_with(Clock::system())
}

fn mount_with(clock: Clock) -> (App, Rc<AppState>) {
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
    let mut app = App::with_clock(
        AppConfig {
            viewport: Size::new(800.0, 600.0),
            scale: 1.0,
            clear_color: Color::WHITE.into(),
            repaint: RepaintMode::Damage,
        },
        clock,
        move || transcript(&build).into_any(),
    );
    theme_for(true).install(&mut app);
    (app, state)
}

/// Applies `value` and lets the view settle: the transcript list mounts
/// rows once it has measured its viewport, a frame after it first lays
/// out.
fn update(app: &mut App, state: &AppState, value: Value) {
    update_in(app, state, "test", value);
}

fn update_in(app: &mut App, state: &AppState, session: &str, value: Value) {
    state.apply_event(&Event::Frame(Frame::Notification {
        method: "session/update".to_owned(),
        params: json!({"sessionId": session, "update": value}),
    }));
    app.frame();
    app.frame();
}

/// Fills `session` with `first` and then 30 turns below it, so the tail
/// shown leaves `first` far out of view.
fn bury(app: &mut App, state: &AppState, session: &str, first: &str) {
    let message = |kind: &str, text: &str| json!({"sessionUpdate": kind, "content": {"type": "text", "text": text}});
    update_in(app, state, session, message("agent_message_chunk", first));
    for turn in 0..30 {
        let prompt = format!("prompt {turn}");
        update_in(app, state, session, message("user_message_chunk", &prompt));
        let reply = format!("reply {turn}");
        update_in(app, state, session, message("agent_message_chunk", &reply));
    }
}

fn scroll_to_the_end(app: &mut App) {
    app.handle_event(InputEvent::PointerMoved {
        pointer: smudge::core::input::Pointer::MOUSE,
        position: Point { x: 400.0, y: 300.0 },
    });
    app.handle_event(InputEvent::Wheel {
        delta: Point {
            x: 0.0,
            y: 100_000.0,
        },
    });
    for _ in 0..3 {
        app.frame();
    }
}

fn in_view(app: &App, text: &str) -> bool {
    app.semantics_nodes().into_iter().any(|node| {
        (node.label.as_deref() == Some(text) || node.value.as_deref() == Some(text))
            && node.bounds.y1 > 0.0
            && node.bounds.y0 < 600.0
    })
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
fn an_agent_announced_after_its_call_opens_from_one_line() {
    let (mut app, state) = mount();
    update(
        &mut app,
        &state,
        json!({"sessionUpdate": "tool_call", "toolCallId": "call", "title": "agent",
            "status": "in_progress", "rawInput": {"description": "Count the tests"}}),
    );
    text(&mut app, &state, "Following text");
    update(
        &mut app,
        &state,
        json!({"sessionUpdate": "subagent_update", "subagentSessionId": "child",
            "toolCallId": "call", "name": "explore", "state": "running"}),
    );
    let row = node(&app, "Open agent Count the tests, Running");
    assert!(row.bounds.height() < 50.0, "{:?}", row.bounds);
}

#[test]
fn the_mark_of_a_running_agent_turns_until_it_ends() {
    let (mut app, state) = mount();
    update(
        &mut app,
        &state,
        json!({"sessionUpdate": "tool_call", "toolCallId": "call", "title": "agent",
            "rawInput": {"description": "Count the tests", "prompt": "count"}, "status": "pending"}),
    );
    let phase = |app: &mut App, phase: &str| {
        update(
            app,
            &state,
            json!({"sessionUpdate": "subagent_update", "subagentSessionId": "child",
                "toolCallId": "call", "name": "explore", "state": phase}),
        );
    };
    phase(&mut app, "running");
    assert!(app.is_animating());
    phase(&mut app, "completed");
    assert!(!app.is_animating());
}

#[test]
fn an_open_thought_shows_its_text_as_it_grows() {
    let (mut app, state) = mount();
    let think = |app: &mut App, text: &str| {
        update(
            app,
            &state,
            json!({"sessionUpdate": "agent_thought_chunk", "content": {"type": "text", "text": text}}),
        );
    };
    assert!(state.store.borrow_mut().prompt("Go"));
    think(&mut app, "\n");
    think(&mut app, "The");
    press(&mut app, "Thinking");
    node(&app, "The");
    think(&mut app, " user wants");
    node(&app, "The user wants");
    text(&mut app, &state, "An answer");
    node(&app, "The user wants");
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
fn a_small_image_keeps_its_size_at_the_side_of_who_sent_it() {
    const PNG: &str = "iVBORw0KGgoAAAANSUhEUgAAAAQAAAAECAYAAACp8Z5+AAAAEklEQVR4nGM4ISf3HxkzkC4AAEG4IDH7NXtmAAAAAElFTkSuQmCC";
    let (mut app, state) = mount();
    for from in ["user_message_chunk", "agent_message_chunk"] {
        update(
            &mut app,
            &state,
            json!({"sessionUpdate": from, "content": {"type": "image", "mimeType": "image/png", "data": PNG}}),
        );
    }
    let images = |app: &App| -> Vec<SemanticsNode> {
        let nodes = app.semantics_nodes();
        let shown = nodes.into_iter().filter(|node| node.role == Role::Image);
        shown.filter(|node| node.bounds.width() > 1.0).collect()
    };
    for _ in 0..400 {
        if images(&app).len() == 2 {
            break;
        }
        std::thread::sleep(Duration::from_millis(5));
        app.frame();
    }
    let shown = images(&app);
    assert_eq!(shown.len(), 2);
    for image in &shown {
        let size = image.bounds.size();
        assert_eq!((size.width.round(), size.height.round()), (4.0, 4.0));
    }
    assert!(shown[0].bounds.x0 > 400.0 && shown[1].bounds.x0 < 400.0);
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
        pointer: smudge::core::input::Pointer::MOUSE,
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
    state.detail.set_cursor(Some(1));
    state.vim.borrow_mut().set_cursor(Some(1));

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
    assert_eq!(
        state.vim.borrow().cursor(),
        Some(3),
        "the vim cursor stays on its row as the page lands above it"
    );

    let prompt = state
        .lines()
        .iter()
        .position(|line| line == "prompt 0")
        .expect("the prompt in view is still loaded");
    let at = Point {
        x: (after.x0 + after.x1) / 2.0,
        y: (after.y0 + after.y1) / 2.0,
    };
    app.handle_event(InputEvent::PointerMoved {
        pointer: smudge::core::input::Pointer::MOUSE,
        position: at,
    });
    app.frame();
    let rewind = node(&app, "Rewind to here").bounds;
    let press = Point {
        x: (rewind.x0 + rewind.x1) / 2.0,
        y: (rewind.y0 + rewind.y1) / 2.0,
    };
    app.handle_event(InputEvent::PointerMoved {
        pointer: smudge::core::input::Pointer::MOUSE,
        position: press,
    });
    app.handle_event(InputEvent::PointerDown {
        pointer: smudge::core::input::Pointer::MOUSE,
        position: press,
        button: PointerButton::Primary,
    });
    app.handle_event(InputEvent::PointerUp {
        pointer: smudge::core::input::Pointer::MOUSE,
        position: press,
        button: PointerButton::Primary,
    });
    app.frame();
    assert_eq!(
        state.rewind_index.get(),
        prompt,
        "a row on screen when the page landed names its item where it is now"
    );
}

#[test]
fn the_find_counter_stays_on_its_match_as_an_older_page_lands() {
    let (mut app, state) = mount();
    for turn in 0..6 {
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
        json!({"sessionUpdate": "session_info_update", "historyCursor": 10, "historyEnd": 22}),
    );
    let matches = |state: &AppState| find::find_matches(&state.lines(), "reply");
    state.find_query.set("reply".to_owned());
    state.find_matches.set(matches(&state));
    state.find_current.set(2);
    app.frame();
    state.store.borrow_mut().load_older();
    let asked = state
        .store
        .borrow_mut()
        .take_outgoing()
        .into_iter()
        .find_map(|frame| match frame {
            Frame::Request { id, method, .. } if method == "_kage/session/history" => Some(id),
            _ => None,
        })
        .expect("an older page is asked for");
    state.apply_event(&Event::Frame(Frame::Success {
        id: asked,
        result: json!({"updates": [
            {"sessionUpdate": "user_message_chunk", "content": {"type": "text", "text": "older prompt"}},
            {"sessionUpdate": "agent_message_chunk", "content": {"type": "text", "text": "older reply"}},
        ]}),
    }));
    app.frame();
    let found = matches(&state);
    assert_eq!(found.len(), 7);
    assert_eq!(
        state.lines()[found[state.find_current.get()]],
        "reply 2",
        "the counter keeps the match it showed"
    );
}

fn history_ask(state: &AppState) -> kage_client::RequestId {
    state
        .store
        .borrow_mut()
        .take_outgoing()
        .into_iter()
        .find_map(|frame| match frame {
            Frame::Request { id, method, .. } if method == "_kage/session/history" => Some(id),
            _ => None,
        })
        .expect("the window is asked for")
}

#[test]
fn a_window_brought_back_forgets_the_rows_opened_and_the_cursor() {
    let (mut app, state) = mount();
    update(
        &mut app,
        &state,
        json!({"sessionUpdate": "user_message_chunk", "content": {"type": "text", "text": "go"}}),
    );
    text(&mut app, &state, "reply");
    {
        let mut store = state.store.borrow_mut();
        store.new_session();
        let opening = store
            .take_outgoing()
            .into_iter()
            .find_map(|frame| match frame {
                Frame::Request { id, method, .. } if method == "session/new" => Some(id),
                _ => None,
            })
            .expect("the second session opens");
        store.absorb(Frame::Success {
            id: opening,
            result: json!({"sessionId": "other"}),
        });
        store.set_active("test");
    }
    state.refresh();
    app.frame();
    let asked = history_ask(&state);
    state.detail.fold.update(|fold| fold.toggle(1));
    state.detail.set_cursor(Some(1));
    state.vim.borrow_mut().set_cursor(Some(1));
    state.rewind_index.set(1);
    state.rewind_dialog_open.set(true);
    state.apply_event(&Event::Frame(Frame::Success {
        id: asked,
        result: json!({"updates": [
            {"sessionUpdate": "user_message_chunk", "content": {"type": "text", "text": "earlier"}},
            {"sessionUpdate": "agent_message_chunk", "content": {"type": "text", "text": "answer"}},
            {"sessionUpdate": "user_message_chunk", "content": {"type": "text", "text": "go"}},
            {"sessionUpdate": "agent_message_chunk", "content": {"type": "text", "text": "reply"}},
        ]}),
    }));
    app.frame();
    assert_eq!(state.lines()[..2], ["earlier", "answer"]);
    assert!(
        !state.detail.fold.get().is_open(1),
        "the row opened was another item"
    );
    assert_eq!(state.detail.cursor(), None);
    assert_eq!(state.vim.borrow().cursor(), None);
    assert!(
        !state.rewind_dialog_open.get(),
        "a rewind named by the old index would drop the wrong prompt"
    );
}

#[test]
fn a_page_landing_with_no_match_shown_keeps_the_counter_at_the_first() {
    let (mut app, state) = mount();
    for turn in 0..3 {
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
        json!({"sessionUpdate": "session_info_update", "historyCursor": 10, "historyEnd": 16}),
    );
    state.find_query.set("older".to_owned());
    state.store.borrow_mut().load_older();
    let asked = history_ask(&state);
    state.apply_event(&Event::Frame(Frame::Success {
        id: asked,
        result: json!({"updates": [
            {"sessionUpdate": "user_message_chunk", "content": {"type": "text", "text": "older one"}},
            {"sessionUpdate": "agent_message_chunk", "content": {"type": "text", "text": "older two"}},
        ]}),
    }));
    app.frame();
    assert_eq!(state.find_current.get(), 0);
}

#[test]
fn stepping_onto_the_only_match_brings_it_back_into_view() {
    let (mut app, state) = mount();
    bury(&mut app, &state, "test", "the needle");
    let in_view = |app: &App| in_view(app, "the needle");
    assert!(!in_view(&app), "the tail is shown, not the first row");
    state.find_matches.set(vec![0]);
    state.find_current.set(0);
    for _ in 0..3 {
        app.frame();
    }
    assert!(in_view(&app), "the first step reveals the match");

    scroll_to_the_end(&mut app);
    assert!(!in_view(&app));
    state.find_current.set(0);
    for _ in 0..3 {
        app.frame();
    }
    assert!(in_view(&app), "stepping again brings it back");
}

#[test]
fn a_match_in_another_session_is_shown_though_it_sits_where_the_last_did() {
    let (mut app, state) = mount();
    bury(&mut app, &state, "test", "the needle");
    state.find_matches.set(vec![0]);
    state.find_current.set(0);
    app.frame();
    app.frame();
    assert!(in_view(&app, "the needle"));

    open_another(&state);
    state.find_matches.set(Vec::new());
    bury(&mut app, &state, "other", "the other needle");
    scroll_to_the_end(&mut app);
    assert!(!in_view(&app, "the other needle"));
    state.find_matches.set(vec![0]);
    for _ in 0..3 {
        app.frame();
    }
    assert!(in_view(&app, "the other needle"));
}

/// Opens the session `other` beside the one on screen and shows it.
fn open_another(state: &AppState) {
    let opened = {
        let mut store = state.store.borrow_mut();
        store.new_session();
        store
            .take_outgoing()
            .into_iter()
            .find_map(|frame| match frame {
                Frame::Request { id, method, .. } if method == "session/new" => Some(id),
                _ => None,
            })
            .expect("the session open is sent")
    };
    state.apply_event(&Event::Frame(Frame::Success {
        id: opened,
        result: json!({"sessionId": "other"}),
    }));
}

#[test]
fn a_session_comes_back_where_the_user_left_it() {
    let (mut app, state) = mount();
    let long = "a long answer over many lines\n\n".repeat(60);
    let history: Vec<Value> = (0..30)
        .flat_map(|turn| {
            let reply = if turn == 12 { &long } else { "a short reply" };
            let chunk = |kind: &str, text: &str| json!({"sessionUpdate": kind, "content": {"type": "text", "text": text}});
            [
                chunk("user_message_chunk", &format!("prompt {turn}")),
                chunk("agent_message_chunk", reply),
            ]
        })
        .collect();
    for item in &history {
        update(&mut app, &state, item.clone());
    }
    let wheel = |app: &mut App, y: f32| {
        app.handle_event(InputEvent::PointerMoved {
            pointer: smudge::core::input::Pointer::MOUSE,
            position: Point { x: 400.0, y: 300.0 },
        });
        app.handle_event(InputEvent::Wheel {
            delta: Point { x: 0.0, y },
        });
        for _ in 0..3 {
            app.frame();
        }
    };
    while !in_view(&app, "prompt 12") {
        wheel(&mut app, -200.0);
    }
    wheel(&mut app, 300.0);
    assert!(!in_view(&app, "prompt 12") && !in_view(&app, "prompt 13"));
    wheel(&mut app, -300.0);
    let before = node(&app, "prompt 12").bounds.y0;
    wheel(&mut app, 300.0);

    open_another(&state);
    bury(&mut app, &state, "other", "first of the other");
    assert!(
        in_view(&app, "reply 29"),
        "another session shows its own end"
    );

    state.store.borrow_mut().set_active("test");
    state.refresh();
    app.frame();
    state.apply_event(&Event::Frame(Frame::Success {
        id: history_ask(&state),
        result: json!({"updates": history}),
    }));
    for _ in 0..4 {
        app.frame();
    }
    assert!(!in_view(&app, "prompt 12") && !in_view(&app, "prompt 13"));
    wheel(&mut app, -300.0);
    assert_eq!(node(&app, "prompt 12").bounds.y0, before);
}

#[test]
fn a_table_wider_than_the_view_scrolls_and_leaves_the_prose_wrapped_in_view() {
    let (mut app, state) = mount();
    let prose = "The prose above a wide table wraps at the width of the view, so every line of it stays readable without scrolling sideways.";
    let wide = "a cell long enough to reach the widest a column may grow before it wraps";
    text(
        &mut app,
        &state,
        &format!("{prose}\n\n| One | Two |\n|---|---|\n| {wide} | {wide} |\n"),
    );
    let bounds = node(&app, prose).bounds;
    assert!(
        bounds.x1 <= 800.0,
        "the prose ends inside the 800 pixel view, not at {}",
        bounds.x1
    );
}

/// The text of the replies on screen, with `clock` moved by `ms` before the
/// frame.
fn reply_after(app: &mut App, clock: &VirtualClock, ms: u64) -> String {
    clock.advance(Duration::from_millis(ms));
    app.frame();
    app.frame();
    let shown: Vec<String> = app
        .semantics_nodes()
        .iter()
        .filter_map(|node| node.label.clone().or_else(|| node.value.clone()))
        .collect();
    shown.join("\n")
}

#[test]
fn a_burst_of_a_reply_shows_in_steps_and_its_end_at_once() {
    let clock = VirtualClock::new(Instant::now());
    let (mut app, state) = mount_with(clock.clone().into());
    state.store.borrow_mut().prompt("go");
    let prompt = state
        .store
        .borrow_mut()
        .take_outgoing()
        .into_iter()
        .find_map(|frame| match frame {
            Frame::Request { id, method, .. } if method == "session/prompt" => Some(id),
            _ => None,
        })
        .expect("the prompt is sent");
    state.refresh();
    let apply = |app: &mut App, frame: Frame| {
        app.configure(|_| state.apply_event(&Event::Frame(frame)));
    };
    let chunk = |app: &mut App, text: &str| {
        let update = json!({"sessionUpdate": "agent_message_chunk", "content": {"type": "text", "text": text}});
        let params = json!({"sessionId": "test", "update": update});
        let method = "session/update".to_owned();
        apply(app, Frame::Notification { method, params });
    };
    let count = |shown: &str| shown.matches('x').count();

    chunk(&mut app, &"x".repeat(400));
    let steps: Vec<usize> = [0, 50, 50]
        .into_iter()
        .map(|ms| count(&reply_after(&mut app, &clock, ms)))
        .collect();
    assert_eq!(steps, [100, 175, 231]);
    for _ in 0..8 {
        reply_after(&mut app, &clock, 50);
    }
    assert_eq!(count(&reply_after(&mut app, &clock, 50)), 400);

    state
        .store
        .borrow_mut()
        .update_prefs(|prefs| prefs.smooth_stream = false);
    chunk(&mut app, &"x".repeat(300));
    assert_eq!(
        count(&reply_after(&mut app, &clock, 0)),
        700,
        "without smooth streaming a burst shows at once"
    );

    chunk(&mut app, "\n\n| a | b |\n| - | - |\n| cell | two |\n");
    reply_after(&mut app, &clock, 50);
    let waiting = reply_after(&mut app, &clock, 50);
    assert!(waiting.contains("Writing a table, 1 row"), "{waiting}");
    assert!(!waiting.contains("cell"), "{waiting}");

    let result = json!({"stopReason": "end_turn"});
    apply(&mut app, Frame::Success { id: prompt, result });
    let ended = reply_after(&mut app, &clock, 0);
    assert!(ended.contains("cell"), "{ended}");
    assert!(!ended.contains("Writing a table"), "{ended}");
}

#[test]
fn a_run_of_reads_and_searches_folds_into_one_row() {
    let (mut app, state) = mount();
    let call = |app: &mut App, id: &str, title: &str, path: &str, status: &str| {
        let value = json!({
            "sessionUpdate": "tool_call",
            "toolCallId": id,
            "title": title,
            "status": status,
            "rawInput": {"path": path, "pattern": path},
        });
        update(app, &state, value);
    };
    let shows = |app: &App, text: &str| {
        app.semantics_nodes().iter().any(|node| {
            [&node.label, &node.value]
                .into_iter()
                .flatten()
                .any(|shown| shown.contains(text))
        })
    };
    call(&mut app, "1", "read", "one.rs", "completed");
    assert!(shows(&app, "one.rs"), "a single call stays as it is");
    call(&mut app, "2", "grep", "needle", "completed");
    call(&mut app, "3", "read", "broken.rs", "failed");
    call(&mut app, "4", "read", "four.rs", "completed");
    let head = "Explored 1 file, 1 search";
    assert!(shows(&app, head));
    for (text, shown) in [
        ("one.rs", false),
        ("needle", false),
        ("broken.rs", true),
        ("four.rs", true),
    ] {
        assert_eq!(shows(&app, text), shown, "{text}");
    }

    press(&mut app, head);
    assert!(shows(&app, head) && shows(&app, "one.rs") && shows(&app, "needle"));
    press(&mut app, head);
    assert!(!shows(&app, "one.rs"));

    state.find_matches.set(vec![1]);
    app.frame();
    app.frame();
    assert!(shows(&app, "needle"), "a match inside the run is shown");
}

/// Presses the middle of the node labeled `label`.
fn press(app: &mut App, label: &str) {
    let bounds = node(app, label).bounds;
    let position = Point {
        x: f32::midpoint(bounds.x0, bounds.x1),
        y: f32::midpoint(bounds.y0, bounds.y1),
    };
    let pointer = smudge::core::input::Pointer::MOUSE;
    app.handle_event(InputEvent::PointerMoved { pointer, position });
    let button = PointerButton::Primary;
    app.handle_event(InputEvent::PointerDown {
        pointer,
        position,
        button,
    });
    app.handle_event(InputEvent::PointerUp {
        pointer,
        position,
        button,
    });
    app.frame();
    app.frame();
}

/// Holds the primary button from `from` to `to`.
fn drag(app: &mut App, from: Point, to: Point) {
    let (pointer, button) = (Pointer::MOUSE, PointerButton::Primary);
    let moved = |position| InputEvent::PointerMoved { pointer, position };
    app.handle_event(moved(from));
    app.frame();
    app.handle_event(InputEvent::PointerDown {
        pointer,
        position: from,
        button,
    });
    app.handle_event(moved(to));
    app.handle_event(InputEvent::PointerUp {
        pointer,
        position: to,
        button,
    });
    app.frame();
    app.frame();
}

/// The left end of the text `text`, and a point on its line `along` of it.
fn on_text(app: &App, text: &str, along: f32) -> (Point, Point) {
    let bounds = node(app, text).bounds;
    let y = f32::midpoint(bounds.y0, bounds.y1);
    let at = |x| Point { x, y };
    (
        at(bounds.x0 + 1.0),
        at(bounds.x0 + bounds.width() * along - 1.0),
    )
}

#[test]
fn a_selection_ends_when_another_message_takes_the_focus() {
    let (mut app, state) = mount();
    text(&mut app, &state, "The first answer");
    update(
        &mut app,
        &state,
        json!({"sessionUpdate": "user_message_chunk", "content": {"type": "text", "text": "A question"}}),
    );
    let selected = |app: &App, text: &str| node(app, text).text_selection.is_some();
    let (from, to) = on_text(&app, "The first answer", 0.1);
    drag(&mut app, from, to);
    assert!(selected(&app, "The first answer"));

    let (from, to) = on_text(&app, "A question", 1.0);
    drag(&mut app, from, to);
    assert!(selected(&app, "A question"));
    assert!(!selected(&app, "The first answer"));
}

#[test]
fn an_answer_copies_its_markdown_and_says_so_for_a_moment() {
    let clock = VirtualClock::new(Instant::now());
    let (mut app, state) = mount_with(clock.clone().into());
    let clipboard = smudge::core::clipboard::MemoryClipboard::default();
    app.set_clipboard(Box::new(clipboard.clone()));
    let table = "| a | b |\n| - | - |\n| 1 | **2** |";
    text(&mut app, &state, table);
    let (corner, _) = on_text(&app, "a", 0.0);
    app.handle_event(InputEvent::PointerMoved {
        pointer: Pointer::MOUSE,
        position: corner,
    });
    app.frame();
    let bounds = node(&app, "Copy").bounds;
    let button = Point {
        x: f32::midpoint(bounds.x0, bounds.x1),
        y: f32::midpoint(bounds.y0, bounds.y1),
    };
    drag(&mut app, button, button);
    let mut clipboard = clipboard;
    assert_eq!(
        smudge::core::clipboard::Clipboard::get(&mut clipboard).as_deref(),
        Some(table)
    );
    let says = |app: &App| node(app, "Copy").description;
    assert_eq!(says(&app).as_deref(), Some("Copied"));
    clock.advance(Duration::from_secs(2));
    app.frame();
    assert_eq!(says(&app).as_deref(), Some("Copy"));
}

#[test]
fn a_link_to_a_file_shows_the_file_in_the_side_panel() {
    let (mut app, state) = mount();
    let _ = state.store.borrow_mut().take_outgoing();
    text(&mut app, &state, "[the store](src/store.rs:12)");
    let (link, _) = on_text(&app, "the store", 0.0);
    drag(&mut app, link, link);
    let asked = state.store.borrow_mut().take_outgoing();
    assert!(
        asked.iter().any(|frame| matches!(frame,
            Frame::Request { method, params, .. }
                if method == "_kage/fs" && params["path"] == "src/store.rs")),
        "{asked:?}"
    );
    assert!(state.workbench_open.get());
    assert_eq!(state.workbench_tab.get(), 1);
}
