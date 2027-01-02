//! Drives the shell through its pickers, menus, dialogs and settings
//! pages and renders each state to a PNG under `target/ui-capture`, so
//! a layout change can be reviewed shot by shot without a window manager.
//!
//! The tests are `#[ignore]`d: run them with
//! `cargo test -p kage-desktop --test ui_capture -- --ignored --nocapture`.
//! The output directory can be overridden with `UI_CAPTURE_OUT`.

use std::path::PathBuf;
use std::rc::Rc;

use base64::Engine as _;
use kage_client::wire::{BlobContent, ContentBlock, NoticeTone};
use kage_client::{Draft, Frame};
use kage_desktop::store::Store;
use kage_desktop::transport::{Event, Link};
use kage_desktop::ui::bridge::AppState;
use kage_desktop::ui::overlays::Splash;
use kage_desktop::ui::pickers::{PICKER_MODE, PICKER_MODEL, PICKER_PLUS};
use kage_desktop::ui::{root_view, theme::theme_for};
use serde_json::json;
use smudge::core::app::{App, AppConfig, RepaintMode};
use smudge::core::geometry::{Color, Point, Rect, Size};
use smudge::core::input::{InputEvent, Key, KeyEvent, Modifiers, PointerButton};
use smudge::core::window::{Cursor, WindowState};
use smudge::prelude::*;
use smudge_cpu::CpuRenderer;

const W: f32 = 1920.0;
const H: f32 = 1080.0;

/// A store holding one active session whose config advertises the mode
/// and model options, plus a listed directory of sessions so every long
/// area has content to scroll.
fn fixture_store() -> Store {
    use kage_desktop::transport::State;
    let mut store = Store::new("/workspace/home", false).with_link(Link {
        name: "replay",
        detail: "recorded transcript".to_owned(),
    });
    store.set_connect(State::Connected);
    store.handshake(false);
    store.take_outgoing();
    store.absorb(Frame::Success {
        id: kage_client::RequestId::Number(1),
        result: json!({"protocolVersion": 1, "agentCapabilities": {"steer": true, "sessionCapabilities": {"close": {}}, "listSessions": true}, "agentInfo": {"name": "kage", "version": "0.1.0"}}),
    });
    if let Some(id) = store
        .take_outgoing()
        .into_iter()
        .find_map(|frame| match frame {
            Frame::Request { id, method, .. } if method == "session/list" => Some(id),
            _ => None,
        })
    {
        let listed: Vec<_> = (0..40)
            .map(|index| {
                json!({"sessionId": format!("s{index}"), "title": format!("Session {index}"), "cwd": "/workspace/home"})
            })
            .collect();
        store.absorb(Frame::Success {
            id,
            result: json!({"sessions": listed}),
        });
    }
    // Answer whatever the store asks next: the config snapshot, the
    // engine options and the model catalog, so every settings page and
    // the model picker show real rows.
    answer_pending(&mut store);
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
        result: json!({
            "sessionId": "drive",
            "title": "Refactor the workbench tabs",
            "configOptions": [
                {
                    "id": "mode", "name": "Mode", "type": "select", "currentValue": "accept-edits",
                    "options": [
                        {"value": "ask", "name": "Ask First", "description": "Reads and searches run; edits, commands and MCP tools ask first"},
                        {"value": "accept-edits", "name": "Accept Edits", "description": "Edits inside the project run; commands and MCP tools ask first"},
                        {"value": "plan", "name": "Plan", "description": "Explores and proposes a plan; edits are refused and commands ask first"},
                        {"value": "dont-ask", "name": "Don't Ask", "description": "Refuses whatever would ask first, for scripts and CI"},
                        {"value": "bypass", "name": "Bypass Permissions", "description": "Everything runs without asking; deny rules still refuse"}
                    ]
                },
                {
                    "id": "model", "name": "Model", "type": "select", "currentValue": "a",
                    "options": [
                        {"value": "a", "name": "GLM 4.7"},
                        {"value": "b", "name": "GLM 5"}
                    ]
                }
            ]
        }),
    });
    // A realistic conversation: alternating turns with tool rows, long
    // enough that the transcript must scroll. A user text chunk starts a
    // new message; a chunk after a tool row starts a new agent message.
    fn push(store: &mut Store, update: serde_json::Value) {
        store.absorb(Frame::Notification {
            method: "session/update".to_owned(),
            params: json!({"sessionId": "drive", "update": update}),
        });
    }
    for turn in 0..8 {
        push(
            &mut store,
            json!({
                "sessionUpdate": "user_message_chunk",
                "content": {"type": "text", "text": format!("Turn {turn}: walk the scroll regions and confirm every pane keeps its place.")},
            }),
        );
        push(
            &mut store,
            json!({
                "sessionUpdate": "agent_message_chunk",
                "content": {"type": "text", "text": format!("Paragraph {turn}. The workbench transcript keeps the pinned tab first, and the scroll position follows the row you opened the session from. The sidebar scrolls its own session list without touching the transcript, and the settings pages scroll their stacked groups behind the dialog shell.")},
            }),
        );
        push(
            &mut store,
            json!({
                "sessionUpdate": "tool_call",
                "toolCallId": format!("read-{turn}"),
                "title": "read",
                "kind": "read",
                "status": "completed",
                "rawInput": {"path": "/workspace/default/src/main.rs", "lines": 4},
                "_meta": {"kage": {"durationMs": 1200}},
            }),
        );
        push(
            &mut store,
            json!({
                "sessionUpdate": "agent_thought_chunk",
                "content": {"type": "text", "text": "Checking the stored session list before touching the view state."},
                "_meta": {"kage": {"durationMs": 1000}},
            }),
        );
    }
    push(
        &mut store,
        json!({
            "sessionUpdate": "user_message_chunk",
            "content": {"type": "text", "text": "fix the null check"},
        }),
    );
    push(
        &mut store,
        json!({
            "sessionUpdate": "agent_message_chunk",
            "content": {"type": "text", "text": "Adding a match on the Option before printing."},
        }),
    );
    push(
        &mut store,
        json!({
            "sessionUpdate": "tool_call",
            "toolCallId": "edit-final",
            "title": "edit",
            "kind": "edit",
            "status": "completed",
            "rawInput": {"path": "/workspace/home/src/main.rs"},
            "content": [{
                "type": "diff",
                "path": "/workspace/home/src/main.rs",
                "oldText": "    let n: Option<String> = None;\n    println!(\"{n}\");",
                "newText": "    let n: Option<String> = None;\n    match n {\n        Some(n) => println!(\"{n}\"),\n        None => println!(\"none\"),\n    }",
            }],
            "_meta": {"kage": {"durationMs": 800}},
        }),
    );
    push(
        &mut store,
        json!({
            "sessionUpdate": "tool_call",
            "toolCallId": "shell-1",
            "title": "shell",
            "kind": "execute",
            "status": "completed",
            "rawInput": {"command": "grep -n Option src/main.rs"},
            "content": [{"type": "content", "content": {"type": "text", "text": "1:\tlet value1: Option<String> = None;\n2:\tlet value2: Option<String> = None;\n3:\tlet value3: Option<String> = None;\n4:\tlet value4: Option<String> = None;\n5:\tlet value5: Option<String> = None;\n6:\tlet value6: Option<String> = None;\n7:\tlet value7: Option<String> = None;\n8:\tlet value8: Option<String> = None;\n9:\tlet value9: Option<String> = None;\n10:\tlet value10: Option<String> = None;\n11:\tlet value11: Option<String> = None;\n12:\tlet value12: Option<String> = None;\n13:\tlet value13: Option<String> = None;\n14:\tlet value14: Option<String> = None;\n15:\tlet value15: Option<String> = None;\n16:\tlet value16: Option<String> = None;\n17:\tlet value17: Option<String> = None;\n18:\tlet value18: Option<String> = None;\n19:\tlet value19: Option<String> = None;\n20:\tlet value20: Option<String> = None;"}}],
            "_meta": {"kage": {"durationMs": 120}},
        }),
    );
    push(
        &mut store,
        json!({
            "sessionUpdate": "tool_call",
            "toolCallId": "search-1",
            "title": "web_search",
            "kind": "fetch",
            "status": "completed",
            "rawInput": {"query": "rust option match"},
            "rawOutput": {"results": [
                {"title": "Option in std::option", "url": "https://doc.rust-lang.org/std/option/", "snippet": "Optional values. Type Option represents an optional value."},
                {"title": "Pattern matching on Option", "url": "https://doc.rust-lang.org/book/ch06-02-match.html", "snippet": "The match control flow construct."}
            ]},
            "content": [{"type": "content", "content": {"type": "text", "text": "2 results"}}],
        }),
    );
    push(
        &mut store,
        json!({
            "sessionUpdate": "tool_call",
            "toolCallId": "swarm-1",
            "title": "swarm",
            "kind": "swarm",
            "status": "completed",
            "rawInput": {"description": "Translate the release notes", "items": ["fr", "de", "ja"]},
            "_meta": {"kage": {"durationMs": 42000, "swarm": {
                "members": [
                    "Translate the release notes into French",
                    "Translate the release notes into German",
                    "Translate the release notes into Japanese"
                ],
                "template": "Translate the release notes {item}; keep the tone."
            }}},
        }),
    );
    for (index, (id, name, state)) in [
        ("sw1", "french", "completed"),
        ("sw2", "german", "failed"),
        ("sw3", "japanese", "completed"),
    ]
    .into_iter()
    .enumerate()
    {
        let item = ["fr", "de", "ja"][index];
        let task = format!(
            "Translate the release notes {}",
            ["into French", "into German", "into Japanese"][index]
        );
        let mut update = json!({
            "sessionUpdate": "subagent_update",
            "subagentSessionId": id,
            "name": name,
            "task": task,
            "state": state,
            "swarm": {"id": "batch-1", "item": item, "index": index, "total": 3},
            "toolCallId": "swarm-1",
            "usage": {"input": 1200 + index * 300, "output": 800 + index * 150},
        });
        if state == "failed" {
            update["reason"] = json!("provider 429ed past its retry budget");
        }
        push(&mut store, update);
    }
    push(
        &mut store,
        json!({
            "sessionUpdate": "agent_thought_chunk",
            "content": {"type": "text", "text": "Step 1: comparing the tab order against the stored session list, then checking the pinned tab survives a restart and the scroll offset stays put.\n\nStep 2: comparing the tab order against the stored session list, then checking the pinned tab survives a restart and the scroll offset stays put.\n\nStep 3: comparing the tab order against the stored session list, then checking the pinned tab survives a restart and the scroll offset stays put.\n\nStep 4: comparing the tab order against the stored session list, then checking the pinned tab survives a restart and the scroll offset stays put.\n\nStep 5: comparing the tab order against the stored session list, then checking the pinned tab survives a restart and the scroll offset stays put.\n\nStep 6: comparing the tab order against the stored session list, then checking the pinned tab survives a restart and the scroll offset stays put.\n\nStep 7: comparing the tab order against the stored session list, then checking the pinned tab survives a restart and the scroll offset stays put.\n\nStep 8: comparing the tab order against the stored session list, then checking the pinned tab survives a restart and the scroll offset stays put.\n\nStep 9: comparing the tab order against the stored session list, then checking the pinned tab survives a restart and the scroll offset stays put.\n\nStep 10: comparing the tab order against the stored session list, then checking the pinned tab survives a restart and the scroll offset stays put.\n\nStep 11: comparing the tab order against the stored session list, then checking the pinned tab survives a restart and the scroll offset stays put.\n\nStep 12: comparing the tab order against the stored session list, then checking the pinned tab survives a restart and the scroll offset stays put.\n\nStep 13: comparing the tab order against the stored session list, then checking the pinned tab survives a restart and the scroll offset stays put.\n\nStep 14: comparing the tab order against the stored session list, then checking the pinned tab survives a restart and the scroll offset stays put.\n\nStep 15: comparing the tab order against the stored session list, then checking the pinned tab survives a restart and the scroll offset stays put.\n\nStep 16: comparing the tab order against the stored session list, then checking the pinned tab survives a restart and the scroll offset stays put.\n\nStep 17: comparing the tab order against the stored session list, then checking the pinned tab survives a restart and the scroll offset stays put.\n\nStep 18: comparing the tab order against the stored session list, then checking the pinned tab survives a restart and the scroll offset stays put.\n\nStep 19: comparing the tab order against the stored session list, then checking the pinned tab survives a restart and the scroll offset stays put.\n\nStep 20: comparing the tab order against the stored session list, then checking the pinned tab survives a restart and the scroll offset stays put.\n\nStep 21: comparing the tab order against the stored session list, then checking the pinned tab survives a restart and the scroll offset stays put.\n\nStep 22: comparing the tab order against the stored session list, then checking the pinned tab survives a restart and the scroll offset stays put.\n\nStep 23: comparing the tab order against the stored session list, then checking the pinned tab survives a restart and the scroll offset stays put.\n\nStep 24: comparing the tab order against the stored session list, then checking the pinned tab survives a restart and the scroll offset stays put.\n\nStep 25: comparing the tab order against the stored session list, then checking the pinned tab survives a restart and the scroll offset stays put.\n\nStep 26: comparing the tab order against the stored session list, then checking the pinned tab survives a restart and the scroll offset stays put.\n\nStep 27: comparing the tab order against the stored session list, then checking the pinned tab survives a restart and the scroll offset stays put.\n\nStep 28: comparing the tab order against the stored session list, then checking the pinned tab survives a restart and the scroll offset stays put.\n\nStep 29: comparing the tab order against the stored session list, then checking the pinned tab survives a restart and the scroll offset stays put.\n\nStep 30: comparing the tab order against the stored session list, then checking the pinned tab survives a restart and the scroll offset stays put.\n\nStep 31: comparing the tab order against the stored session list, then checking the pinned tab survives a restart and the scroll offset stays put.\n\nStep 32: comparing the tab order against the stored session list, then checking the pinned tab survives a restart and the scroll offset stays put.\n\nStep 33: comparing the tab order against the stored session list, then checking the pinned tab survives a restart and the scroll offset stays put.\n\nStep 34: comparing the tab order against the stored session list, then checking the pinned tab survives a restart and the scroll offset stays put.\n\nStep 35: comparing the tab order against the stored session list, then checking the pinned tab survives a restart and the scroll offset stays put.\n\nStep 36: comparing the tab order against the stored session list, then checking the pinned tab survives a restart and the scroll offset stays put.\n\nStep 37: comparing the tab order against the stored session list, then checking the pinned tab survives a restart and the scroll offset stays put.\n\nStep 38: comparing the tab order against the stored session list, then checking the pinned tab survives a restart and the scroll offset stays put.\n\nStep 39: comparing the tab order against the stored session list, then checking the pinned tab survives a restart and the scroll offset stays put.\n\nStep 40: comparing the tab order against the stored session list, then checking the pinned tab survives a restart and the scroll offset stays put."},
            "_meta": {"kage": {"durationMs": 3000}},
        }),
    );
    push(
        &mut store,
        json!({
            "sessionUpdate": "agent_message_chunk",
            "content": {"type": "text", "text": "The workbench tabs now keep their order across reloads, and the pinned tab survives a restart."},
        }),
    );
    store
}

/// Answers the asks the fixture's engine would: the config snapshot,
/// the engine options and the model catalog, so every settings page
/// and the model picker show real rows.
fn answer_pending(store: &mut Store) {
    loop {
        let pending = store.take_outgoing();
        if pending.is_empty() {
            break;
        }
        for frame in pending {
            let Frame::Request { id, method, .. } = frame else {
                continue;
            };
            match method.as_str() {
                "_kage/themes" => store.absorb(Frame::Success {
                    id,
                    result: json!({"themes": [
                        {"name": "gruvbox", "base": "kimi-dark", "gui": {
                            "accent": "#fe8019", "bg": "#1d2021", "surface": "#282828"
                        }}
                    ]}),
                }),
                "_kage/config/get" => store.absorb(Frame::Success {
                    id,
                    result: json!({
                        "providerKeys": {
                            "zai": {"env": "ZAI_API_KEY", "source": "env", "name": "Z.ai"},
                            "openai": {"env": "OPENAI_API_KEY", "source": "missing", "name": "OpenAI"},
                            "ollama": {"env": "", "source": "unneeded", "name": "Ollama"}
                        },
                        "mcp": {"servers": {
                            "fetch": {"command": "uvx", "args": ["mcp-server-fetch"]},
                            "docs": {"url": "https://docs.example/sse"},
                            "database": {"command": "uvx", "args": ["mcp-server-sqlite"], "disabled": true}
                        }},
                        "acp": {"agents": {"codex": {"command": "npx", "args": ["-y", "codex-acp"]}}},
                        "permissions": {
                            "commands": {"cargo test": "allow", "git push": "ask", "rm -rf": "deny"},
                            "edit": {"~/notes": "allow"},
                            "hosts": {"docs.rs": "allow"},
                            "tools": {
                            "runs": {"default": "ask", "allow": ["kage:*"], "deny": ["rm -rf*"]},
                            "github__create_pull_request_review": {"default": "ask", "allow": [], "deny": []}
                        }, "mcp": {"docs": "allow"}},
                        "pluginDir": "/home/kage/.config/kage/plugins", "plugins": {"capabilities": {
                            "web-archive": ["session_write"]
                        }},
                        "installedPlugins": [
                            {"name": "notes", "version": "0.3.0", "enabled": true},
                            {"name": "web-archive", "version": "1.2.0", "enabled": true, "fromRegistry": true,
                             "requests": ["session_write", "net:web.archive.org", "env:ARCHIVE_TOKEN"],
                             "problem": "not loaded, because it needs net:web.archive.org"}
                        ]
                    }),
                }),
                "_kage/options/list" => store.absorb(Frame::Success {
                    id,
                    result: json!({"options": [
                        {"name": "thinking_level", "toml": "ui.thinking_level", "doc": "Thinking level for new sessions, or empty for auto.", "kind": "choice", "values": ["", "off", "minimal", "low", "medium", "high", "xhigh"], "default": "", "value": "high"},
                        {"name": "compaction_threshold", "toml": "loop.compaction_threshold", "doc": "Fraction of the context window that triggers automatic compaction.", "kind": "fraction", "default": 0.8, "value": 0.8, "configured": true},
                        {"name": "compaction_reserve_tokens", "toml": "loop.compaction_reserve_tokens", "doc": "Reply tokens to keep free before automatic compaction.", "kind": "int", "min": 0, "max": 2147483647, "default": 50000, "value": 50000},
                        {"name": "max_provider_retries", "toml": "loop.max_provider_retries", "doc": "How many times to re-issue a turn whose provider request failed.", "kind": "int", "min": 0, "max": 10, "default": 4, "value": 4},
                        {"name": "checkpoints", "toml": "sessions.checkpoints", "doc": "Keep the files each turn changes, so /restore can put them back.", "kind": "bool", "default": true, "value": true},
                        {"name": "agent_max_depth", "toml": "agents.max_depth", "doc": "How deep agents may nest. 0 turns the agent tool off.", "kind": "int", "min": 0, "max": 3, "default": 1, "value": 1},
                        {"name": "agent_max_running", "toml": "agents.max_running", "doc": "How many agents run at once.", "kind": "int", "min": 1, "max": 16, "default": 4, "value": 4},
                        {"name": "agent_model", "toml": "agents.model", "doc": "Model agents run.", "kind": "str", "default": "inherit", "value": "zai/glm-5.3", "configured": true},
                        {"name": "agent_thinking", "toml": "agents.thinking", "doc": "Thinking level agents run with, or inherit for the parent's.", "kind": "choice", "values": ["inherit", "off", "low", "high"], "default": "inherit", "value": "inherit"},
                        {"name": "agent_max_turns", "toml": "agents.max_turns", "doc": "Turns one agent run may take. 0 means no limit.", "kind": "int", "min": 0, "max": 10000, "default": 0, "value": 0},
                        {"name": "agent_timeout", "toml": "agents.timeout", "doc": "Seconds one agent run may take. 0 means no limit.", "kind": "int", "min": 0, "max": 86400, "default": 0, "value": 0},
                        {"name": "agent_budget", "toml": "agents.budget", "doc": "Tokens all agents of a session may use between two prompts. 0 means no limit.", "kind": "int", "min": 0, "max": 1000000000, "default": 0, "value": 0},
                        {"name": "swarm_max_items", "toml": "agents.swarm_max_items", "doc": "Most items one swarm call may run, one child agent per item.", "kind": "int", "min": 2, "max": 128, "default": 32, "value": 32},
                        {"name": "swarm_timeout_ms", "toml": "agents.swarm_timeout_ms", "doc": "Milliseconds one swarm child may run.", "kind": "int", "min": 1000, "max": 86400000, "default": 7200000, "value": 7200000}
                    ]}),
                }),
                "_kage/models/list" => store.absorb(Frame::Success {
                    id,
                    result: json!({"providers": [
                        {"id": "zai", "name": "Z.ai", "models": [
                            {"id": "zai/glm-5.3", "name": "GLM 5.3", "context": 200000, "inputCost": 0.6, "outputCost": 2.2, "thinking": ["low", "high"]}
                        ]},
                        {"id": "openai", "name": "OpenAI", "models": [
                            {"id": "openai/gpt-5.2", "name": "GPT 5.2", "context": 400000, "inputCost": 1.25, "outputCost": 10.0}
                        ]}
                    ], "configOptions": [{
                        "id": "mode", "name": "Mode", "type": "select",
                        "currentValue": "accept-edits", "options": [
                            {"value": "ask", "name": "Ask First"},
                            {"value": "accept-edits", "name": "Accept Edits"},
                            {"value": "plan", "name": "Plan"}
                        ]
                    }]}),
                }),
                "_kage/providers/directory" => store.absorb(Frame::Success {
                    id,
                    result: json!({"providers": [
                        {"id": "moonshot", "name": "Moonshot AI", "api": "https://api.moonshot.ai/v1", "env": ["MOONSHOT_API_KEY"], "kind": "openai", "models": [
                            {"id": "kimi-k2", "name": "Kimi K2", "context": 256000, "cost": {"input": 0.6, "output": 2.5}},
                            {"id": "kimi-k2-thinking", "name": "Kimi K2 Thinking", "context": 256000, "reasoning": true},
                            {"id": "moonshot-v1-8k", "name": "Moonshot v1 8k", "context": 8000}
                        ]},
                        {"id": "deepinfra", "name": "Deep Infra", "api": "https://api.deepinfra.com/v1/openai", "env": ["DEEPINFRA_API_KEY"], "models": [
                            {"id": "meta-llama/Llama-4", "name": "Llama 4", "context": 128000}
                        ]}
                    ]}),
                }),
                "_kage/ui/attach" => store.absorb(Frame::Success {
                    id,
                    result: json!({
                        "generation": 0, "keymap": [], "highlights": {}, "options": {},
                        "optionSources": {}, "status": {}, "blockKinds": [],
                        "autocomplete": false, "terminalHooks": false,
                        "commands": [
                            {"name": "deploy", "description": "Ship the current branch"},
                            {"name": "standup", "description": "Write today's standup note"}
                        ]
                    }),
                }),
                "_kage/config/test" => store.absorb(Frame::Failure {
                    id,
                    error: kage_client::RpcError::new(
                        -32603,
                        "no key: MOONSHOT_API_KEY is not set and no key is saved for moonshot",
                    ),
                }),
                _ => Vec::new(),
            };
        }
    }
}

fn shell() -> (App, Rc<AppState>) {
    shell_at(Size::new(W, H), true)
}

/// The shell in a window of `size`, in the dark or the light kage theme.
fn shell_at(size: Size, dark: bool) -> (App, Rc<AppState>) {
    TextSystem::bundled_only().install();
    let state = Rc::new(AppState::new(fixture_store()));
    state.refresh();
    state.splash.set(Splash::Gone);
    let mounted = Rc::clone(&state);
    let mut app = App::new(
        AppConfig {
            viewport: size,
            scale: 1.0,
            clear_color: Color::rgb(15, 14, 19).into(),
            repaint: RepaintMode::Full,
        },
        move || root_view(&mounted),
    );
    app.set_window_state(WindowState::default().with_size(size));
    theme_for(dark).install(&mut app);
    settle(&mut app);
    (app, state)
}

fn settle(app: &mut App) {
    for _ in 0..5 {
        app.frame();
    }
}

fn out_dir() -> PathBuf {
    std::env::var_os("UI_CAPTURE_OUT")
        .map(PathBuf::from)
        .unwrap_or_else(|| {
            PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../target/ui-capture")
        })
}

fn snap(app: &mut App, name: &str) {
    snap_sized(app, name, W, H);
}

/// Gives the window another size.
fn resize(app: &mut App, width: f32, height: f32) {
    let size = Size::new(width, height);
    app.set_viewport(size, 1.0);
    app.set_window_state(WindowState::default().with_size(size));
    settle(app);
}

fn snap_sized(app: &mut App, name: &str, width: f32, height: f32) {
    let mut renderer = CpuRenderer::new(width as u32, height as u32);
    for _ in 0..2 {
        let output = app.frame();
        renderer.render(&output);
    }
    let bytes = renderer.encode_png();
    let dir = out_dir();
    std::fs::create_dir_all(&dir).expect("the capture directory creates");
    let path = dir.join(format!("{name}.png"));
    std::fs::write(&path, bytes).expect("the capture writes");
    println!("wrote {}", path.display());
}

fn click(app: &mut App, at: (f32, f32)) {
    let position = Point { x: at.0, y: at.1 };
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
    settle(app);
}

fn wheel(app: &mut App, at: (f32, f32), y: f32) {
    let position = Point { x: at.0, y: at.1 };
    app.handle_event(InputEvent::PointerMoved {
        pointer: smudge::core::input::Pointer::MOUSE,
        position,
    });
    app.handle_event(InputEvent::Wheel {
        delta: Point { x: 0.0, y },
    });
    settle(app);
}

fn bounds_of(app: &App, text: &str) -> Rect {
    app.semantics_nodes()
        .into_iter()
        .filter(|node| node.label.as_deref() == Some(text) || node.value.as_deref() == Some(text))
        .map(|node| node.bounds)
        .max_by_key(|bounds| (bounds.width() * bounds.height()) as i64)
        .unwrap_or_else(|| panic!("missing {text:?}"))
}

fn center(rect: Rect) -> (f32, f32) {
    ((rect.x0 + rect.x1) / 2.0, (rect.y0 + rect.y1) / 2.0)
}

/// Renders the current frame's pixels, after a couple of frames so the
/// layout settles.
fn rendered_pixels(app: &mut App) -> Vec<u8> {
    let mut renderer = CpuRenderer::new(W as u32, H as u32);
    for _ in 0..2 {
        let output = app.frame();
        renderer.render(&output);
    }
    renderer.pixels().to_vec()
}

/// How many pixels differ between two rendered frames. Scrolling a pane
/// moves a large region; animation flicker stays tiny.
fn changed_pixels(a: &[u8], b: &[u8]) -> usize {
    a.iter().zip(b.iter()).filter(|(x, y)| x != y).count() / 4
}

fn close_all(state: &AppState) {
    state.picker_open.set(None);
    state.palette_open.set(false);
    state.session_menu_open.set(false);
    state.gauge_open.set(false);
    state.goal_dialog_open.set(false);
    state.swarm_dialog_open.set(false);
    state.rewind_dialog_open.set(false);
    state.settings_open.set(false);
    state.rename_open.set(false);
    state.find_open.set(false);
    state.find_query.set(String::new());
}

/// Renders every capture state in one pass, in the drive order, and
/// asserts the scroll areas answer the wheel.
#[test]
#[ignore]
fn capture_all_states() {
    let (mut app, state) = shell();

    // 00: the shell right after launch, composer unfocused.
    snap(&mut app, "00-chat-start");

    // 01: the transcript blurred, like a click on the history above.
    click(&mut app, (960.0, 400.0));
    snap(&mut app, "01-chat-blurred");

    // 02: the composer focused, like a click into the field.
    click(&mut app, (760.0, 660.0));
    snap(&mut app, "02-composer-focused");

    // 03-06: the four pickers over the composer.
    state.picker_open.set(Some(PICKER_MODE));
    settle(&mut app);
    snap(&mut app, "03-mode-picker");
    close_all(&state);

    state.picker_open.set(Some(PICKER_MODEL));
    settle(&mut app);
    snap(&mut app, "04-model-picker");
    close_all(&state);

    state.gauge_open.set(true);
    settle(&mut app);
    snap(&mut app, "05-context-gauge");
    close_all(&state);

    state.picker_open.set(Some(PICKER_PLUS));
    settle(&mut app);
    snap(&mut app, "06-plus-menu");
    close_all(&state);

    // 07: the session menu under the title bar.
    state.session_menu_open.set(true);
    settle(&mut app);
    snap(&mut app, "07-session-menu");
    close_all(&state);

    // 09: the command palette.
    state.palette_open.set(true);
    settle(&mut app);
    snap(&mut app, "09-palette");
    close_all(&state);

    // 10-18: every settings page, plus the theme dropdown open.
    state.settings_open.set(true);
    settle(&mut app);
    for (index, name) in [
        (0usize, "10-settings-general"),
        (1, "12-settings-agents"),
        (2, "13-settings-providers"),
        (3, "14-settings-mcp"),
        (4, "15-settings-permissions"),
        (5, "16-settings-plugins"),
        (6, "17-settings-connection"),
        (7, "18-settings-keyboard"),
        (8, "08-settings-archived"),
        (9, "19-settings-about"),
    ] {
        state.settings_section.set(index);
        state.open_settings();
        answer_pending(&mut state.store.borrow_mut());
        state.refresh_settings();
        settle(&mut app);
        snap(&mut app, name);
        if index == 7 {
            let toggle = center(bounds_of(&app, "Toggle sidebar, Ctrl \\"));
            click(&mut app, toggle);
            app.handle_event(InputEvent::Key(KeyEvent {
                key: Key::Character("b".to_owned()),
                pressed: true,
                repeat: false,
                modifiers: Modifiers {
                    control: true,
                    ..Modifiers::default()
                },
                text: None,
            }));
            settle(&mut app);
            snap(&mut app, "18b-settings-new-key");
            state.recording.set(None);
        }
        if index == 2 {
            let add = center(bounds_of(&app, "Add provider"));
            click(&mut app, add);
            settle(&mut app);
            snap(&mut app, "13b-settings-add-provider");
            let models_dev = center(bounds_of(&app, "From models.dev"));
            click(&mut app, models_dev);
            answer_pending(&mut state.store.borrow_mut());
            state.refresh_settings();
            settle(&mut app);
            snap(&mut app, "13c-settings-directory");
            let moonshot = center(bounds_of(&app, "Moonshot AI"));
            click(&mut app, moonshot);
            snap(&mut app, "13d-settings-directory-models");
            let import = center(bounds_of(&app, "Import"));
            click(&mut app, import);
            snap(&mut app, "13e-settings-imported-form");
            let test = center(bounds_of(&app, "Test connection"));
            click(&mut app, test);
            answer_pending(&mut state.store.borrow_mut());
            state.refresh_settings();
            settle(&mut app);
            snap(&mut app, "13f-settings-test-failed");
            let back = center(bounds_of(&app, "Back"));
            click(&mut app, back);
        }
    }

    // 11: the dark theme's select open on General. `bounds_of` matches the
    // Appearance theme card first, so aim at the select row further down.
    state.settings_section.set(0);
    settle(&mut app);
    let select = app
        .semantics_nodes()
        .into_iter()
        .filter(|node| {
            node.label.as_deref() == Some("kage shadow")
                || node.value.as_deref() == Some("kage shadow")
        })
        .map(|node| node.bounds)
        .find(|bounds| bounds.y0 > 500.0)
        .expect("the dark theme select");
    click(&mut app, center(select));
    snap(&mut app, "11-theme-dropdown");
    state.settings_open.set(false);
    settle(&mut app);

    // 20: the goal dialog over the composer.
    state.goal_dialog_open.set(true);
    settle(&mut app);
    snap(&mut app, "20-goal-dialog");
    close_all(&state);

    // 21: the swarm confirmation.
    state.swarm_dialog_open.set(true);
    settle(&mut app);
    snap(&mut app, "21-swarm-dialog");
    close_all(&state);

    // 22: the find bar floating at the top right of the chat.
    state.find_open.set(true);
    state.store.borrow_mut().absorb(Frame::Notification {
        method: "session/update".to_owned(),
        params: json!({"sessionId": "drive", "update":
            {"sessionUpdate": "session_info_update", "historyCursor": 10}}),
    });
    state.find_query.set("main.rs".to_owned());
    state.refresh_all();
    settle(&mut app);
    snap(&mut app, "22-find-bar");
    close_all(&state);

    // 23-24: the welcome pane, then its project menu open.
    state.welcome_open.set(true);
    settle(&mut app);
    snap(&mut app, "23-welcome");
    let deep = "/home/someone/work/clients/a-rather-long-name/checkouts/desktop";
    state.choose_project(deep.to_owned());
    state.welcome_project_open.set(true);
    settle(&mut app);
    snap(&mut app, "24-welcome-project");
    state.welcome_project_open.set(false);
    state.welcome_open.set(false);
    settle(&mut app);

    // 25: the inline rename field in the title bar.
    state.rename_open.set(true);
    settle(&mut app);
    snap(&mut app, "25-rename");
    close_all(&state);

    // The wheel answers in the three long areas: the session list, the
    // transcript and the settings pages, and does nothing over the bar.
    // Bounds are content-space under a scroller, so the proof is pixels.
    // Positive delta scrolls down; the transcript opens at its bottom.
    close_all(&state);
    let still = rendered_pixels(&mut app);
    wheel(&mut app, (960.0, 24.0), -200.0);
    let over_bar = rendered_pixels(&mut app);
    assert!(
        changed_pixels(&still, &over_bar) < 2_000,
        "the wheel scrolled a bar that should not scroll"
    );

    // The wheel brings a deep session row into the mounted list.
    let list_before = rendered_pixels(&mut app);
    wheel(&mut app, (135.0, 400.0), 288.0);
    bounds_of(&app, "Session 10");
    let list_after = rendered_pixels(&mut app);
    assert!(
        changed_pixels(&list_before, &list_after) > 8_000,
        "the session list did not scroll"
    );

    // The transcript scrolls its history without moving the sidebar. The
    // transcript sits at its bottom on open, so wheel up to move history.
    // The content column is centered, so the point must sit inside it.
    let transcript_before = rendered_pixels(&mut app);
    wheel(&mut app, (1100.0, 400.0), -160.0);
    let transcript_after = rendered_pixels(&mut app);
    assert!(
        changed_pixels(&transcript_before, &transcript_after) > 50_000,
        "the transcript did not scroll"
    );

    // The settings pages scroll too. The General page is static; the
    // engine-option pages stay on their loading note in the headless probe.
    state.settings_open.set(true);
    settle(&mut app);
    state.settings_section.set(0);
    settle(&mut app);
    let agent_before = rendered_pixels(&mut app);
    wheel(&mut app, (1180.0, 500.0), 160.0);
    let agent_after = rendered_pixels(&mut app);
    assert!(
        changed_pixels(&agent_before, &agent_after) > 50_000,
        "the settings page did not scroll"
    );
    state.settings_open.set(false);
    settle(&mut app);

    // 26: the edit, shell and search rows opened to their detail boxes.
    wheel(&mut app, (1100.0, 400.0), 20_000.0);
    for row in ["Edited", "Ran", "Searched the web"] {
        let at = center(bounds_of(&app, row));
        click(&mut app, at);
        settle(&mut app);
    }
    snap(&mut app, "26-tool-details");

    // 27: the shell row's tail and its earlier-lines footer.
    let at = center(bounds_of(&app, "Ran"));
    click(&mut app, at);
    settle(&mut app);
    snap(&mut app, "27-shell-detail");

    // 28: a long thought opened, capped and scrolling inside its rule.
    wheel(&mut app, (960.0, 300.0), 4000.0);
    settle(&mut app);
    click(&mut app, (900.0, 803.0));
    settle(&mut app);
    wheel(&mut app, (960.0, 300.0), 4000.0);
    settle(&mut app);
    snap(&mut app, "28-long-thought");

    // 29: the swarm card opened to its members.
    let at = center(bounds_of(&app, "Translate the release notes"));
    click(&mut app, at);
    settle(&mut app);
    wheel(&mut app, (960.0, 300.0), 4000.0);
    settle(&mut app);
    snap(&mut app, "29-swarm-card");

    // 30-31: the workbench agents tab, then a member opened from the card.
    state.workbench_open.set(true);
    state.workbench_tab.set(2);
    settle(&mut app);
    snap(&mut app, "30-workbench-agents");
    let at = center(bounds_of(&app, "Open fr"));
    click(&mut app, at);
    settle(&mut app);
    snap(&mut app, "31-agent-opened");
    state.workbench_open.set(false);

    // 32: the slash menu with the commands of a package.
    state.pump_packages();
    answer_pending(&mut state.store.borrow_mut());
    state.refresh();
    state.draft.set("/".into());
    settle(&mut app);
    snap(&mut app, "32-slash-menu");
    state.draft.set(kage_client::Draft::default());

    // 45: a paste that goes as a file.
    settle(&mut app);
    state.composer_text.set(smudge::text::TextDocument::from(
        "line of a log\n".repeat(150_000),
    ));
    settle(&mut app);
    snap(&mut app, "45-paste-as-file");
    state.draft.set(kage_client::Draft::default());

    // 33-36: the four dialogs a package command opens, each dismissed.
    state
        .store
        .borrow_mut()
        .run_package_command("deploy", "staging");
    for (id, name, kind, payload) in [
        (
            901,
            "33-package-select",
            "ui.select",
            json!({"title": "Deploy where?", "items": [
                {"label": "staging", "detail": "Rebuilt on every push"},
                {"label": "production", "detail": "Last deployed two days ago"},
                "a preview environment"
            ]}),
        ),
        (
            902,
            "34-package-confirm",
            "ui.confirm",
            json!({"title": "Deploy to production?", "message": "Two migrations have not run there yet. They run first, and the site stays up meanwhile."}),
        ),
        (
            903,
            "35-package-input",
            "ui.input",
            json!({"title": "Release name", "placeholder": "a short title"}),
        ),
        (
            904,
            "36-package-editor",
            "ui.editor",
            json!({"title": "Release notes", "prefill": "Fixes\n- the session list keeps its place\n"}),
        ),
    ] {
        state.apply_event(&Event::Frame(Frame::Request {
            id: kage_client::RequestId::Number(id),
            method: "_kage/ui/dialog".to_owned(),
            params: json!({"kind": kind, "payload": payload}),
        }));
        state.pump_packages();
        settle(&mut app);
        snap(&mut app, name);
        app.handle_event(InputEvent::Key(KeyEvent {
            key: Key::Escape,
            pressed: true,
            repeat: false,
            modifiers: Modifiers::default(),
            text: None,
        }));
        settle(&mut app);
    }

    // 37: a message kept in the conversation and one under the prompt.
    {
        let mut store = state.store.borrow_mut();
        store.note(
            NoticeTone::Error,
            "The preference was not saved: the host is read-only",
        );
        for note in store.take_notes() {
            assert!(store.keep_note(note));
        }
    }
    state.flash.set(Some(Rc::new((
        NoticeTone::Warn,
        "There is no session to compact".to_owned(),
    ))));
    state.refresh();
    settle(&mut app);
    snap(&mut app, "37-messages");

    // 38: the question what becomes of this window's own preferences.
    {
        let mut store = state.store.borrow_mut();
        store.update_prefs(|prefs| {
            prefs.vim = true;
            prefs.pinned.insert("s3".to_owned());
        });
        store.take_outgoing();
        store.ask_config();
        let id = store
            .take_outgoing()
            .into_iter()
            .find_map(|frame| match frame {
                Frame::Request { id, .. } => Some(id),
                _ => None,
            });
        store.absorb(Frame::Success {
            id: id.unwrap(),
            result: json!({"desktop": {}, "marks": {}}),
        });
    }
    state.pump_packages();
    settle(&mut app);
    snap(&mut app, "38-share-preferences");
}

/// The pointer shows the hand over the composer pills and the arrow over
/// the transcript, matching the reference's cursor behavior.
#[test]
#[ignore = "writes captures for a person to look at"]
fn capture_settings_pages_at_their_sizes() {
    for (width, height, dark, name) in [
        (1280.0, 800.0, true, "wide-dark"),
        (1280.0, 800.0, false, "wide-light"),
        (420.0, 800.0, false, "narrow"),
    ] {
        let size = Size::new(width, height);
        let (mut app, state) = shell_at(size, dark);
        state.settings_open.set(true);
        for section in 0..10 {
            state.settings_section.set(section);
            state.open_settings();
            answer_pending(&mut state.store.borrow_mut());
            state.refresh_all();
            settle(&mut app);
            for part in ["a", "b", "c"] {
                snap_sized(
                    &mut app,
                    &format!("settings-{name}-{section}{part}"),
                    size.width,
                    size.height,
                );
                wheel(&mut app, (width * 0.6, 500.0), 600.0);
            }
        }
    }
}

#[test]
#[ignore = "writes captures for a person to look at"]
fn capture_keyboard_focus_in_settings() {
    let size = Size::new(1100.0, 900.0);
    for (dark, name) in [(true, "dark"), (false, "light")] {
        for section in 0..=10 {
            let (mut app, state) = shell_at(size, dark);
            if section < 10 {
                state.settings_open.set(true);
                state.settings_section.set(section);
                state.open_settings();
                answer_pending(&mut state.store.borrow_mut());
                state.refresh_all();
            }
            settle(&mut app);
            for step in 0..28 {
                app.handle_event(InputEvent::Key(KeyEvent {
                    key: Key::Tab,
                    pressed: true,
                    repeat: false,
                    modifiers: Modifiers::default(),
                    text: None,
                }));
                app.frame();
                if step % 5 == 2 {
                    settle(&mut app);
                    snap_sized(
                        &mut app,
                        &format!("focus-{name}-{section}-{step:02}"),
                        size.width,
                        size.height,
                    );
                }
            }
        }
    }
}

#[test]
#[ignore]
fn capture_hover_cursors() {
    let (mut app, _state) = shell();
    let pill = center(bounds_of(&app, "Accept Edits"));
    let row = center(bounds_of(&app, "Session 4"));
    let cases: [(&str, (f32, f32), Cursor); 3] = [
        ("mode pill", pill, Cursor::Pointer),
        ("transcript", (960.0, 300.0), Cursor::Default),
        ("session row", row, Cursor::Pointer),
    ];
    for (name, at, expected) in cases {
        app.handle_event(InputEvent::PointerMoved {
            pointer: smudge::core::input::Pointer::MOUSE,
            position: Point { x: at.0, y: at.1 },
        });
        settle(&mut app);
        let cursor = app.cursor();
        assert_eq!(cursor, expected, "{name} shows {cursor:?}");
        println!("{name}: {cursor:?}");
    }
}

/// Writes PNGs of an edit in the conversation, in a wide review pane and in
/// an approval, dark and light.
#[test]
#[ignore = "writes screenshots, not a gate"]
fn capture_diffs() {
    const DIFF: &str = "--- src/store.rs\n+++ src/store.rs\n@@ -9,8 +9,10 @@\n \n impl Store {\n     /// Opens the store at `path`.\n-    pub fn open(path: &Path) -> Store {\n-        let text = fs::read_to_string(path).unwrap();\n-        Store { items: parse(&text) }\n+    pub fn open(path: &Path) -> io::Result<Store> {\n+        let text = fs::read_to_string(path)?;\n+        Ok(Store {\n+            items: parse(&text),\n+        })\n     }\n \n@@ -118,7 +120,7 @@\n     fn count(&self) -> usize {\n-        self.items.iter().filter(|item| item.live).count()\n+        self.items.iter().filter(|item| item.live && !item.hidden).count()\n     }\n \n     /// Drops every item.\n     fn clear(&mut self) {\n         self.items.clear();\n";
    let (mut app, state) = shell();
    let absorb = |state: &AppState, frame: Frame| {
        state.store.borrow_mut().absorb(frame);
        state.refresh();
    };
    let input = json!({"path": "src/store.rs", "old_str": "a", "new_str": "b"});
    absorb(
        &state,
        Frame::Notification {
            method: "session/update".to_owned(),
            params: json!({"sessionId": "drive", "update": {
                "sessionUpdate": "tool_call",
                "toolCallId": "edit-store",
                "title": "edit",
                "kind": "edit",
                "status": "completed",
                "rawInput": input,
                "rawOutput": {"diff": DIFF},
            }}),
        },
    );
    settle(&mut app);
    let row = app
        .semantics_nodes()
        .into_iter()
        .filter(|node| node.value.as_deref() == Some("Edited"))
        .max_by(|one, other| one.bounds.y0.total_cmp(&other.bounds.y0))
        .expect("the edit row shows");
    click(&mut app, center(row.bounds));
    settle(&mut app);
    wheel(&mut app, (1100.0, 300.0), 4000.0);
    snap(&mut app, "40-diff");
    theme_for(false).install(&mut app);
    snap(&mut app, "41-diff-light");
    theme_for(true).install(&mut app);

    state.workbench_selected.set(Some("edit-store".to_owned()));
    state.workbench_open.set(true);
    settle(&mut app);
    snap(&mut app, "42-diff-review");
    state.workbench_ratio.set(0.2);
    settle(&mut app);
    snap(&mut app, "43-diff-review-wide");
    state.workbench_open.set(false);

    absorb(
        &state,
        Frame::Request {
            id: kage_client::RequestId::Number(900),
            method: "session/request_permission".to_owned(),
            params: json!({"sessionId": "drive",
            "toolCall": {
                "toolCallId": "edit-ask", "title": "edit", "status": "pending",
                "rawInput": input, "_meta": {"kage": {"diff": DIFF}},
            },
            "options": [
                {"optionId": "allow", "name": "Allow edit", "kind": "allow_once"},
                {"optionId": "reject", "name": "Reject edit", "kind": "reject_once"}
            ]}),
        },
    );
    settle(&mut app);
    snap(&mut app, "44-diff-approval");
}

#[test]
#[ignore = "writes captures for a person to look at"]
fn capture_a_command_approval() {
    let (mut app, state) = shell();
    state.store.borrow_mut().absorb(Frame::Request {
        id: kage_client::RequestId::Number(901),
        method: "session/request_permission".to_owned(),
        params: json!({"sessionId": "drive",
        "toolCall": {
            "toolCallId": "shell-ask", "title": "shell", "status": "pending",
            "rawInput": {"command": "mkdir -p /home/me/projects/explore/mission-control/assets && touch index.html"},
            "_meta": {"kage": {"approval": {
                "editable": true, "table": "commands", "rules": ["mkdir -p /home/me/projects/explore/mission-control/assets", "touch index.html"]
            }}},
        },
        "options": [
            {"optionId": "allow", "name": "Allow shell", "kind": "allow_once"},
            {"optionId": "allow_session", "name": "Allow shell for this session", "kind": "allow_always"},
            {"optionId": "allow_always", "name": "Always allow `mkdir -p /home/me/projects/explore/mission-control/assets` and `touch index.html`", "kind": "allow_always"},
            {"optionId": "reject", "name": "Reject shell", "kind": "reject_once"}
        ]}),
    });
    state.store.borrow_mut().absorb(Frame::Request {
        id: kage_client::RequestId::Number(903),
        method: "session/request_permission".to_owned(),
        params: json!({"sessionId": "drive",
        "toolCall": {"toolCallId": "fetch-ask", "title": "web_fetch", "status": "pending"},
        "options": [{"optionId": "allow", "name": "Allow once", "kind": "allow_once"}]}),
    });
    state.refresh();
    settle(&mut app);
    snap(&mut app, "45-command-approval");
    let asked = state
        .detail
        .shown_ask
        .get()
        .expect("the card shows the ask");
    let draft = state.detail.ask_draft(&asked);
    draft.text.set("cargo test; git push".to_owned());
    draft
        .field
        .set(Some(kage_desktop::ui::detail::ApprovalField::Rules(
            kage_core::permissions::RuleSet::Commands,
        )));
    settle(&mut app);
    snap(&mut app, "46-command-approval-rules");
}

#[test]
#[ignore = "writes captures for a person to look at"]
fn capture_an_overwrite_approval() {
    let (mut app, state) = shell();
    let diff = "--- a/src/main.rs\n+++ b/src/main.rs\n@@ -1,3 +1,4 @@\n fn main() {\n-    run();\n+    let config = load();\n+    run(&config);\n }\n";
    state.store.borrow_mut().absorb(Frame::Request {
        id: kage_client::RequestId::Number(902),
        method: "session/request_permission".to_owned(),
        params: json!({"sessionId": "drive",
        "toolCall": {
            "toolCallId": "write-ask", "title": "write", "status": "pending",
            "rawInput": {"path": "src/main.rs", "content": "fn main() {}\n", "overwrite": true},
            "_meta": {"kage": {"approval": {}, "diff": diff}},
        },
        "options": [
            {"optionId": "allow", "name": "Allow once", "kind": "allow_once"},
            {"optionId": "reject", "name": "Reject", "kind": "reject_once"}
        ]}),
    });
    state.refresh();
    settle(&mut app);
    snap(&mut app, "49-overwrite-approval");
}

#[test]
#[ignore = "writes captures for a person to look at"]
fn capture_a_plan_review() {
    let (mut app, state) = shell();
    let plan = "# Split the client\n\nThe retry logic moves into its own module.\n\n\
                1. Add `retry.rs`\n2. Move `backoff` there\n3. Test the limits";
    let call = json!({"toolCallId": "plan", "title": "exit_plan", "status": "pending",
        "rawInput": {"plan": plan}});
    let mut update = call.clone();
    update["sessionUpdate"] = json!("tool_call");
    let mut store = state.store.borrow_mut();
    store.absorb(Frame::Notification {
        method: "session/update".to_owned(),
        params: json!({"sessionId": "drive", "update": update}),
    });
    store.absorb(Frame::Request {
        id: kage_client::RequestId::Number(904),
        method: "session/request_permission".to_owned(),
        params: json!({"sessionId": "drive", "toolCall": call, "options": [
            {"optionId": "approve", "name": "Approve", "kind": "allow_once"},
            {"optionId": "revise", "name": "Revise", "kind": "reject_once"},
            {"optionId": "reject", "name": "Reject", "kind": "reject_once"}
        ]}),
    });
    drop(store);
    state.refresh();
    settle(&mut app);
    let asked = state.detail.shown_ask.get().expect("the card shows");
    let draft = state.detail.ask_draft(&asked);
    draft.text.set("Keep the public names.".to_owned());
    draft
        .field
        .set(Some(kage_desktop::ui::detail::ApprovalField::Revision));
    settle(&mut app);
    snap(&mut app, "50-plan-review");
}

#[test]
#[ignore = "writes captures for a person to look at"]
fn capture_small_windows() {
    let (mut app, state) = shell();
    let words = format!("Look at {} please", "averylongword".repeat(12));
    state.store.borrow_mut().prompt(&words);
    let entries: Vec<_> = ["completed", "in_progress", "pending"]
        .iter()
        .map(|status| json!({"content": status, "status": status, "priority": "medium"}))
        .collect();
    state.store.borrow_mut().absorb(Frame::Notification {
        method: "session/update".to_owned(),
        params: json!({"sessionId": "drive",
            "update": {"sessionUpdate": "plan", "entries": entries}}),
    });
    state.refresh();
    resize(&mut app, 420.0, 800.0);
    snap_sized(&mut app, "60-phone", 420.0, 800.0);
    state.sidebar_open.set(true);
    settle(&mut app);
    snap_sized(&mut app, "61-phone-sidebar", 420.0, 800.0);
    state.sidebar_open.set(false);

    resize(&mut app, 1280.0, 800.0);
    state.sidebar_ratio.set(200.0 / 1280.0);
    state.workbench_open.set(true);
    settle(&mut app);
    state.workbench_ratio.set(1.0 - 246.0 / (1280.0 - 206.0));
    for tab in 0..5 {
        state.workbench_tab.set(tab);
        settle(&mut app);
        snap_sized(&mut app, &format!("62-narrow-panes-{tab}"), 1280.0, 800.0);
    }
    state.workbench_open.set(false);
    state.store.borrow_mut().archive("drive");
    state.palette_query.set("turn 0".to_owned());
    state.palette_open.set(true);
    settle(&mut app);
    snap_sized(&mut app, "63-palette-archived", 1280.0, 800.0);
    state.palette_open.set(false);
    resize(&mut app, 1280.0, 480.0);
    state.picker_open.set(Some(PICKER_MODE));
    settle(&mut app);
    snap_sized(&mut app, "63-low-modes", 1280.0, 480.0);
}

#[test]
#[ignore = "writes captures for a person to look at"]
fn capture_a_run_of_reads() {
    let (mut app, state) = shell();
    let calls = [
        ("read", "src/main.rs"),
        ("grep", "fn open"),
        ("ls", "src"),
        ("shell", "cargo test"),
    ];
    for (index, (title, target)) in calls.into_iter().enumerate() {
        state.store.borrow_mut().absorb(Frame::Notification {
            method: "session/update".to_owned(),
            params: json!({"sessionId": "drive", "update": {
                "sessionUpdate": "tool_call",
                "toolCallId": format!("explore-{index}"),
                "title": title,
                "status": "completed",
                "rawInput": {"path": target, "pattern": target, "command": target},
            }}),
        });
    }
    state.refresh();
    settle(&mut app);
    snap(&mut app, "47-explored");
    let row = app
        .semantics_nodes()
        .into_iter()
        .find(|node| {
            node.value
                .as_deref()
                .is_some_and(|label| label.starts_with("Explored"))
        })
        .expect("the run shows as one row");
    click(&mut app, center(row.bounds));
    settle(&mut app);
    snap(&mut app, "48-explored-open");
}

#[test]
#[ignore = "writes captures for a person to look at"]
fn capture_what_kage_told_the_model() {
    let (mut app, state) = shell();
    let session = "01ARZ3NDEKTSV4RRFFQ69G5FAV";
    let texts = [
        "[goal] Work toward this goal: every test passes. Keep working.".to_owned(),
        "[plan mode on] Plan before changing anything.".to_owned(),
        format!(
            "<agent name=\"explore\" session=\"{session}\" state=\"completed\" \
             model=\"fake/small\" run_ms=\"42000\">\n## Found\n\n- `store.rs` holds the state\n\
             - the view reads it\n</agent>"
        ),
        format!(
            "<message from=\"kage\" session=\"{session}\">\nLook at the tests too.\n</message>"
        ),
        "shell ran `cargo test` in the session working directory; exit code 1:\n1 failed"
            .to_owned(),
    ];
    for text in texts {
        state.store.borrow_mut().absorb(Frame::Notification {
            method: "session/update".to_owned(),
            params: json!({"sessionId": "drive", "update": {
                "sessionUpdate": "user_message_chunk",
                "content": {"type": "text", "text": text},
            }}),
        });
    }
    let mut options = {
        let store = state.store.borrow();
        let session = store.active_session().expect("no session is open");
        json!(session.config_options)
    };
    options
        .as_array_mut()
        .expect("options are a list")
        .push(json!({
            "id": "goal", "name": "Goal", "type": "text", "options": [],
            "currentValue": "every test passes and the guide says how to run them on a \
                             machine without a network",
        }));
    state.store.borrow_mut().absorb(Frame::Notification {
        method: "session/update".to_owned(),
        params: json!({"sessionId": "drive", "update": {
            "sessionUpdate": "config_option_update", "configOptions": options,
        }}),
    });
    state.refresh();
    settle(&mut app);
    let row = app
        .semantics_nodes()
        .into_iter()
        .find(|node| {
            node.value
                .as_deref()
                .is_some_and(|label| label.starts_with("Agent explore"))
        })
        .expect("the report has a row");
    click(&mut app, center(row.bounds));
    settle(&mut app);
    snap(&mut app, "49-injected");
}

#[test]
#[ignore = "writes captures for a person to look at"]
fn capture_a_long_session() {
    let (mut app, state) = shell();
    for turn in 0..400 {
        for (kind, text) in [
            ("user_message_chunk", format!("Question {turn}")),
            ("agent_message_chunk", format!("Answer {turn}. ").repeat(8)),
        ] {
            state.store.borrow_mut().absorb(Frame::Notification {
                method: "session/update".to_owned(),
                params: json!({"sessionId": "drive", "update": {
                    "sessionUpdate": kind, "content": {"type": "text", "text": text}}}),
            });
        }
    }
    state.find_open.set(true);
    state.find_query.set("main.rs".to_owned());
    state.refresh();
    settle(&mut app);
    snap(&mut app, "52-long-session");
}

#[test]
#[ignore = "writes captures for a person to look at"]
fn capture_an_answer() {
    let (mut app, state) = shell();
    let answer = "The guide is in [the docs](https://example.com/guide), and the check is in \
        [store.rs](src/store.rs:12).\n\n```rust\nfn main() {\n    println!(\"hello\");\n}\n```\n\n\
        ```\nno language here\n```\n\n| Name | Count |\n| - | -: |\n| one | 1 |\n| two | 2 |\n";
    let image = BlobContent {
        data: base64::engine::general_purpose::STANDARD.encode(include_bytes!(
            "../assets/icons/hicolor/128x128/apps/kage.png"
        )),
        mime_type: "image/png".to_owned(),
        uri: None,
    };
    for (kind, content) in [
        (
            "user_message_chunk",
            json!({"type": "text", "text": "What does this logo show?"}),
        ),
        (
            "user_message_chunk",
            json!(ContentBlock::Image(image.clone())),
        ),
        (
            "agent_message_chunk",
            json!({"type": "text", "text": answer}),
        ),
    ] {
        state.store.borrow_mut().absorb(Frame::Notification {
            method: "session/update".to_owned(),
            params: json!({"sessionId": "drive", "update": {
                "sessionUpdate": kind, "content": content,
            }}),
        });
    }
    state.draft.set(Draft {
        images: vec![image],
        ..Draft::from("And this one?")
    });
    state.refresh();
    settle(&mut app);
    let cell = app
        .semantics_nodes()
        .into_iter()
        .find(|node| node.value.as_deref() == Some("two"))
        .expect("the table shows");
    let (x, y) = center(cell.bounds);
    app.handle_event(InputEvent::PointerMoved {
        pointer: smudge::core::input::Pointer::MOUSE,
        position: Point { x, y },
    });
    settle(&mut app);
    snap(&mut app, "51-answer");
}
