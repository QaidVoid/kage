//! The settings pages that write config entries, driven through the
//! mounted shell: providers, external agents and MCP servers.

use std::cell::RefCell;
use std::rc::Rc;

use kage_client::Frame;
use kage_desktop::store::Store;
use kage_desktop::transport::{Event, State};
use kage_desktop::ui::bridge::AppState;
use kage_desktop::ui::overlays::Splash;
use kage_desktop::ui::root_view;
use kage_desktop::ui::theme::theme_for;
use serde_json::{Value, json};
use smudge::core::app::{App, AppConfig, RepaintMode};
use smudge::core::geometry::{Color, Point, Rect, Size};
use smudge::core::input::{InputEvent, Key, KeyEvent, Modifiers, PointerButton};
use smudge::core::semantics::Role;
use smudge::prelude::*;

thread_local! {
    /// The test engine's config, which `_kage/config/set` writes change.
    static CONFIG: RefCell<Value> = RefCell::new(json!({
        "providerKeys": {
            "zai": {"env": "ZAI_API_KEY", "source": "env", "name": "Z.ai"},
            "openai": {"env": "OPENAI_API_KEY", "source": "missing", "name": "OpenAI"},
            "ollama": {"env": "", "source": "unneeded", "name": "Ollama"},
            "moon": {"env": "MOON_KEY", "source": "env", "name": "Moon"},
            "lab": {"env": "", "source": "unneeded", "name": "Lab"},
            "sun": {"env": "SUN_KEY", "source": "missing", "name": "Sun"},
            "kept": {
                "env": "KEPT_KEY",
                "source": "auth",
                "name": "Kept",
                "saved": {"provider": "kept", "login": false}
            },
            "deepseek": {"env": "DEEPSEEK_API_KEY", "source": "env", "name": "DeepSeek"}
        },
        "providers": {"custom": {"kept": {
            "base_url": "https://kept/v1",
            "api_key_env": "KEPT_KEY",
            "models": [{"id": "k1"}]
        }, "sun": {
            "base_url": "https://sun/v1",
            "api_key_env": "SUN_KEY",
            "models": [{"id": "s1"}]
        }, "lab": {
            "base_url": "http://lab:11434/v1",
            "api_key_env": "",
            "models": [{"id": "old", "name": "Old", "context": 50000}]
        }, "moon": {
            "display_name": "Moon",
            "kind": "openai",
            "base_url": "https://moon/v1",
            "api_key_env": "MOON_KEY",
            "tool_use": true,
            "models": [{"id": "m1", "name": "One", "max_output": 8000, "cost": {"input": 1.0, "output": 2.0}}]
        }}},
        "acp": {"agents": {"codex": {"command": "sh", "args": ["-c", "read line; printf ok"]}}},
        "mcp": {"servers": {"web": {
            "command": "npx",
            "args": ["web"],
            "disabled": false,
            "disabled_tools": ["post"],
            "startup_timeout_secs": 60,
            "a_later_setting": {"kept": true}
        }, "resting": {"command": "npx", "disabled": true}}},
        "permissions": {
            "tools": {"grep": {"default": "ask", "allow": [], "deny": ["*secret*"]}},
            "commands": {"echo": "deny"}
        },
        "plugins": {"capabilities": {"notes": ["tools"]}},
        "pluginDir": "/srv/kage/plugins",
        "installedPlugins": [
            {"name": "notes", "enabled": true, "requests": ["tools", "net:notes.example"],
             "problem": "not loaded, because it needs net:notes.example. Run `kage plugin grant notes`"},
            {"name": "web", "enabled": true, "version": "1.0.0", "fromRegistry": true}
        ]
    }));
}

/// Writes `value` at `path` of the test engine's config, or removes it.
fn write_config(path: &[Value], value: Option<Value>) {
    CONFIG.with(|config| {
        let mut config = config.borrow_mut();
        let (last, parents) = path.split_last().expect("a write names a path");
        let mut at = &mut *config;
        for part in parents {
            at = at
                .as_object_mut()
                .expect("a table")
                .entry(part.as_str().expect("a key"))
                .or_insert_with(|| json!({}));
        }
        let table = at.as_object_mut().expect("a table");
        let key = last.as_str().expect("a key").to_owned();
        match value {
            Some(value) => {
                table.insert(key, value);
            }
            None => {
                table.remove(&key);
            }
        }
    });
}

/// Puts the strings `entries` on the list at `path` of the test engine's
/// config, or takes them off it.
fn write_list(path: &[Value], entries: &Value, on: bool) {
    let entries = entries.as_array().expect("an array of entries");
    let keys = path.iter().map(|part| part.as_str().expect("a key"));
    let pointer: String = keys.flat_map(|key| ["/", key]).collect();
    let mut list = CONFIG.with(|config| {
        let now = config.borrow().pointer(&pointer).cloned();
        now.and_then(|now| now.as_array().cloned())
            .unwrap_or_default()
    });
    list.retain(|entry| !entries.contains(entry));
    if on {
        list.extend(entries.iter().cloned());
    }
    write_config(path, Some(Value::from(list)));
}

/// Answers what the engine would: the config snapshot, a directory of
/// one provider, a refused connection test, a registry, and config writes, which
/// land in the snapshot. Returns what it was asked to write, test or
/// remove.
fn answer(store: &mut Store) -> Vec<Value> {
    let mut writes = Vec::new();
    loop {
        let pending = store.take_outgoing();
        if pending.is_empty() {
            return writes;
        }
        for frame in pending {
            let Frame::Request { id, method, params } = frame else {
                continue;
            };
            if method == "_kage/config/test" {
                writes.push(params.clone());
            }
            let result = match method.as_str() {
                "_kage/config/get" => CONFIG.with(|config| config.borrow().clone()),
                "_kage/providers/directory" => json!({"providers": [
                    {"id": "Moon.AI", "name": "Moon AI", "api": "https://moon/v1", "env": ["MOON_KEY"], "models": [
                        {"id": "m1", "name": "One", "context": 128000, "cost": {"input": 1.0, "output": 2.0}},
                        {"id": "m2", "name": "Two"}
                    ]},
                    {"id": "moon", "name": "Moon Again", "api": "https://moon/v2", "models": [
                        {"id": "m9", "name": "Nine"}
                    ]}
                ]}),
                "_kage/config/test"
                    if matches!(params["provider"]["id"].as_str(), Some("lab" | "deepseek")) =>
                {
                    json!({
                    "ok": true,
                    "message": "",
                    "millis": 5,
                    "models": [
                        {"id": "qwen3"},
                        {"id": "llama4", "name": "Llama 4", "context": 128000}
                    ]
                    })
                }
                "_kage/config/test" => {
                    store.absorb(Frame::Failure {
                        id,
                        error: kage_client::RpcError::new(-32603, TEST_FAILURE),
                    });
                    continue;
                }
                "_kage/themes" => json!({"themes": [
                    {"name": "mine", "base": "kimi-dark", "gui": {"accent": "#fe8019"}}
                ]}),
                "_kage/registry/search" => json!({"registry": "https://kura", "packages": [
                    {"name": "faraway", "version": "1.0.0", "capabilities": []},
                    {"name": "web", "version": "2.0.0", "capabilities": []}
                ]}),
                "_kage/registry/install" => {
                    let error = match (params["name"].as_str(), params["force"] == true) {
                        (Some("faraway"), _) => {
                            kage_client::RpcError::new(-32603, "the registry is not reachable")
                        }
                        (_, false) => kage_client::RpcError::new(
                            kage_client::wire::REGISTRY_REPLACES,
                            "web has local changes (init.stav)",
                        ),
                        (_, true) => {
                            writes.push(params);
                            continue;
                        }
                    };
                    store.absorb(Frame::Failure { id, error });
                    continue;
                }
                "_kage/config/set" => {
                    let path = params["path"].as_array().cloned().unwrap_or_default();
                    match params["listed"].as_bool() {
                        Some(on) => write_list(&path, &params["value"], on),
                        None => write_config(
                            &path,
                            Some(params["value"].clone()).filter(|v| !v.is_null()),
                        ),
                    }
                    writes.push(params);
                    CONFIG.with(|config| config.borrow().clone())
                }
                "_kage/auth/set" => {
                    CONFIG.with(|config| {
                        let provider = params["provider"].as_str().expect("a provider");
                        let key = &mut config.borrow_mut()["providerKeys"][provider];
                        let removed = params["key"].is_null();
                        if key["source"] != "env" {
                            key["source"] = json!(if removed { "missing" } else { "auth" });
                        }
                        key["saved"] = json!({"provider": provider, "login": false});
                        if removed {
                            key["saved"].take();
                        }
                    });
                    writes.push(params);
                    json!({})
                }
                "_kage/session/delete" => {
                    writes.push(params);
                    json!({})
                }
                "_kage/plugins/remove" => {
                    CONFIG.with(|config| {
                        let mut config = config.borrow_mut();
                        let installed = config["installedPlugins"].as_array_mut();
                        installed
                            .expect("a list")
                            .retain(|plugin| plugin["name"] != params["name"]);
                    });
                    writes.push(params);
                    json!({})
                }
                _ => continue,
            };
            store.absorb(Frame::Success { id, result });
        }
    }
}

/// Lets the engine say that new sessions start in `mode`.
fn starts_in(store: &mut Store, mode: &str) {
    offer(
        store,
        &json!({"providers": [], "configOptions": [
            {"id": "mode", "name": "Mode", "type": "select", "currentValue": mode, "options": [
                {"value": "ask", "name": "Ask First"},
                {"value": "accept-edits", "name": "Accept Edits"},
                {"value": "plan", "name": "Plan"}
            ]}
        ]}),
    );
}

/// Lets the engine answer with `result` what it has for new sessions.
fn offer(store: &mut Store, result: &Value) {
    answer(store);
    store.absorb(Frame::Notification {
        method: "_kage/models/changed".to_owned(),
        params: json!({}),
    });
    for frame in store.take_outgoing() {
        let Frame::Request { id, method, .. } = frame else {
            continue;
        };
        if method == "_kage/models/list" {
            let result = result.clone();
            store.absorb(Frame::Success { id, result });
        }
    }
}

/// A refusal long enough to wrap, as a missing key reads.
const TEST_FAILURE: &str =
    "no key: ZAI_CODING_API_KEY is not set and no key is saved for zai-coding-plan";

/// Opens the settings on Model Providers.
fn mount() -> (App, Rc<AppState>) {
    mount_at(2)
}

/// Opens the settings on page `section`, counted from the top.
fn mount_at(section: usize) -> (App, Rc<AppState>) {
    TextSystem::bundled_only().install();
    let mut store = Store::new("/w", false);
    store.set_connect(State::Connected);
    store.handshake(false);
    store.take_outgoing();
    store.absorb(Frame::Success {
        id: kage_client::RequestId::Number(1),
        result: json!({"protocolVersion": 1, "agentCapabilities": {}, "agentInfo": {"name": "kage", "version": "0.1.0"}}),
    });
    store.take_outgoing();
    let state = Rc::new(AppState::new(store));
    state.refresh();
    state.splash.set(Splash::Gone);
    let mounted = Rc::clone(&state);
    let mut app = App::new(
        AppConfig {
            viewport: Size::new(1400.0, 1000.0),
            scale: 1.0,
            clear_color: Color::WHITE.into(),
            repaint: RepaintMode::Damage,
        },
        move || root_view(&mounted),
    );
    theme_for(true).install(&mut app);
    state.settings_open.set(true);
    state.settings_section.set(section);
    state.open_settings();
    sync(&mut app, &state);
    (app, state)
}

/// Refuses the config write that was just made.
fn refuse_write(app: &mut App, state: &AppState) {
    let asked = state.store.borrow_mut().take_outgoing();
    let [Frame::Request { id, method, .. }] = &asked[..] else {
        panic!("one write went out: {asked:?}");
    };
    assert_eq!(method, "_kage/config/set");
    state.store.borrow_mut().absorb(Frame::Failure {
        id: id.clone(),
        error: kage_client::RpcError::new(-32603, "the file is read-only"),
    });
    sync(app, state);
}

/// Lets the engine answer, then settles the frames that follow.
fn sync(app: &mut App, state: &AppState) -> Vec<Value> {
    let writes = answer(&mut state.store.borrow_mut());
    state.refresh_all();
    for _ in 0..4 {
        app.frame();
    }
    writes
}

fn find(app: &App, text: &str) -> Option<Rect> {
    app.semantics_nodes()
        .into_iter()
        .filter(|node| node.label.as_deref() == Some(text) || node.value.as_deref() == Some(text))
        .map(|node| node.bounds)
        .max_by_key(|bounds| (bounds.width() * bounds.height()) as i64)
}

fn click(app: &mut App, state: &AppState, text: &str) -> Vec<Value> {
    let rect = find(app, text).unwrap_or_else(|| panic!("missing {text:?}"));
    click_at(app, state, rect)
}

/// Clicks the middle of `rect`. Returns what that asked the engine.
fn click_at(app: &mut App, state: &AppState, rect: Rect) -> Vec<Value> {
    press_at(app, rect);
    sync(app, state)
}

/// Clicks the middle of `rect` and leaves what that asked unanswered.
fn press_at(app: &mut App, rect: Rect) {
    let position = Point {
        x: (rect.x0 + rect.x1) / 2.0,
        y: (rect.y0 + rect.y1) / 2.0,
    };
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

/// Presses `key` with `modifiers` and lets it go.
fn press(app: &mut App, key: Key, modifiers: Modifiers) {
    for pressed in [true, false] {
        app.handle_event(InputEvent::Key(KeyEvent {
            key: key.clone(),
            pressed,
            repeat: false,
            modifiers,
            text: None,
        }));
    }
}

/// Types `text` into the focused field.
fn type_text(app: &mut App, text: &str) {
    for character in text.chars() {
        press(
            app,
            Key::Character(character.to_string()),
            Modifiers::default(),
        );
    }
}

/// Clicks the field showing `value`, selects its text and types `text`
/// over it.
fn type_over(app: &mut App, state: &AppState, value: &str, text: &str) {
    click(app, state, value);
    let command = Modifiers {
        control: !cfg!(target_os = "macos"),
        meta: cfg!(target_os = "macos"),
        ..Modifiers::default()
    };
    press(app, Key::Character("a".to_owned()), command);
    type_text(app, text);
    sync(app, state);
}

#[test]
fn only_a_provider_with_its_key_is_listed_and_the_rest_are_offered() {
    let (mut app, state) = mount();
    assert!(find(&app, "Z.ai").is_some());
    assert!(find(&app, "OpenAI").is_none(), "no key, so not set up");
    assert!(find(&app, "Ollama").is_none(), "never configured");

    click(&mut app, &state, "Add provider");
    assert!(find(&app, "OpenAI").is_some());
    assert!(find(&app, "Ollama").is_some());
    assert!(find(&app, "Z.ai").is_none(), "already set up");
    for offered in [
        "From models.dev",
        "api.json",
        "Local server (Ollama)",
        "Custom",
        "ACP agent",
    ] {
        assert!(find(&app, offered).is_some(), "{offered} is offered");
    }
}

#[test]
fn importing_from_a_directory_saves_the_picked_models_with_their_prices() {
    let (mut app, state) = mount();
    click(&mut app, &state, "Add provider");
    click(&mut app, &state, "From models.dev");
    click(&mut app, &state, "Moon AI");
    click(&mut app, &state, "Two");
    click(&mut app, &state, "Import");
    let writes = click(&mut app, &state, "Save");

    let write = writes
        .iter()
        .find(|write| write["path"] == json!(["providers", "custom", "moon-ai"]))
        .unwrap_or_else(|| panic!("the import is saved: {writes:?}"));
    let entry = &write["value"];
    assert_eq!(entry["display_name"], "Moon AI");
    assert_eq!(entry["base_url"], "https://moon/v1");
    assert_eq!(entry["api_key_env"], "MOON_KEY");
    assert_eq!(
        entry["models"],
        json!([{"id": "m1", "name": "One", "context": 128000, "cost": {"input": 1.0, "output": 2.0}}])
    );
}

#[test]
fn a_failed_connection_test_says_why_below_the_form_without_covering_its_buttons() {
    let (mut app, state) = mount();
    click(&mut app, &state, "Z.ai");
    click(&mut app, &state, "Test connection");

    let failure = format!("Failed: {TEST_FAILURE}");
    let said = find(&app, &failure).expect("the refusal is shown, not a test left running");
    for button in ["Test connection", "Save"] {
        let button = find(&app, button).expect("the form keeps its buttons");
        assert!(
            said.y1 <= button.y0 || said.y0 >= button.y1,
            "the reason {said:?} overlaps {button:?}"
        );
    }
    assert!(
        said.y1 - said.y0 < 20.0,
        "the reason reads across the form, not wrapped down a narrow column: {said:?}"
    );
}

#[test]
fn saving_a_provider_keeps_what_its_form_does_not_show() {
    let (mut app, state) = mount();
    click(&mut app, &state, "Moon");
    let writes = click(&mut app, &state, "Save");

    let write = writes
        .iter()
        .find(|write| write["path"] == json!(["providers", "custom", "moon"]))
        .unwrap_or_else(|| panic!("the provider is saved: {writes:?}"));
    let entry = &write["value"];
    assert_eq!(entry["display_name"], "Moon");
    assert_eq!(
        entry["models"],
        json!([{"id": "m1", "name": "One", "max_output": 8000, "cost": {"input": 1.0, "output": 2.0}}])
    );
    assert!(
        entry.get("tool_use").is_none(),
        "a default the snapshot names is not pinned in the file: {entry}"
    );
}

#[test]
fn a_new_acp_agent_needs_a_name_and_lists_once_saved() {
    let (mut app, state) = mount();
    click(&mut app, &state, "Add provider");
    click(&mut app, &state, "ACP agent");
    let writes = click(&mut app, &state, "Save");
    assert!(writes.is_empty(), "nothing is saved without a name");
    assert!(
        find(
            &app,
            "Name the agent with letters, digits, dashes or underscores."
        )
        .is_some(),
        "the form says why"
    );

    click(&mut app, &state, "Claude Code");
    let writes = click(&mut app, &state, "Save");
    let write = writes
        .iter()
        .find(|write| write["path"] == json!(["acp", "agents", "claude"]))
        .unwrap_or_else(|| panic!("the agent is saved: {writes:?}"));
    assert_eq!(write["value"]["command"], "npx");
    assert_eq!(
        write["value"]["args"],
        json!(["-y", "@agentclientprotocol/claude-agent-acp"])
    );
    sync(&mut app, &state);
    assert!(find(&app, "New ACP agent").is_none(), "the form closed");
    assert!(
        find(&app, "acp:claude").is_some(),
        "the list shows the agent"
    );
}

#[test]
fn an_import_under_a_name_already_taken_is_refused() {
    let (mut app, state) = mount();
    click(&mut app, &state, "Add provider");
    click(&mut app, &state, "From models.dev");
    click(&mut app, &state, "Moon Again");
    click(&mut app, &state, "Import");
    let writes = click(&mut app, &state, "Save");
    assert!(
        writes.is_empty(),
        "the saved moon is not merged over: {writes:?}"
    );
    assert!(
        find(
            &app,
            "A provider named moon already exists. Pick another name, or edit that one."
        )
        .is_some()
    );
}

#[test]
fn a_keyless_provider_stays_keyless_and_takes_the_models_its_test_found() {
    let (mut app, state) = mount();
    click(&mut app, &state, "lab");
    click(&mut app, &state, "Test connection");
    click(&mut app, &state, "Add the 2 models it serves");
    let writes = click(&mut app, &state, "Save");

    let write = writes
        .iter()
        .find(|write| write["path"] == json!(["providers", "custom", "lab"]))
        .unwrap_or_else(|| panic!("the provider is saved: {writes:?}"));
    assert_eq!(write["value"]["api_key_env"], "", "still needs no key");
    assert_eq!(
        write["value"]["models"],
        json!([
            {"id": "old", "name": "Old", "context": 50000},
            {"id": "qwen3"},
            {"id": "llama4", "name": "Llama 4", "context": 128000}
        ]),
        "what was typed stays"
    );
}

#[test]
fn a_new_save_attempt_says_only_its_own_reason() {
    let (mut app, state) = mount();
    click(&mut app, &state, "Add provider");
    click(&mut app, &state, "From models.dev");
    click(&mut app, &state, "Moon Again");
    click(&mut app, &state, "Import");
    let taken = "A provider named moon already exists. Pick another name, or edit that one.";
    click(&mut app, &state, "Save");
    assert!(find(&app, taken).is_some());

    type_over(&mut app, &state, "moon", "Moon 2");
    let writes = click(&mut app, &state, "Save");
    assert!(writes.is_empty(), "a bad name is not saved: {writes:?}");
    assert!(
        find(
            &app,
            "Name the provider with lowercase letters, digits or dashes."
        )
        .is_some(),
        "the new reason shows"
    );
    assert!(find(&app, taken).is_none(), "the old reason is gone");
}

#[test]
fn a_provider_keeps_its_key_variable_while_the_variable_is_unset() {
    let (mut app, state) = mount();
    click(&mut app, &state, "sun");
    let writes = click(&mut app, &state, "Save");

    let write = writes
        .iter()
        .find(|write| write["path"] == json!(["providers", "custom", "sun"]))
        .unwrap_or_else(|| panic!("the provider is saved: {writes:?}"));
    assert_eq!(write["value"]["api_key_env"], "SUN_KEY");
}

#[test]
fn a_provider_set_up_by_pasting_needs_the_key_pasted() {
    let (mut app, state) = mount();
    click(&mut app, &state, "Add provider");
    click(&mut app, &state, "OpenAI");
    let writes = click(&mut app, &state, "Save");
    assert!(
        writes.is_empty(),
        "nothing is saved without a key: {writes:?}"
    );
    assert!(find(&app, "Paste the API key, or pick another key source.").is_some());
}

#[test]
fn an_acp_agent_keeps_an_argument_with_spaces() {
    let (mut app, state) = mount();
    click(&mut app, &state, "acp:codex");
    let writes = click(&mut app, &state, "Save");

    let write = writes
        .iter()
        .find(|write| write["path"] == json!(["acp", "agents", "codex"]))
        .unwrap_or_else(|| panic!("the agent is saved: {writes:?}"));
    assert_eq!(
        write["value"]["args"],
        json!(["-c", "read line; printf ok"])
    );
}

#[test]
fn saving_a_form_keeps_arguments_that_lines_cannot_show() {
    let args = json!(["-c", "import x\nrun()", "", " a "]);
    let saved = json!({"command": "python", "args": args});
    for path in [["mcp", "servers", "local"], ["acp", "agents", "codex"]] {
        write_config(&path.map(Value::from), Some(saved.clone()));
    }
    let (mut app, state) = mount_at(3);
    click(&mut app, &state, "local");
    type_over(&mut app, &state, "python", "python3");
    let writes = click(&mut app, &state, "Save");
    assert_eq!(
        written(&writes, &json!(["mcp", "servers", "local"])),
        &json!({"command": "python3", "args": args})
    );

    state.settings_section.set(2);
    sync(&mut app, &state);
    click(&mut app, &state, "acp:codex");
    let writes = click(&mut app, &state, "Save");
    let saved = written(&writes, &json!(["acp", "agents", "codex"]));
    assert_eq!(saved["args"], args);
}

#[test]
fn a_provider_changed_elsewhere_shows_its_new_address_and_models() {
    let (mut app, state) = mount();
    let ready = |app: &App| (1..20).find(|n| find(app, &format!("Ready \u{b7} {n}")).is_some());
    let before = ready(&app).expect("some are ready");
    let path = json!(["providers", "custom", "mine"]);
    let path = path.as_array().expect("a path");
    for (url, models, shown) in [
        (
            "http://one/v1",
            json!([{"id": "a"}]),
            "http://one/v1 \u{b7} 1 model",
        ),
        (
            "http://two/v1",
            json!([{"id": "a"}, {"id": "b"}]),
            "http://two/v1 \u{b7} 2 models",
        ),
    ] {
        let provider = json!({"kind": "openai", "base_url": url, "models": models});
        write_config(path, Some(provider));
        state.store.borrow_mut().absorb(Frame::Notification {
            method: "_kage/config/changed".to_owned(),
            params: json!({}),
        });
        sync(&mut app, &state);
        assert!(find(&app, shown).is_some(), "{shown}");
        assert_eq!(ready(&app), Some(before + 1));
    }
}

#[test]
fn an_agent_changed_elsewhere_opens_with_its_new_command() {
    let (mut app, state) = mount();
    let path = json!(["acp", "agents", "codex", "command"]);
    write_config(path.as_array().expect("a path"), Some(json!("bash")));
    state.store.borrow_mut().absorb(Frame::Notification {
        method: "_kage/config/changed".to_owned(),
        params: json!({}),
    });
    sync(&mut app, &state);
    assert!(find(&app, "bash -c read line; printf ok").is_some());
    click(&mut app, &state, "acp:codex");
    let writes = click(&mut app, &state, "Save");
    let saved = written(&writes, &json!(["acp", "agents", "codex"]));
    assert_eq!(saved["command"], "bash");
}

#[test]
fn a_login_is_signed_out_and_a_shared_key_is_not_removed() {
    write_config(
        &["providerKeys", "openai"].map(Value::from),
        Some(json!({
            "env": "OPENAI_API_KEY",
            "source": "auth",
            "name": "OpenAI",
            "saved": {"provider": "openai", "login": true}
        })),
    );
    write_config(
        &["providerKeys", "plan"].map(Value::from),
        Some(json!({
            "env": "PLAN_KEY",
            "source": "auth",
            "name": "Plan",
            "saved": {"provider": "kept", "login": false}
        })),
    );
    let (mut app, state) = mount();
    click(&mut app, &state, "Plan");
    assert!(
        find(
            &app,
            "kage uses the key saved for Kept until one is saved here."
        )
        .is_some()
    );
    for button in ["Remove saved key", "Sign out", "Delete"] {
        assert!(find(&app, button).is_none(), "{button} would do nothing");
    }
    click(&mut app, &state, "Back");

    click(&mut app, &state, "OpenAI");
    assert!(find(&app, "Remove saved key").is_none());
    assert!(find(&app, "Delete").is_none(), "it would end the login");
    assert!(click(&mut app, &state, "Sign out").is_empty());
    let writes = click(&mut app, &state, "Forget login");
    assert_eq!(writes, [json!({"provider": "openai", "key": null})]);
}

#[test]
fn a_typed_key_that_a_variable_beats_says_so_before_and_after_saving() {
    let (mut app, state) = mount();
    click(&mut app, &state, "Z.ai");
    click(&mut app, &state, "Typed Key");
    let before = "ZAI_API_KEY is set where kage runs. kage uses that, and not a key saved here.";
    assert!(find(&app, before).is_some());
    click(&mut app, &state, "Paste the key");
    type_text(&mut app, "sk-typed");
    sync(&mut app, &state);
    let writes = click(&mut app, &state, "Save");
    assert!(writes.contains(&json!({"provider": "zai", "key": "sk-typed"})));
    let after = "The key is saved, but kage uses ZAI_API_KEY, which is set where kage runs.";
    assert!(find(&app, after).is_some(), "the form stays open");
}

#[test]
fn a_provider_keeps_its_key_when_it_cannot_be_deleted() {
    let (mut app, state) = mount();
    click(&mut app, &state, "kept");
    assert!(
        click(&mut app, &state, "Delete").is_empty(),
        "it asks first"
    );
    let delete = find(&app, "Delete Provider").expect("the button");
    press_at(&mut app, delete);
    refuse_write(&mut app, &state);
    assert!(find(&app, "Not saved: the file is read-only").is_some());
    let source = CONFIG.with(|config| config.borrow()["providerKeys"]["kept"]["source"].clone());
    assert_eq!(source, "auth");
}

#[test]
fn a_save_that_fails_after_its_form_closed_is_still_reported() {
    let (mut app, state) = mount();
    click(&mut app, &state, "kept");
    let save = find(&app, "Save").expect("the button");
    press_at(&mut app, save);
    let back = find(&app, "Back").expect("the button");
    press_at(&mut app, back);
    app.frame();
    refuse_write(&mut app, &state);
    let notes = state.store.borrow_mut().take_notes();
    let said = "The settings were not saved: the file is read-only";
    assert!(notes.iter().any(|note| note.text == said), "{notes:?}");
}

#[test]
fn a_new_acp_agent_under_a_name_already_taken_is_refused() {
    let (mut app, state) = mount();
    click(&mut app, &state, "Add provider");
    click(&mut app, &state, "ACP agent");
    click(&mut app, &state, "Codex");
    let writes = click(&mut app, &state, "Save");
    assert!(
        writes.is_empty(),
        "the saved codex is not overwritten: {writes:?}"
    );
    assert!(
        find(
            &app,
            "An agent named codex already exists. Pick another name, or edit that one."
        )
        .is_some()
    );
}

#[test]
fn a_registered_provider_is_not_offered_the_models_its_test_found() {
    let (mut app, state) = mount();
    click(&mut app, &state, "DeepSeek");
    click(&mut app, &state, "Test connection");
    assert!(
        find(&app, "Connected: 2 models").is_some(),
        "the test passed"
    );
    assert!(find(&app, "Add the 2 models it serves").is_none());
}

/// The value the one write to `path` in `writes` carries.
fn written<'a>(writes: &'a [Value], path: &Value) -> &'a Value {
    &writes
        .iter()
        .find(|write| write["path"] == *path)
        .unwrap_or_else(|| panic!("{path} is written: {writes:?}"))["value"]
}

#[test]
fn saving_an_mcp_server_keeps_what_its_form_does_not_show() {
    let (mut app, state) = mount_at(3);
    click(&mut app, &state, "web");
    let writes = click(&mut app, &state, "Save");
    assert_eq!(
        written(&writes, &json!(["mcp", "servers", "web"])),
        &json!({
            "command": "npx",
            "args": ["web"],
            "disabled_tools": ["post"],
            "startup_timeout_secs": 60,
            "a_later_setting": {"kept": true}
        })
    );

    click(&mut app, &state, "web");
    click(&mut app, &state, "HTTP");
    type_over(&mut app, &state, "https://", "https://web/mcp");
    let writes = click(&mut app, &state, "Save");
    assert_eq!(
        written(&writes, &json!(["mcp", "servers", "web"])),
        &json!({
            "url": "https://web/mcp",
            "disabled_tools": ["post"],
            "startup_timeout_secs": 60,
            "a_later_setting": {"kept": true}
        }),
        "another transport takes only its own fields"
    );
}

#[test]
fn a_server_form_edits_the_users_own_entry_and_not_the_projects() {
    let own = json!({"command": "npx", "args": ["mine"], "disabled": false});
    for (path, value) in [
        (
            json!(["projectServers"]),
            json!({"local": {"own": own, "changes": ["args", "env"]}, "docs": {}}),
        ),
        (
            json!(["mcp", "servers", "local"]),
            json!({"command": "npx", "args": ["theirs"], "env": {"TOKEN": "<redacted>"}, "disabled": false}),
        ),
        (
            json!(["mcp", "servers", "docs"]),
            json!({"url": "https://docs", "disabled": false}),
        ),
    ] {
        write_config(path.as_array().expect("a path"), Some(value));
    }
    let (mut app, state) = mount_at(3);
    click(&mut app, &state, "local");
    let note = "The project of this session changes this server: Args, Env. This form shows \
                and saves your own settings.";
    assert!(find(&app, note).is_some());
    type_over(&mut app, &state, "npx", "bunx");
    let writes = click(&mut app, &state, "Save");
    assert_eq!(
        written(&writes, &json!(["mcp", "servers", "local"])),
        &json!({"command": "bunx", "args": ["mine"]})
    );

    click(&mut app, &state, "docs");
    assert!(find(&app, "https://docs").is_none(), "it is the project's");
    assert!(
        find(&app, "Delete").is_none(),
        "there is nothing of the user's"
    );
}

#[test]
fn closing_the_field_of_a_pattern_keeps_the_rule() {
    let (mut app, state) = mount_at(4);
    let open = "Add a pattern to Deny of grep";
    click(&mut app, &state, open);
    let writes = click(&mut app, &state, "Close the field");
    assert!(writes.is_empty(), "{writes:?}");

    click(&mut app, &state, open);
    type_text(&mut app, "x");
    press(&mut app, Key::Escape, Modifiers::default());
    assert!(sync(&mut app, &state).is_empty());
    assert!(
        find(&app, open).is_some(),
        "Escape closes the field, not the settings"
    );

    click(&mut app, &state, open);
    type_text(&mut app, "*.key");
    press(&mut app, Key::Enter, Modifiers::default());
    let writes = sync(&mut app, &state);
    let deny = json!(["permissions", "tools", "grep", "deny"]);
    assert_eq!(
        writes,
        [json!({"path": deny, "value": ["*.key"], "listed": true})],
        "only the new pattern goes out"
    );
    assert!(find(&app, "*secret*").is_some());
}

#[test]
fn adding_a_rule_that_exists_keeps_it_and_says_so() {
    for (add, rule) in [("Add rule", "grep"), ("Add command", "echo")] {
        let (mut app, state) = mount_at(4);
        click(&mut app, &state, add);
        type_text(&mut app, rule);
        press(&mut app, Key::Enter, Modifiers::default());
        let writes = sync(&mut app, &state);
        assert!(writes.is_empty(), "{writes:?}");
        let said = format!("There is a rule for {rule} already. Change it in the list.");
        assert!(find(&app, &said).is_some(), "{add}");
    }
}

/// Over a rule of the project only a denial of the user counts, so nothing
/// else is offered.
#[test]
fn a_rule_of_the_project_says_so_and_can_only_be_denied() {
    let (mut app, state) = mount_at(4);
    assert!(find(&app, "Remove the rule for echo").is_some());
    CONFIG.with(|config| {
        config.borrow_mut()["projectRules"] = json!({"commands": ["echo"], "tools": ["grep"]});
        config.borrow_mut()["permissions"]["commands"]["echo"] = json!("allow");
    });
    state.store.borrow_mut().ask_config();
    sync(&mut app, &state);
    assert!(find(&app, "Set by the project of this session").is_some());
    for rule in ["echo", "grep"] {
        assert!(find(&app, &format!("Remove the rule for {rule}")).is_none());
    }
    let asks = app.semantics_nodes();
    let asks = asks.iter().filter(|it| it.label.as_deref() == Some("Ask"));
    assert_eq!(asks.count(), 1, "only the chip of grep, which asks now");
    let writes = click(&mut app, &state, "Deny");
    let path = json!(["permissions", "commands", "echo"]);
    assert_eq!(writes, [json!({"path": path, "value": "deny"})]);
}

#[test]
fn the_plugins_page_names_the_folder_of_the_host() {
    let (app, _) = mount_at(5);
    assert!(find(&app, "/srv/kage/plugins").is_some());
}

#[test]
fn removing_a_plugin_asks_first_and_takes_its_row_away() {
    let (mut app, state) = mount_at(5);
    click(&mut app, &state, "notes");
    let writes = click(&mut app, &state, "Remove plugin");
    assert!(writes.is_empty(), "nothing is deleted yet: {writes:?}");
    click(&mut app, &state, "Cancel");
    assert!(find(&app, "Delete folder").is_none());

    click(&mut app, &state, "Remove plugin");
    let writes = click(&mut app, &state, "Delete folder");
    assert_eq!(writes, [json!({"name": "notes"})]);
    assert!(find(&app, "notes").is_none(), "the row is gone");
    assert!(find(&app, "web").is_some(), "the other plugin stays");
}

#[test]
fn an_mcp_server_keeps_its_name_and_a_taken_one_is_refused() {
    let (mut app, state) = mount_at(3);
    click(&mut app, &state, "Add server");
    type_over(&mut app, &state, "server-name", "web");
    type_over(&mut app, &state, "command", "other");
    let writes = click(&mut app, &state, "Save");
    assert!(writes.is_empty(), "web is not overwritten: {writes:?}");
    let taken = "A server named web already exists. Pick another name, or edit that one.";
    assert!(find(&app, taken).is_some());

    click(&mut app, &state, "Back");
    click(&mut app, &state, "web");
    assert!(
        find(&app, "server-name").is_none(),
        "a saved server has no field for its name"
    );
    assert!(
        click(&mut app, &state, "Delete").is_empty(),
        "it asks first"
    );
    let writes = click(&mut app, &state, "Delete Server");
    assert_eq!(
        writes,
        [json!({"path": ["mcp", "servers", "web"], "value": null})]
    );
}

#[test]
fn an_mcp_server_that_cannot_start_is_not_saved_and_says_why() {
    let (mut app, state) = mount_at(3);
    click(&mut app, &state, "Add server");
    let no_name = "Name the server with letters, digits, dashes or underscores.";
    for (field, text, said) in [
        ("", "", no_name),
        (
            "server-name",
            "new",
            "Set the command that starts the server.",
        ),
        (
            "KEY=value",
            "TOKEN",
            "Write each variable as KEY=value, not as TOKEN.",
        ),
        (
            "https://",
            "nonsense",
            "The address must start with http:// or https://.",
        ),
    ] {
        match field {
            "KEY=value" => type_over(&mut app, &state, "command", "npx"),
            "https://" => {
                click(&mut app, &state, "HTTP");
            }
            _ => {}
        }
        if !field.is_empty() {
            type_over(&mut app, &state, field, text);
            assert!(find(&app, no_name).is_none(), "an edit clears the reason");
        }
        let writes = click(&mut app, &state, "Save");
        assert!(writes.is_empty(), "{writes:?}");
        assert!(find(&app, said).is_some(), "missing {said:?}");
    }
}

#[test]
fn a_key_is_used_only_while_it_is_the_picked_source() {
    let (mut app, state) = mount();
    click(&mut app, &state, "sun");
    click(&mut app, &state, "Typed Key");
    type_over(&mut app, &state, "Paste the key", "secret");
    click(&mut app, &state, "No Key");
    let tested = click(&mut app, &state, "Test connection");
    assert_eq!(
        tested[0]["provider"]["apiKeyEnv"], "",
        "no key is asked for"
    );
    assert!(tested[0]["provider"].get("apiKey").is_none(), "{tested:?}");
    let writes = click(&mut app, &state, "Save");
    assert_eq!(writes.len(), 1, "the typed key is not saved: {writes:?}");
    assert_eq!(writes[0]["value"]["api_key_env"], "");
}

#[test]
fn a_saved_key_shows_and_can_be_removed() {
    let (mut app, state) = mount();
    click(&mut app, &state, "kept");
    let saved = "A key is saved. Paste another to replace it.";
    assert!(find(&app, saved).is_some());
    let writes = click(&mut app, &state, "Save");
    assert_eq!(writes.len(), 1);
    assert_eq!(
        writes[0]["value"]["api_key_env"], "KEPT_KEY",
        "the variable the form does not show stays"
    );

    click(&mut app, &state, "kept");
    click(&mut app, &state, "Remove saved key");
    let writes = click(&mut app, &state, "Remove key");
    assert_eq!(writes, [json!({"provider": "kept", "key": null})]);
    assert!(find(&app, saved).is_none());
    assert!(find(&app, "Remove saved key").is_none());
}

#[test]
fn a_provider_form_says_what_it_cannot_save_until_it_is_corrected() {
    let (mut app, state) = mount();
    click(&mut app, &state, "lab");
    type_over(&mut app, &state, "old | Old | 50000", "old");
    for (value, text, said) in [
        (
            "old",
            "old | Old | 50k",
            "Write the context of old as a number of tokens.",
        ),
        (
            "old | Old | 50k",
            " ",
            "Add at least one model. Test connection finds the ones it serves.",
        ),
    ] {
        type_over(&mut app, &state, value, text);
        let writes = click(&mut app, &state, "Save");
        assert!(writes.is_empty(), "{writes:?}");
        assert!(find(&app, said).is_some(), "missing {said:?}");
    }
    type_over(&mut app, &state, "Name: value", "X-Team");
    assert!(
        find(
            &app,
            "Add at least one model. Test connection finds the ones it serves."
        )
        .is_none(),
        "an edit clears the reason"
    );
    type_over(&mut app, &state, " ", "old");
    click(&mut app, &state, "Save");
    assert!(
        find(&app, "Write each header as Name: value, not as X-Team.").is_some(),
        "the line is not dropped"
    );
}

#[test]
fn a_plugin_that_does_not_load_shows_what_it_asks_for() {
    let (mut app, state) = mount_at(5);
    assert!(find(&app, "1 of 2 installed plugins load.").is_some());
    assert!(
        find(&app, "Not loaded. It needs net:notes.example").is_some(),
        "the switch is on, but it has no grant"
    );
    click(&mut app, &state, "notes");
    assert!(
        find(&app, "fs_write").is_none(),
        "what it never asks for is not offered"
    );
    let writes = click(&mut app, &state, "net:notes.example");
    assert_eq!(
        writes,
        [json!({
            "path": ["plugins", "capabilities", "notes"],
            "value": ["net:notes.example"],
            "listed": true
        })]
    );
}

#[test]
fn the_switch_of_a_plugin_goes_back_when_the_change_is_refused() {
    let (mut app, state) = mount_at(5);
    let loads = |app: &App| {
        let mut nodes = app.semantics_nodes().into_iter();
        let switch = nodes.find(|node| node.label.as_deref() == Some("Load notes"));
        switch.expect("the switch of the plugin")
    };
    let was = loads(&app).checked;
    let switch = loads(&app).bounds;
    click_at(&mut app, &state, switch);
    assert_ne!(loads(&app).checked, was);
    refuse_write(&mut app, &state);
    assert_eq!(loads(&app).checked, was);
}

#[test]
fn the_registry_can_be_read_again_after_the_connection_was_lost() {
    let (mut app, state) = mount_at(5);
    sync(&mut app, &state);
    let refresh = find(&app, "Refresh").expect("the button");
    press_at(&mut app, refresh);
    let _ = state.store.borrow_mut().take_outgoing();
    state.store.borrow_mut().set_connect(State::Closed);
    sync(&mut app, &state);
    let lost = "The registry cannot be read: The connection was lost";
    assert!(find(&app, lost).is_some());

    state.store.borrow_mut().set_connect(State::Connected);
    click(&mut app, &state, "Refresh");
    sync(&mut app, &state);
    assert!(find(&app, lost).is_none());
    assert!(find(&app, "faraway").is_some());
}

#[test]
fn a_failed_install_offers_to_replace_only_what_is_in_the_way() {
    let (mut app, state) = mount_at(5);
    sync(&mut app, &state);
    click(&mut app, &state, "faraway");
    click(&mut app, &state, "Install 1.0.0");
    assert!(
        find(
            &app,
            "faraway was not installed: the registry is not reachable"
        )
        .is_some()
    );
    assert!(find(&app, "Replace").is_none(), "replacing would not help");

    click(&mut app, &state, "faraway");
    let listed = app
        .semantics_nodes()
        .into_iter()
        .rfind(|node| node.label.as_deref() == Some("web"))
        .expect("the package of the registry");
    click_at(&mut app, &state, listed.bounds);
    click(&mut app, &state, "Update to 2.0.0");
    let writes = click(&mut app, &state, "Replace");
    assert_eq!(writes.len(), 1);
    assert_eq!(writes[0]["force"], true);
}

#[test]
fn a_disabled_mcp_server_is_shown_as_disabled() {
    let (app, _state) = mount_at(3);
    assert!(find(&app, "resting").is_some());
    assert!(find(&app, "Disabled").is_some());
}

#[test]
fn the_connection_page_follows_the_connection() {
    let (mut app, state) = mount_at(6);
    state.apply_event(&Event::State(State::Connected));
    sync(&mut app, &state);
    assert!(find(&app, "Connected").is_some());
    state.apply_event(&Event::State(State::Reconnecting {
        attempt: 2,
        delay: std::time::Duration::from_secs(4),
    }));
    sync(&mut app, &state);
    assert!(find(&app, "Connected").is_none());
    assert!(find(&app, "Reconnecting").is_some());
}

#[test]
fn the_general_page_follows_a_preference_changed_elsewhere() {
    let (mut app, state) = mount_at(0);
    let on = |app: &App| {
        let nodes = app.semantics_nodes().into_iter();
        let mut named = nodes.filter(|node| node.label.as_deref() == Some("Vim mode"));
        named.find_map(|node| node.checked)
    };
    let before = on(&app);
    assert!(before.is_some());
    let vim = state.store.borrow().prefs().vim;
    state
        .store
        .borrow_mut()
        .update_prefs(|prefs| prefs.vim = !vim);
    sync(&mut app, &state);
    app.frame();
    assert_ne!(on(&app), before);
    assert_eq!(state.store.borrow().prefs().vim, !vim);
}

#[test]
fn the_keyboard_page_follows_the_preferences() {
    let (mut app, state) = mount_at(7);
    assert!(find(&app, "Steer a running turn").is_some());
    assert!(find(&app, "Vim mode (on)").is_none());
    state.store.borrow_mut().update_prefs(|prefs| {
        prefs.enter_sends = false;
        prefs.vim = true;
    });
    sync(&mut app, &state);
    assert!(find(&app, "Steer a running turn").is_none());
    assert!(find(&app, "Vim mode (on)").is_some());
}

#[test]
fn a_choice_of_the_settings_is_picked_with_the_keyboard() {
    let (mut app, state) = mount_at(0);
    let field = "System on a dark desktop";
    let lists = |app: &App| {
        app.semantics_nodes()
            .iter()
            .filter(|node| node.role == Role::ListBox)
            .count()
    };
    for _ in 0..40 {
        let focused = app
            .semantics_nodes()
            .into_iter()
            .any(|node| node.focused && node.label.as_deref() == Some(field));
        if focused {
            break;
        }
        press(&mut app, Key::Tab, Modifiers::default());
        app.frame();
    }
    press(&mut app, Key::Enter, Modifiers::default());
    sync(&mut app, &state);
    assert_eq!(lists(&app), 1, "Enter opens the list");
    press(&mut app, Key::Escape, Modifiers::default());
    sync(&mut app, &state);
    assert_eq!(lists(&app), 0, "Escape closes it");
    assert!(state.settings_open.get(), "and leaves the settings open");

    press(&mut app, Key::Enter, Modifiers::default());
    sync(&mut app, &state);
    press(&mut app, Key::ArrowDown, Modifiers::default());
    press(&mut app, Key::Enter, Modifiers::default());
    app.frame();
    state.refresh_all();
    app.frame();
    let shown = || state.system_dark_theme.read(String::clone);
    assert_eq!(shown(), "kage-dawn", "the pick stays until kage answers");
    let writes = sync(&mut app, &state);
    assert_eq!(
        writes,
        [json!({"path": ["ui", "theme_dark"], "value": "kage-dawn"})]
    );
    assert_eq!(shown(), "kage-dawn");
}

#[test]
fn a_theme_of_the_user_has_a_card_and_is_offered_for_system() {
    let (mut app, state) = mount_at(0);
    click(&mut app, &state, "System on a light desktop");
    let option = app
        .semantics_nodes()
        .into_iter()
        .find(|node| node.role == Role::ListBoxOption && node.label.as_deref() == Some("mine"))
        .expect("the theme in the list");
    click_at(&mut app, &state, option.bounds);
    let writes = sync(&mut app, &state);
    assert_eq!(
        writes,
        [json!({"path": ["ui", "theme_light"], "value": "mine"})]
    );

    click(&mut app, &state, "mine");
    let theme = state.store.borrow().prefs().theme.clone();
    assert_eq!(String::from(theme), "mine");
}

#[test]
fn the_mode_of_new_sessions_is_picked_on_the_permissions_page() {
    let (mut app, state) = mount_at(0);
    starts_in(&mut state.store.borrow_mut(), "ask");
    state.settings_section.set(4);
    sync(&mut app, &state);
    let mode = |app: &App| {
        let mut nodes = app.semantics_nodes().into_iter();
        let field = nodes.find(|node| node.label.as_deref() == Some("Permission mode"));
        field.expect("the field of the mode")
    };
    assert_eq!(mode(&app).value.as_deref(), Some("Ask First"));

    let field = mode(&app).bounds;
    click_at(&mut app, &state, field);
    press(&mut app, Key::ArrowDown, Modifiers::default());
    press(&mut app, Key::Enter, Modifiers::default());
    app.frame();
    assert_eq!(
        sync(&mut app, &state),
        [json!({"path": ["permissions", "mode"], "value": "accept-edits"})]
    );
    assert_eq!(
        mode(&app).value.as_deref(),
        Some("Accept Edits"),
        "the pick stays until the new defaults arrive"
    );

    starts_in(&mut state.store.borrow_mut(), "plan");
    assert!(sync(&mut app, &state).is_empty());
    assert_eq!(mode(&app).value.as_deref(), Some("Plan"));

    let field = mode(&app).bounds;
    click_at(&mut app, &state, field);
    press(&mut app, Key::ArrowUp, Modifiers::default());
    press(&mut app, Key::Enter, Modifiers::default());
    app.frame();
    refuse_write(&mut app, &state);
    assert_eq!(
        mode(&app).value.as_deref(),
        Some("Plan"),
        "a refused pick goes back"
    );
}

#[test]
fn deleting_an_archived_session_asks_first() {
    let (mut app, state) = mount_at(8);
    state.store.borrow_mut().archive("old");
    sync(&mut app, &state);
    assert!(click(&mut app, &state, "Delete").is_empty());
    assert!(click(&mut app, &state, "Cancel").is_empty());
    assert!(click(&mut app, &state, "Delete").is_empty());
    assert_eq!(
        click(&mut app, &state, "Delete Session"),
        [json!({"sessionId": "old"})]
    );
    assert!(find(&app, "Restore").is_none(), "its row is gone");
}

#[test]
fn without_a_model_the_start_screen_leads_to_the_providers() {
    let (mut app, state) = mount_at(0);
    state.settings_open.set(false);
    let begin = "Add a model provider to begin";
    let suggestion = "Find the failing tests and fix them";
    let model = |options: Value| {
        json!({"providers": [], "configOptions": [
            {"id": "model", "name": "Model", "type": "select", "currentValue": "", "options": options}
        ]})
    };

    offer(&mut state.store.borrow_mut(), &model(json!([])));
    sync(&mut app, &state);
    assert!(find(&app, begin).is_some());
    assert!(find(&app, suggestion).is_none());
    click(&mut app, &state, "Add Provider");
    assert!(state.settings_open.get());
    assert!(find(&app, "Model Providers").is_some());
    state.settings_open.set(false);

    let one = json!([{"value": "local/small", "name": "Small"}]);
    offer(&mut state.store.borrow_mut(), &model(one));
    sync(&mut app, &state);
    assert!(find(&app, begin).is_none());
    assert!(find(&app, suggestion).is_some());
}
