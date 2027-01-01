//! What a user sees of a project: the slash commands and the dialogs of its
//! packages, the file restores and the question whether to trust it. The
//! question about this window's own preferences is among them, because it
//! opens over the same shell.

use std::rc::Rc;

use kage_client::wire::NoticeTone;
use kage_client::{Frame, RequestId, RpcError};
use kage_desktop::store::Store;
use kage_desktop::transport::{Event, State};
use kage_desktop::ui::bridge::AppState;
use kage_desktop::ui::composer::slash_commands;
use kage_desktop::ui::overlays::Splash;
use kage_desktop::ui::root_view;
use kage_desktop::ui::theme::theme_for;
use serde_json::{Value, json};
use smudge::core::app::{App, AppConfig, RepaintMode};
use smudge::core::geometry::Point;
use smudge::core::input::{InputEvent, Key, KeyEvent, Modifiers, PointerButton};
use smudge::core::reactive::prelude::*;
use smudge::prelude::{Color, IntoElement, Size, TextSystem};

/// A mounted shell over a scripted host.
struct Desktop {
    app: App,
    state: Rc<AppState>,
    sent: Vec<Frame>,
}

impl Desktop {
    /// A desktop on session `one`, whose packages offer `commands`.
    fn with_commands(commands: &Value) -> Self {
        TextSystem::bundled_only().install();
        let mut store = Store::new("/project", false);
        store.set_connect(State::Connected);
        store.handshake(false);
        let state = Rc::new(AppState::new(store));
        state.splash.set(Splash::Gone);
        let mounted = Rc::clone(&state);
        let mut app = App::new(
            AppConfig {
                viewport: Size::new(1100.0, 760.0),
                scale: 1.0,
                clear_color: Color::rgb(15, 14, 19).into(),
                repaint: RepaintMode::Damage,
            },
            move || root_view(&mounted).into_any(),
        );
        theme_for(true).install(&mut app);
        let mut desktop = Self {
            app,
            state,
            sent: Vec::new(),
        };
        desktop.answer(
            "initialize",
            json!({
                "protocolVersion": 1,
                "agentCapabilities": { "steer": true },
                "agentInfo": { "name": "kage", "version": "0.7.0" },
            }),
        );
        desktop.open("one");
        let attach = desktop.asked("_kage/ui/attach").1;
        assert_eq!(attach["sessionId"], "one");
        desktop.answer(
            "_kage/ui/attach",
            json!({
                "generation": 0, "keymap": [], "highlights": {}, "options": {},
                "optionSources": {}, "commands": commands, "status": {},
                "blockKinds": [], "autocomplete": false, "terminalHooks": false,
            }),
        );
        desktop
    }

    /// Opens a new session the host names `id`.
    fn open(&mut self, id: &str) {
        self.state.store.borrow_mut().new_session();
        self.answer("session/new", json!({ "sessionId": id }));
    }

    fn receive(&mut self, frame: Frame) {
        self.state.apply_event(&Event::Frame(frame));
        self.settle();
    }

    fn settle(&mut self) {
        self.state.pump_packages();
        for _ in 0..3 {
            self.app.frame();
        }
        self.state.pump_packages();
        let sent = self.state.store.borrow_mut().take_outgoing();
        self.sent.extend(sent);
    }

    /// The newest `method` request sent, with its params.
    fn asked(&mut self, method: &str) -> (RequestId, Value) {
        self.settle();
        let asked = self.sent.iter().rev().find_map(|frame| match frame {
            Frame::Request {
                id,
                method: sent,
                params,
            } if sent == method => Some((id.clone(), params.clone())),
            _ => None,
        });
        asked.unwrap_or_else(|| panic!("no {method} in {:?}", self.sent))
    }

    fn answer(&mut self, method: &str, result: Value) {
        let (id, _) = self.asked(method);
        self.receive(Frame::Success { id, result });
    }

    /// The host opens dialog `id` for the command that runs.
    fn open_dialog(&mut self, id: u64, kind: &str, payload: Value) {
        self.receive(Frame::Request {
            id: RequestId::Number(id),
            method: "_kage/ui/dialog".to_owned(),
            params: json!({ "kind": kind, "payload": payload }),
        });
    }

    /// Every answer sent to dialog `id`.
    fn answers(&mut self, id: u64) -> Vec<Value> {
        self.settle();
        let answers = self.sent.iter().filter_map(|frame| match frame {
            Frame::Success { id: to, result } if *to == RequestId::Number(id) => {
                Some(result.clone())
            }
            _ => None,
        });
        answers.collect()
    }

    fn press(&mut self, key: Key) {
        self.press_with(key, false);
    }

    fn control(&mut self, letter: &str) {
        self.press_with(Key::Character(letter.to_owned()), true);
    }

    fn press_with(&mut self, key: Key, control: bool) {
        self.app.handle_event(InputEvent::Key(KeyEvent {
            key,
            pressed: true,
            repeat: false,
            modifiers: Modifiers {
                control,
                ..Modifiers::default()
            },
            text: None,
        }));
        self.settle();
    }

    fn type_text(&mut self, text: &str) {
        for letter in text.chars() {
            self.press(Key::Character(letter.to_string()));
        }
    }

    /// Submits `line` from the composer.
    fn submit(&mut self, line: &str) {
        self.state.draft.set(line.into());
        self.state.composer_focus.request_focus(None);
        self.settle();
        self.press(Key::Enter);
    }

    fn click(&mut self, name: &str) {
        let nodes = self.app.semantics_nodes();
        let node = nodes
            .iter()
            .find(|node| [&node.label, &node.value].contains(&&Some(name.to_owned())))
            .unwrap_or_else(|| panic!("no {name}"));
        let position = Point {
            x: f32::midpoint(node.bounds.x0, node.bounds.x1),
            y: f32::midpoint(node.bounds.y0, node.bounds.y1),
        };
        let button = PointerButton::Primary;
        for event in [
            InputEvent::PointerMoved {
                pointer: smudge::core::input::Pointer::MOUSE,
                position,
            },
            InputEvent::PointerDown {
                pointer: smudge::core::input::Pointer::MOUSE,
                position,
                button,
            },
            InputEvent::PointerUp {
                pointer: smudge::core::input::Pointer::MOUSE,
                position,
                button,
            },
        ] {
            self.app.handle_event(event);
        }
        self.settle();
    }

    fn shows(&self, text: &str) -> bool {
        let nodes = self.app.semantics_nodes();
        nodes
            .iter()
            .any(|node| node.label.as_deref() == Some(text) || node.value.as_deref() == Some(text))
    }

    fn draft(&self) -> String {
        self.state.composer_text.get().to_string()
    }

    /// The messages raised since the last call.
    fn notes(&mut self) -> Vec<(NoticeTone, String)> {
        let notes = self.state.store.borrow_mut().take_notes();
        notes
            .into_iter()
            .map(|note| (note.tone, note.text))
            .collect()
    }
}

fn greet() -> Value {
    json!([{ "name": "greet", "description": "Says hello" }])
}

#[test]
fn a_package_command_shows_its_text_and_inserts_after_the_draft() {
    let mut desktop = Desktop::with_commands(&greet());
    desktop.submit("/greet Ada");
    let (_, params) = desktop.asked("_kage/ui/command");
    assert_eq!(
        params,
        json!({ "cwd": "/project", "sessionId": "one", "name": "greet", "args": "Ada" })
    );
    assert_eq!(desktop.draft(), "");

    desktop.type_text("next");
    desktop.answer(
        "_kage/ui/command",
        json!({ "text": "Hello Ada", "insert": "@notes.md" }),
    );
    assert_eq!(
        desktop.notes(),
        [(NoticeTone::Info, "Hello Ada".to_owned())]
    );
    assert_eq!(desktop.draft(), "next @notes.md");

    desktop.submit("/greet");
    desktop.answer(
        "_kage/ui/command",
        json!({ "text": "no name", "isError": true }),
    );
    assert_eq!(desktop.notes(), [(NoticeTone::Error, "no name".to_owned())]);
    let prompted = desktop
        .sent
        .iter()
        .any(|frame| matches!(frame, Frame::Request { method, .. } if method == "session/prompt"));
    assert!(!prompted, "a package command is not a prompt");
}

#[test]
fn sharing_the_preferences_of_this_window_sends_them_to_the_host() {
    let mut desktop = Desktop::with_commands(&json!([]));
    desktop.state.store.borrow_mut().toggle_star("zai/glm-5.3");
    desktop.state.store.borrow_mut().ask_config();
    desktop.answer(
        "_kage/config/get",
        json!({ "desktop": {}, "marks": { "pinned": ["other"] } }),
    );
    let early = desktop
        .sent
        .iter()
        .any(|frame| matches!(frame, Frame::Request { method, .. } if method == "_kage/marks/set"));
    assert!(!early, "nothing goes out unasked");
    assert!(desktop.shows("Share these preferences?"));
    desktop.click("Share");
    assert!(!desktop.shows("Share these preferences?"));
    let (_, params) = desktop.asked("_kage/marks/set");
    assert_eq!(params, json!({ "starred": { "zai/glm-5.3": true } }));
}

#[test]
fn dialogs_show_one_after_another_and_each_answer_reaches_the_host() {
    let mut desktop = Desktop::with_commands(&greet());
    desktop.submit("/greet");
    desktop.open_dialog(
        1,
        "ui.select",
        json!({ "title": "Greet whom?", "items": [
            "Ada",
            { "label": "Grace", "value": { "id": 1 }, "detail": "the singer" },
            { "label": "Grace", "value": { "id": 2 }, "detail": "the admiral" },
        ] }),
    );
    desktop.open_dialog(
        2,
        "ui.confirm",
        json!({ "title": "Send it?", "message": "She will read it." }),
    );
    desktop.open_dialog(3, "ui.input", json!({ "title": "Subject" }));
    desktop.open_dialog(
        4,
        "ui.editor",
        json!({ "title": "Letter", "prefill": "Dear" }),
    );
    assert!(desktop.shows("Greet whom?") && !desktop.shows("Send it?"));

    desktop.type_text("admiral");
    assert!(!desktop.shows("Ada"), "the query narrows the rows");
    desktop.press(Key::Enter);
    assert_eq!(desktop.answers(1), [json!({ "id": 2 })]);

    assert!(desktop.shows("She will read it."));
    desktop.click("Yes");
    assert_eq!(desktop.answers(2), [json!(true)]);

    desktop.type_text("hi");
    desktop.press(Key::Enter);
    assert_eq!(desktop.answers(3), [json!("hi")]);

    desktop.press(Key::End);
    desktop.press(Key::Enter);
    desktop.type_text("G");
    desktop.click("Save");
    assert_eq!(desktop.answers(4), [json!("Dear\nG")]);
    assert_eq!(desktop.draft(), "", "no key reached the composer");
}

#[test]
fn a_dismissed_or_abandoned_dialog_answers_null_once() {
    let ask = || json!({ "title": "Name?" });
    let mut desktop = Desktop::with_commands(&greet());
    desktop.submit("/greet");
    desktop.open_dialog(1, "ui.input", ask());
    desktop.press(Key::Escape);
    assert_eq!(desktop.answers(1), [Value::Null]);
    assert!(!desktop.shows("Name?"));

    desktop.open_dialog(2, "ui.input", ask());
    desktop.open_dialog(3, "ui.unheard_of", ask());
    assert_eq!(desktop.answers(3), [Value::Null], "it cannot be shown");
    desktop.open("two");
    assert_eq!(desktop.answers(2), [Value::Null], "the session was left");
    assert!(!desktop.shows("Name?"));
    desktop.open_dialog(4, "ui.input", ask());
    assert_eq!(desktop.answers(4), [Value::Null], "its command was left");
    desktop.answer("_kage/ui/command", json!({ "text": "", "insert": "late" }));
    assert_eq!(desktop.draft(), "", "it inserts nothing here");

    let snapshot = json!({
        "generation": 0, "keymap": [], "highlights": {}, "options": {}, "optionSources": {},
        "commands": greet(), "status": {}, "blockKinds": [], "autocomplete": false,
        "terminalHooks": false,
    });
    desktop.answer("_kage/ui/attach", snapshot);
    desktop.submit("/greet");
    desktop.open_dialog(5, "ui.input", ask());
    assert!(desktop.shows("Name?"));
    desktop.state.apply_event(&Event::State(State::Closed));
    assert_eq!(desktop.answers(5), [Value::Null], "the link dropped");
    assert!(!desktop.shows("Name?"));
}

#[test]
fn a_command_of_the_new_session_screen_does_not_follow_into_another_session() {
    let mut desktop = Desktop::with_commands(&greet());
    desktop.open("two");
    desktop.state.store.borrow_mut().show_welcome();
    desktop.settle();
    let snapshot = json!({
        "generation": 0, "keymap": [], "highlights": {}, "options": {}, "optionSources": {},
        "commands": greet(), "status": {}, "blockKinds": [], "autocomplete": false,
        "terminalHooks": false,
    });
    desktop.answer("_kage/ui/attach", snapshot);
    desktop
        .state
        .store
        .borrow_mut()
        .run_package_command("greet", "");
    desktop.settle();
    desktop.state.store.borrow_mut().set_active("one");
    desktop.answer("_kage/ui/command", json!({ "text": "", "insert": "late" }));
    assert_eq!(desktop.draft(), "");
}

#[test]
fn a_package_completes_the_draft_and_stale_offers_are_dropped() {
    let mut desktop = Desktop::with_commands(&json!([]));
    let attached = desktop.asked("_kage/ui/attach").0.as_number();
    desktop.receive(Frame::Notification {
        method: "_kage/ui/update".to_owned(),
        params: json!({
            "cwd": "/project", "attachId": attached, "generation": 1, "autocomplete": true,
        }),
    });
    let write = |desktop: &mut Desktop, text: &str| {
        desktop.state.draft.set(text.into());
        desktop.settle();
    };
    write(&mut desktop, "fix #1");
    let (first, params) = desktop.asked("_kage/ui/complete");
    assert_eq!(params["text"], "fix #1");
    write(&mut desktop, "fix #12");
    let offer = |value: &str| json!({ "items": [{ "value": value, "label": value }] });
    desktop.receive(Frame::Success {
        id: first,
        result: offer("#1-old"),
    });
    assert!(!desktop.shows("#1-old"), "the draft moved on");
    assert_eq!(desktop.asked("_kage/ui/complete").1["text"], "fix #12");
    desktop.answer("_kage/ui/complete", offer("#123"));
    desktop.click("#123");
    assert_eq!(desktop.draft(), "fix #123");

    let asked = desktop.sent.len();
    write(&mut desktop, "/pl");
    assert!(desktop.sent[asked..].is_empty(), "no source is asked");
}

#[test]
fn an_external_agent_keeps_its_own_restore_command() {
    let mut desktop = Desktop::with_commands(&json!([]));
    desktop.answer(
        "session/list",
        json!({ "sessions": [{
            "sessionId": "ext", "cwd": "/project",
            "_meta": { "kage": { "externalAgent": "claude" } },
        }] }),
    );
    desktop.state.store.borrow_mut().set_active("ext");
    desktop.answer("session/load", json!({}));
    desktop.receive(Frame::Notification {
        method: "session/update".to_owned(),
        params: json!({ "sessionId": "ext", "update": {
            "sessionUpdate": "available_commands_update",
            "availableCommands": [{ "name": "restore", "description": "Theirs" }],
        } }),
    });
    let offered = slash_commands(&desktop.state.store.borrow());
    assert!(offered.iter().any(|command| command.detail == "Theirs"));
    desktop.submit("/restore");
    let prompt = desktop.asked("session/prompt").1;
    assert_eq!(prompt["prompt"][0]["text"], "/restore");
}

#[test]
fn an_external_agent_is_offered_only_the_modes_it_has() {
    let mut desktop = Desktop::with_commands(&json!([]));
    let commands = |desktop: &Desktop| -> Vec<String> {
        let offered = slash_commands(&desktop.state.store.borrow()).into_iter();
        offered.map(|command| command.name).collect()
    };
    desktop.state.store.borrow_mut().show_welcome();
    desktop.state.refresh_all();
    desktop.settle();
    assert!(desktop.shows("swarm") && desktop.shows("plan"));

    desktop
        .state
        .store
        .borrow_mut()
        .set_option("model", "acp:claude");
    desktop.state.refresh_all();
    desktop.settle();
    assert!(!desktop.shows("swarm") && !desktop.shows("plan"));
    assert_eq!(commands(&desktop), ["new"]);
    desktop.click("Review every module for unhandled errors");
    assert_eq!(desktop.draft(), "Review every module for unhandled errors");
    assert!(!desktop.shows("Enable swarm mode?"));

    desktop.answer(
        "session/list",
        json!({ "sessions": [{
            "sessionId": "ext", "cwd": "/project",
            "_meta": { "kage": { "externalAgent": "claude" } },
        }] }),
    );
    desktop.state.store.borrow_mut().set_active("ext");
    desktop.answer(
        "session/load",
        json!({ "configOptions": [{
            "id": "mode", "name": "Mode", "type": "select", "currentValue": "default",
            "options": [
                { "value": "default", "name": "Default" },
                { "value": "plan", "name": "Plan" },
            ],
        }] }),
    );
    assert_eq!(commands(&desktop), ["plan", "new"]);
}

#[test]
fn a_package_command_replaces_a_builtin_only_when_it_overrides_it() {
    let mut desktop = Desktop::with_commands(&json!([
        { "name": "new", "aliases": ["tidy.new"], "description": "Starts a tidy session" },
        { "name": "goal", "description": "Never offered" },
        { "name": "plan", "description": "Plans tidily", "overrides": true },
    ]));
    let offered: Vec<_> = slash_commands(&desktop.state.store.borrow())
        .into_iter()
        .map(|command| command.name)
        .collect();
    assert_eq!(
        offered,
        [
            "swarm", "goal", "new", "restore", "redo", "tidy.new", "plan"
        ]
    );

    desktop.submit("/plan the week");
    assert_eq!(desktop.asked("_kage/ui/command").1["name"], "plan");
    desktop.submit("/tidy.new");
    assert_eq!(desktop.asked("_kage/ui/command").1["name"], "tidy.new");
    assert!(!desktop.state.welcome_open.get());
    desktop.submit("/new");
    assert!(desktop.state.welcome_open.get(), "the built-in ran");
}

#[test]
fn a_restore_that_needs_a_decision_names_the_changed_files() {
    let mut desktop = Desktop::with_commands(&json!([]));
    desktop.submit("/restore");
    assert_eq!(desktop.asked("_kage/session/restore").1["changed"], "ask");
    desktop.answer(
        "_kage/session/restore",
        json!({ "files": [], "changed": ["src/main.rs", "notes.md"] }),
    );
    let notes = desktop.notes();
    assert_eq!(notes[0].0, NoticeTone::Warn);
    assert!(notes[0].1.contains("src/main.rs, notes.md"), "{notes:?}");
    assert!(notes[0].1.contains("/restore overwrite"), "{notes:?}");

    desktop.submit("/restore keep");
    desktop.answer(
        "_kage/session/restore",
        json!({ "files": [], "changed": ["notes.md"] }),
    );
    let kept = "/restore put back nothing, and left notes.md alone".to_owned();
    assert_eq!(desktop.notes(), [(NoticeTone::Info, kept)]);

    desktop.submit("/redo keep");
    let (id, params) = desktop.asked("_kage/session/restore");
    assert_eq!(params["redo"], true);
    assert_eq!(params["changed"], "keep");
    desktop.receive(Frame::Failure {
        id,
        error: RpcError::new(-32602, "there is no restore to take back"),
    });
    assert_eq!(
        desktop.notes(),
        [(
            NoticeTone::Error,
            "The files were not put back: there is no restore to take back".to_owned()
        )]
    );
}

#[test]
fn a_package_command_takes_a_key_by_pressing_it_on_the_keyboard_page() {
    let mut desktop = Desktop::with_commands(&greet());
    desktop.state.settings_section.set(7);
    desktop.state.open_settings();
    desktop.settle();
    let position = Point { x: 700.0, y: 500.0 };
    desktop.app.handle_event(InputEvent::PointerMoved {
        pointer: smudge::core::input::Pointer::MOUSE,
        position,
    });
    let delta = Point { x: 0.0, y: 300.0 };
    desktop.app.handle_event(InputEvent::Wheel { delta });
    desktop.settle();

    desktop.click("/greet, no key");
    desktop.control("b");
    let taken = "Ctrl B is taken: Toggle workbench. Saving replaces it.";
    assert!(desktop.shows(taken));
    desktop.press(Key::Escape);
    assert!(desktop.shows("/greet, no key"), "Esc cancels");
    assert!(desktop.state.settings_open.get());

    desktop.click("/greet, no key");
    desktop.type_text("x");
    desktop.press(Key::Enter);
    assert!(!desktop.shows("/greet, X"), "a letter is typed text");
    desktop.control("b");
    desktop.press(Key::Enter);
    let (_, saved) = desktop.asked("_kage/config/set");
    assert_eq!(saved["path"], json!(["keybindings", "bindings", "<C-b>"]));
    assert_eq!(saved["value"], "greet");
    assert!(desktop.shows("/greet, Ctrl B"));
    assert!(desktop.shows("Toggle workbench, no key"));

    desktop.press(Key::Escape);
    let open = desktop.state.workbench_open.get();
    desktop.control("b");
    let (_, run) = desktop.asked("_kage/ui/command");
    assert_eq!(run["name"], "greet");
    assert_eq!(desktop.state.workbench_open.get(), open);

    let (id, _) = desktop.asked("_kage/config/set");
    desktop.receive(Frame::Failure {
        id,
        error: RpcError::new(-32603, "disk full"),
    });
    desktop.control("b");
    assert_ne!(
        desktop.state.workbench_open.get(),
        open,
        "a key that was not saved goes back"
    );
}

/// What a project asks to be trusted with, under `digest`.
fn asks(item: &str, digest: &str) -> Value {
    json!({ "asks": { "items": [item], "digest": digest } })
}

#[test]
fn a_project_is_trusted_with_what_the_user_reviewed() {
    let mut desktop = Desktop::with_commands(&json!([]));
    let waiting = "This project has settings that kage ignores until you trust it";
    assert!(!desktop.shows(waiting));
    assert_eq!(desktop.asked("_kage/trust").1, json!({ "cwd": "/project" }));
    desktop.answer("_kage/trust", asks("MCP server `a`: run-a", "one"));
    assert!(desktop.shows(waiting));
    assert!(!desktop.shows("MCP server `a`: run-a"));

    desktop.click("Review");
    assert!(desktop.shows("MCP server `a`: run-a"));
    desktop.click("Trust Project");
    assert_eq!(
        desktop.asked("_kage/trust").1,
        json!({ "cwd": "/project", "approve": "one" })
    );
    desktop.answer("_kage/trust", asks("MCP server `b`: run-b", "two"));
    assert!(
        desktop.shows("The project changed while you were reading. This is what it asks for now.")
    );
    assert!(desktop.shows("MCP server `b`: run-b"));
    assert!(!desktop.shows("MCP server `a`: run-a"));

    desktop.click("Trust Project");
    assert_eq!(desktop.asked("_kage/trust").1["approve"], "two");
    desktop.answer("_kage/trust", json!({}));
    assert!(!desktop.shows("MCP server `b`: run-b"), "the review closed");
    assert!(!desktop.shows(waiting));
}

/// The project can change between what the user reads and their press.
#[test]
fn a_project_that_changes_under_the_review_says_so_before_it_is_trusted() {
    let mut desktop = Desktop::with_commands(&json!([]));
    desktop.answer("_kage/trust", asks("MCP server `a`: run-a", "one"));
    desktop.click("Review");
    desktop.sent.clear();
    desktop.receive(Frame::Notification {
        method: "_kage/config/changed".to_owned(),
        params: json!({}),
    });
    let (id, _) = desktop.asked("_kage/trust");
    let result = asks("MCP server `b`: run-b", "two");
    desktop
        .state
        .apply_event(&Event::Frame(Frame::Success { id, result }));
    desktop.click("Trust Project");
    assert_eq!(desktop.asked("_kage/trust").1["approve"], "one");
    assert!(
        desktop.shows("The project changed while you were reading. This is what it asks for now.")
    );
    desktop.click("Trust Project");
    assert_eq!(desktop.asked("_kage/trust").1["approve"], "two");
}

#[test]
fn a_project_put_off_asks_again_only_once_it_changed() {
    let mut desktop = Desktop::with_commands(&json!([]));
    desktop.answer("_kage/trust", asks("MCP server `a`: run-a", "one"));
    desktop.click("Not Now");
    assert!(!desktop.shows("Review"));
    let changed = |desktop: &mut Desktop, digest| {
        desktop.sent.clear();
        desktop.receive(Frame::Notification {
            method: "_kage/config/changed".to_owned(),
            params: json!({}),
        });
        desktop.answer("_kage/trust", asks("MCP server `a`: run-a", digest));
    };
    changed(&mut desktop, "one");
    assert!(!desktop.shows("Review"));
    changed(&mut desktop, "two");
    assert!(desktop.shows("Review"));
}
