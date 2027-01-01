//! Types into and holds the settings dialog's number steppers.
//!
//! The dialog mounts in the headless shell like the real one does, the
//! engine answers a `_kage/options/list` ask, and the test drives the
//! pointer and the keyboard through the window's input events.

use std::rc::Rc;
use std::thread::sleep;
use std::time::Duration;

use kage_client::{Frame, RequestId, RpcError};
use kage_desktop::store::Store;
use kage_desktop::transport::State;
use kage_desktop::ui::bridge::AppState;
use kage_desktop::ui::overlays::Splash;
use kage_desktop::ui::settings::{STEP_HOLD_DELAY, STEP_REPEAT_PERIOD};
use kage_desktop::ui::{root_view, theme::theme_for};
use serde_json::json;
use smudge::core::app::{App, AppConfig, RepaintMode};
use smudge::core::geometry::{Point, Rect, Size};
use smudge::core::input::{InputEvent, Key, KeyEvent, Modifiers, PointerButton};
use smudge::core::semantics::Role;
use smudge::core::window::WindowState;
use smudge::prelude::*;

const OPTION: &str = "compaction_threshold";

fn request(frames: Vec<Frame>, name: &str) -> (RequestId, serde_json::Value) {
    frames
        .into_iter()
        .find_map(|frame| match frame {
            Frame::Request { id, method, params } if method == name => Some((id, params)),
            _ => None,
        })
        .unwrap_or_else(|| panic!("expected a {name} request"))
}

fn set_requests(frames: Vec<Frame>) -> Vec<serde_json::Value> {
    frames
        .into_iter()
        .filter_map(|frame| match frame {
            Frame::Request { method, params, .. } if method == "_kage/options/set" => Some(params),
            _ => None,
        })
        .collect()
}

fn fraction_option(value: f64) -> serde_json::Value {
    json!({"options": [
        {"name": OPTION, "toml": format!("agents.{OPTION}"),
         "doc": "Fill this much of the context before compacting.",
         "kind": "fraction", "default": value, "value": value,
         "configured": false, "live": true}
    ]})
}

fn settings_shell() -> (App, Rc<AppState>) {
    TextSystem::bundled_only().install();
    let mut store = Store::new("/workspace/default", false);
    store.set_connect(State::Connected);
    let state = Rc::new(AppState::new(store));
    state.refresh();
    state.refresh_settings();
    state.splash.set(Splash::Gone);
    state.welcome_open.set(false);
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
    state.settings_open.set(true);
    state.settings_section.set(1);
    app.frame();
    (app, state)
}

/// Asks for the engine options the way the dialog's nav press does and
/// answers with `options`, so the agents page renders its steppers.
fn answer_options(app: &mut App, state: &AppState, options: serde_json::Value) {
    let frame = {
        let mut store = state.store.borrow_mut();
        store.ask_engine_options();
        let (id, _) = request(store.take_outgoing(), "_kage/options/list");
        Frame::Success {
            id,
            result: options,
        }
    };
    state.store.borrow_mut().absorb(frame);
    state.refresh_settings();
    app.frame();
}

fn spin_button(app: &App, label: &str) -> Rect {
    app.semantics_nodes()
        .into_iter()
        .find(|node| node.role == Role::SpinButton && node.label.as_deref() == Some(label))
        .unwrap_or_else(|| panic!("missing spin button {label:?}"))
        .bounds
}

fn spin_button_value(app: &App, label: &str) -> String {
    app.semantics_nodes()
        .into_iter()
        .find(|node| node.role == Role::SpinButton && node.label.as_deref() == Some(label))
        .unwrap_or_else(|| panic!("missing spin button {label:?}"))
        .value
        .unwrap_or_default()
}

fn button_beside(app: &App, label: &str, of: Rect) -> Rect {
    let middle = of.y0 + of.height() / 2.0;
    app.semantics_nodes()
        .into_iter()
        .find(|node| {
            node.role == Role::Button
                && node.label.as_deref() == Some(label)
                && (node.bounds.y0 + node.bounds.height() / 2.0 - middle).abs() < 8.0
        })
        .unwrap_or_else(|| panic!("missing button {label:?} beside the stepper"))
        .bounds
}

fn press_at(app: &mut App, at: Point) {
    app.handle_event(InputEvent::PointerMoved {
        pointer: smudge::core::input::Pointer::MOUSE,
        position: at,
    });
    app.handle_event(InputEvent::PointerDown {
        pointer: smudge::core::input::Pointer::MOUSE,
        position: at,
        button: PointerButton::Primary,
    });
    app.frame();
}

fn release_at(app: &mut App, at: Point) {
    app.handle_event(InputEvent::PointerUp {
        pointer: smudge::core::input::Pointer::MOUSE,
        position: at,
        button: PointerButton::Primary,
    });
    app.frame();
}

fn click_at(app: &mut App, at: Point) {
    press_at(app, at);
    release_at(app, at);
}

/// Presses and releases `which`, holding the platform's command key when
/// `command` is set: Cmd on macOS and Ctrl elsewhere.
fn key(app: &mut App, which: Key, command: bool) {
    let modifiers = Modifiers {
        control: command && !cfg!(target_os = "macos"),
        meta: command && cfg!(target_os = "macos"),
        ..Modifiers::default()
    };
    app.handle_event(InputEvent::Key(KeyEvent {
        key: which.clone(),
        pressed: true,
        repeat: false,
        modifiers,
        text: None,
    }));
    app.handle_event(InputEvent::Key(KeyEvent {
        key: which,
        pressed: false,
        repeat: false,
        modifiers,
        text: None,
    }));
    app.frame();
}

fn type_text(app: &mut App, text: &str) {
    for character in text.chars() {
        key(app, Key::Character(character.to_string()), false);
    }
}

fn center(bounds: Rect) -> Point {
    Point {
        x: bounds.x0 + bounds.width() / 2.0,
        y: bounds.y0 + bounds.height() / 2.0,
    }
}

#[test]
fn typing_into_a_stepper_writes_the_engine_option() {
    let (mut app, state) = settings_shell();
    answer_options(&mut app, &state, fraction_option(0.7));
    let field = spin_button(&app, "Compact at");
    assert!(field.width() > 0.0 && field.height() > 0.0);

    click_at(&mut app, center(field));
    key(&mut app, Key::Character("a".to_owned()), true);
    type_text(&mut app, "0.85");
    key(&mut app, Key::Enter, false);

    let (_, params) = request(
        state.store.borrow_mut().take_outgoing(),
        "_kage/options/set",
    );
    assert_eq!(params["name"], OPTION);
    let written = params["value"].as_f64().unwrap();
    assert!((written - 0.85).abs() < 1e-9, "wrote {written}");
    assert_eq!(spin_button_value(&app, "Compact at"), "85%");
}

#[test]
fn leaving_a_stepper_keeps_the_exact_number_that_was_typed() {
    for (name, label, typed, value, shown) in [
        ("agent_timeout", "Run timeout", "90", 90, "90 s"),
        ("agent_budget", "Token budget", "500", 500, "500"),
        (
            "swarm_timeout_ms",
            "Worker timeout",
            "1.5 s",
            1_500,
            "1500 ms",
        ),
    ] {
        let (mut app, state) = settings_shell();
        let option = json!({"options": [
            {"name": name, "toml": name, "doc": "", "kind": "int", "min": 0, "max": 86_400_000,
             "default": 60_000, "value": 60_000, "configured": false, "live": false}
        ]});
        answer_options(&mut app, &state, option);
        let field = spin_button(&app, label);
        click_at(&mut app, center(field));
        key(&mut app, Key::Character("a".to_owned()), true);
        type_text(&mut app, typed);
        key(&mut app, Key::Enter, false);
        key(&mut app, Key::Tab, false);

        let writes = set_requests(state.store.borrow_mut().take_outgoing());
        assert_eq!(writes, [json!({"name": name, "value": value})]);
        assert_eq!(spin_button_value(&app, label), shown);
    }
}

#[test]
fn a_stepper_reverts_typing_that_is_no_number() {
    let (mut app, state) = settings_shell();
    answer_options(&mut app, &state, fraction_option(0.7));
    let field = spin_button(&app, "Compact at");

    click_at(&mut app, center(field));
    key(&mut app, Key::Character("a".to_owned()), true);
    type_text(&mut app, "not a number");
    key(&mut app, Key::Enter, false);

    assert!(state.store.borrow_mut().take_outgoing().is_empty());
    assert_eq!(spin_button_value(&app, "Compact at"), "70%");
}

#[test]
fn holding_a_step_button_keeps_stepping_until_release() {
    let (mut app, state) = settings_shell();
    answer_options(&mut app, &state, fraction_option(0.7));
    let field = spin_button(&app, "Compact at");
    let more = button_beside(&app, "More", field);

    press_at(&mut app, center(more));
    let first = set_requests(state.store.borrow_mut().take_outgoing());
    assert_eq!(first.len(), 1, "the press itself steps once");
    assert!((first[0]["value"].as_f64().unwrap() - 0.75).abs() < 1e-9);

    sleep(STEP_HOLD_DELAY + Duration::from_millis(60));
    app.frame();
    let second = set_requests(state.store.borrow_mut().take_outgoing());
    assert_eq!(second.len(), 1, "the hold delay steps again");
    assert!((second[0]["value"].as_f64().unwrap() - 0.8).abs() < 1e-9);

    sleep(STEP_REPEAT_PERIOD + Duration::from_millis(40));
    app.frame();
    let third = set_requests(state.store.borrow_mut().take_outgoing());
    assert_eq!(third.len(), 1, "the hold repeats");
    assert!((third[0]["value"].as_f64().unwrap() - 0.85).abs() < 1e-9);

    release_at(&mut app, center(more));
    assert!(
        state.store.borrow_mut().take_outgoing().is_empty(),
        "releasing a held button must not step once more"
    );
}

#[test]
fn an_open_page_follows_an_edit_of_the_config_file() {
    let (mut app, state) = settings_shell();
    answer_options(&mut app, &state, fraction_option(0.7));

    state.store.borrow_mut().absorb(Frame::Notification {
        method: "_kage/models/changed".to_owned(),
        params: json!({}),
    });
    let (id, _) = request(
        state.store.borrow_mut().take_outgoing(),
        "_kage/options/list",
    );
    state.store.borrow_mut().absorb(Frame::Success {
        id,
        result: fraction_option(0.5),
    });
    state.refresh_all();
    app.frame();

    assert_eq!(spin_button_value(&app, "Compact at"), "50%");
    assert!(
        set_requests(state.store.borrow_mut().take_outgoing()).is_empty(),
        "what the engine reports is not written back"
    );
}

/// A page opened while the config file is broken says so, and shows its
/// settings once the file is repaired.
#[test]
fn a_page_opened_on_a_broken_config_recovers_with_the_file() {
    let (mut app, state) = settings_shell();
    let asked = |state: &AppState| {
        let frames = state.store.borrow_mut().take_outgoing();
        request(frames, "_kage/options/list").0
    };
    state.store.borrow_mut().ask_engine_options();
    let id = asked(&state);
    state.store.borrow_mut().absorb(Frame::Failure {
        id,
        error: RpcError::new(-32603, "kage.config.stav:8:20"),
    });
    state.refresh_all();
    app.frame();

    state.store.borrow_mut().absorb(Frame::Notification {
        method: "_kage/models/changed".to_owned(),
        params: json!({}),
    });
    let id = asked(&state);
    state.store.borrow_mut().absorb(Frame::Success {
        id,
        result: fraction_option(0.5),
    });
    state.refresh_all();
    app.frame();
    assert_eq!(spin_button_value(&app, "Compact at"), "50%");
}

#[test]
fn a_refused_number_goes_back_to_the_value_in_effect() {
    let (mut app, state) = settings_shell();
    answer_options(&mut app, &state, fraction_option(0.7));
    let field = spin_button(&app, "Compact at");
    let more = button_beside(&app, "More", field);
    click_at(&mut app, center(more));
    assert_eq!(spin_button_value(&app, "Compact at"), "75%");

    let (id, _) = request(
        state.store.borrow_mut().take_outgoing(),
        "_kage/options/set",
    );
    state.store.borrow_mut().absorb(Frame::Failure {
        id,
        error: kage_client::RpcError::new(-32000, "the file is read only"),
    });
    state.refresh_all();
    app.frame();
    assert_eq!(spin_button_value(&app, "Compact at"), "70%");
}

#[test]
fn an_option_the_user_set_can_go_back_to_its_default() {
    let (mut app, state) = settings_shell();
    answer_options(&mut app, &state, fraction_option(0.8));
    let reset = |app: &App| {
        let mut nodes = app.semantics_nodes().into_iter();
        nodes.find(|node| node.label.as_deref() == Some("Reset Compact at"))
    };
    assert!(reset(&app).is_none(), "the default is in effect");

    let mut set = fraction_option(0.5);
    set["options"][0]["configured"] = json!(true);
    answer_options(&mut app, &state, set);
    let button = reset(&app).unwrap().bounds;
    click_at(&mut app, center(button));
    let (id, params) = request(
        state.store.borrow_mut().take_outgoing(),
        "_kage/options/set",
    );
    assert_eq!(params, json!({"name": OPTION, "value": null}));

    state.store.borrow_mut().absorb(Frame::Success {
        id,
        result: fraction_option(0.8),
    });
    state.refresh_all();
    app.frame();
    assert_eq!(spin_button_value(&app, "Compact at"), "80%");
    assert!(reset(&app).is_none());
}

#[test]
fn the_model_of_subagents_is_picked_from_the_models_of_the_engine() {
    let (mut app, state) = settings_shell();
    let option = |model: &str| {
        json!({"options": [
            {"name": "agent_model", "toml": "agents.model", "doc": "Model agents run.",
             "kind": "str", "default": "inherit", "value": model}
        ]})
    };
    answer_options(&mut app, &state, option("inherit"));
    let field = |app: &App| {
        let mut nodes = app.semantics_nodes().into_iter();
        nodes
            .find(|node| node.label.as_deref() == Some("Model"))
            .expect("the field of the model")
    };
    assert_eq!(field(&app).value.as_deref(), Some("Inherit"));

    state.store.borrow_mut().ask_models();
    let (id, _) = request(
        state.store.borrow_mut().take_outgoing(),
        "_kage/models/list",
    );
    state.store.borrow_mut().absorb(Frame::Success {
        id,
        result: json!({"providers": [
            {"id": "one", "name": "One", "models": [{"id": "one/alpha", "name": "Alpha"}]},
            {"id": "two", "name": "Two", "models": [{"id": "two/beta", "name": "Beta"}]}
        ]}),
    });
    state.refresh_all();
    app.frame();

    let bounds = field(&app).bounds;
    click_at(&mut app, center(bounds));
    type_text(&mut app, "beta");
    key(&mut app, Key::Enter, false);
    app.frame();
    let (_, params) = request(
        state.store.borrow_mut().take_outgoing(),
        "_kage/options/set",
    );
    assert_eq!(params, json!({"name": "agent_model", "value": "two/beta"}));
    assert_eq!(field(&app).value.as_deref(), Some("Beta \u{b7} Two"));
}
