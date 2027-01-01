use std::io::{BufReader, Lines, PipeReader, PipeWriter};
use std::sync::Arc;

use kage_acp::acp::{ClientCapabilities, ContentBlock, ToolCall, ToolCallStatus, ToolKind};
use kage_client::wire::{ClientMeta, KageClientCapabilities};
use kage_client::{Client, Frame, TranscriptItem};
use kage_core::display::{
    Badge, Body, Count, Details, DiffLine, Display, Exit, Facts, FileDiff, Hunk, KeyValue,
    LineChange, ListItem, Target, Tone, TreeRow,
};
use kage_core::event::TOOL_CANCELLED_TEXT;
use kage_core::sync::lock;
use kage_core::{
    CancelFlag, Content, MAX_STRUCTURED_BYTES, MediaSource, Message, OutputLimits, Risk, Role,
    ThinkingSignature, TokenUsage, ToolCallId, ToolMedia, ToolOutput,
};
use kage_jsonrpc::Inbound;
use kage_loop::{AgentContext, LoopConfig, NoopHooks};
use kage_provider::ProviderEvent;
use kage_provider::testing::{MockProvider, user_msg};
use kage_tools::{Tool, ToolContext, ToolError, ToolRegistry};
use serde::Deserialize;
use serde_json::{Value, json};

use super::*;
use crate::engine::component_catalog::ToolId;
use crate::rpc::bridge::tests::held_bridge;
use crate::rpc::sessions::replay_updates;

const PNG: &str = "iVBORw0KGgoAAAANSUhEUg==";

/// The shared client on a pipe to a host, with every message the host
/// sent it.
struct Connection {
    client: Client,
    to_host: PipeWriter,
    from_host: Lines<BufReader<PipeReader>>,
    received: Vec<Value>,
}

impl Connection {
    /// Sends what the client queued and feeds it the host's messages
    /// until `done` holds. An error reply fails the test at once,
    /// because `done` might never hold after one.
    fn until(&mut self, done: impl Fn(&Client) -> bool) {
        for frame in self.client.take_outgoing() {
            writeln!(self.to_host, "{}", frame.to_value()).unwrap();
        }
        while !done(&self.client) {
            let line = self.from_host.next().expect("the host hung up").unwrap();
            let message: Value = serde_json::from_str(&line).unwrap();
            let frame = Frame::parse(&message).unwrap();
            assert!(
                !matches!(frame, Frame::Failure { .. }),
                "the host replied with an error {message}"
            );
            self.client.handle(frame);
            self.received.push(message);
        }
    }

    /// The displays of every tool call, in transcript order.
    fn shown(&self) -> Vec<Display> {
        let state = self.client.state();
        state.sessions["rehearsal"]
            .items
            .iter()
            .filter_map(|item| match item {
                TranscriptItem::ToolCall(call) => Some(state.displays(call)),
                _ => None,
            })
            .flatten()
            .collect()
    }

    /// Every session update as the host wrote it.
    fn updates(&self) -> Vec<Value> {
        self.received
            .iter()
            .filter(|message| message["method"] == "session/update")
            .map(|message| message["params"]["update"].clone())
            .collect()
    }

    /// The content of every announced tool call as the host wrote it.
    fn blocks(&self) -> Vec<Value> {
        self.updates()
            .into_iter()
            .filter(|update| update["sessionUpdate"] == "tool_call")
            .map(|update| update["content"].clone())
            .collect()
    }
}

/// Runs one prompt against a host that answers with `updates`, as a
/// client that offers display details of `version`.
fn rehearse(
    version: Option<u32>,
    updates: impl Fn(bool) -> Vec<SessionUpdate> + Send + Sync + 'static,
) -> Connection {
    let (host_reader, to_host) = std::io::pipe().unwrap();
    let (from_host, host_writer) = std::io::pipe().unwrap();
    std::thread::spawn(move || serve(BufReader::new(host_reader), host_writer, updates));
    let mut connection = Connection {
        client: Client::new(),
        to_host,
        from_host: BufReader::new(from_host).lines(),
        received: Vec::new(),
    };
    let meta = version.map(|version| ClientMeta {
        kage: Some(KageClientCapabilities {
            display: Some(Offer { version }),
            ..KageClientCapabilities::default()
        }),
    });
    let capabilities = ClientCapabilities {
        meta,
        ..ClientCapabilities::default()
    };
    connection.client.initialize(capabilities, None);
    connection.until(|client| client.state().capabilities.is_some());
    connection.client.new_session("/w", &[], None);
    connection.until(|client| client.state().session("rehearsal").is_some());
    let _ = connection
        .client
        .prompt("rehearsal", vec![ContentBlock::text("go")]);
    connection.until(|client| !client.state().sessions["rehearsal"].running);
    connection
}

/// The updates that announce each of `results` as a finished call.
fn prepared(results: Vec<Display>) -> impl Fn(bool) -> Vec<SessionUpdate> + Send + Sync {
    move |negotiated| {
        results
            .iter()
            .enumerate()
            .map(|(index, result)| {
                SessionUpdate::ToolCall(ToolCall {
                    tool_call_id: format!("result-{index}"),
                    title: "result".to_owned(),
                    name: None,
                    locations: None,
                    kind: ToolKind::Other,
                    status: ToolCallStatus::Completed,
                    content: vec![encode(result.clone(), negotiated)],
                    raw_input: None,
                    raw_output: None,
                    meta: None,
                })
            })
            .collect()
    }
}

fn facts() -> Facts {
    Facts {
        title: Some("Result".into()),
        target: Some(Target::Path {
            path: "src/main.rs".into(),
            line: Some(3),
        }),
        counts: vec![Count {
            label: "lines".into(),
            value: 2,
        }],
        badges: vec![Badge {
            label: "partial".into(),
            tone: Tone::Warning,
        }],
        exit: Some(Exit::Exited { code: 1 }),
    }
}

/// One result of every body kind, each with its own canonical text.
fn every_kind() -> Vec<Display> {
    let site = Target::Url {
        url: "https://example.invalid/".into(),
    };
    let line = |change, text: &str| DiffLine {
        change,
        text: text.into(),
    };
    let row = |depth, text: &str| TreeRow {
        depth,
        text: text.into(),
        target: None,
    };
    let bodies = [
        Body::Text {
            language: Some("rust".into()),
        },
        Body::Diff {
            files: vec![FileDiff {
                path: "new.rs".into(),
                old_path: Some("old.rs".into()),
                hunks: vec![Hunk {
                    old_start: 4,
                    new_start: 5,
                    lines: vec![
                        line(LineChange::Context, "same"),
                        line(LineChange::Removed, "before"),
                        line(LineChange::Added, "after"),
                    ],
                }],
            }],
        },
        Body::Run {
            command: "make check".into(),
            cwd: Some("/w".into()),
        },
        Body::List {
            items: vec![ListItem {
                text: "site".into(),
                target: Some(site),
            }],
        },
        Body::Table {
            columns: vec!["name".into(), "size".into()],
            rows: vec![vec!["a".into(), "1".into()], vec!["b".into(), "2".into()]],
        },
        Body::Tree {
            rows: vec![row(0, "src"), row(1, "main.rs")],
        },
        Body::Image(ToolMedia {
            mime: "image/png".into(),
            data: "aGk=".into(),
        }),
        Body::KeyValue {
            entries: vec![KeyValue::new("branch", "main")],
        },
    ];
    bodies
        .into_iter()
        .enumerate()
        .map(|(index, body)| Display {
            text: format!("  result {index}\n\tsecond line \u{2713}\n"),
            details: Some(Details {
                facts: facts(),
                body,
            }),
        })
        .collect()
}

#[test]
fn a_capable_client_receives_every_fact_and_body_kind() {
    let sent = every_kind();
    let connection = rehearse(Some(VERSION), prepared(sent.clone()));
    assert_eq!(connection.shown(), sent);
    for (block, display) in connection.blocks().iter().zip(&sent) {
        assert_eq!(block[0]["content"]["text"], display.text);
    }
}

#[test]
fn other_clients_receive_the_existing_plain_text_block() {
    let sent = every_kind();
    let plain: Vec<Value> = sent
        .iter()
        .map(|display| {
            json!([{
                "type": "content",
                "content": {"type": "text", "text": display.text},
            }])
        })
        .collect();
    let texts: Vec<Display> = sent
        .iter()
        .map(|display| Display {
            text: display.text.clone(),
            details: None,
        })
        .collect();
    for version in [None, Some(0), Some(2)] {
        let connection = rehearse(version, prepared(sent.clone()));
        assert_eq!(connection.blocks(), plain, "{version:?}");
        assert_eq!(connection.shown(), texts, "{version:?}");
    }
}

/// A call of a built-in tool, the output the tool wrote for it and the
/// details that output has. As a [`Tool`] it returns that output.
#[derive(Clone, Debug, Deserialize)]
struct Recorded {
    name: String,
    input: Value,
    output: ToolOutput,
    details: Value,
}

impl Tool for Recorded {
    fn name(&self) -> &str {
        &self.name
    }

    fn description(&self) -> &'static str {
        "returns a recorded output"
    }

    fn schema(&self) -> Value {
        json!({"type": "object"})
    }

    fn risk(&self) -> Risk {
        Risk::Read
    }

    fn execute(&self, _input: Value, _cx: &ToolContext<'_>) -> Result<ToolOutput, ToolError> {
        Ok(self.output.clone())
    }
}

/// At least one recorded call of every built-in tool.
fn recorded() -> Vec<Recorded> {
    let calls: Vec<Recorded> = serde_json::from_str(include_str!("tools.json")).unwrap();
    for tool in tool::TOOLS.iter() {
        assert!(
            calls.iter().any(|call| call.name == tool.name()),
            "{tool:?}"
        );
    }
    calls
}

/// The first recorded call of `tool`.
fn recorded_call(tool: ToolId) -> Recorded {
    recorded()
        .into_iter()
        .find(|call| call.name == tool.name())
        .unwrap()
}

/// Runs `call` through the agent loop, as [`dispatch_with`] does.
fn dispatch(call: &Recorded) -> (Vec<LoopEvent>, Value) {
    let tools = ToolRegistry::new().with(Arc::new(call.clone()));
    dispatch_with(&tools, &call.name, &call.input)
}

/// Runs a call of `name` through the agent loop over `tools`. Returns the
/// events the loop emitted and the content of the result message the
/// model then read.
fn dispatch_with(tools: &ToolRegistry, name: &str, input: &Value) -> (Vec<LoopEvent>, Value) {
    let id = ToolCallId::new("c1");
    let end = |stop_reason| {
        Ok(ProviderEvent::MessageEnd {
            stop_reason,
            usage: TokenUsage::default(),
        })
    };
    let provider = MockProvider::sequence(vec![
        vec![
            Ok(ProviderEvent::MessageStart),
            Ok(ProviderEvent::ToolCallStart {
                id: id.clone(),
                name: name.to_owned(),
            }),
            Ok(ProviderEvent::ToolCallEnd {
                id,
                input: input.clone(),
            }),
            end(kage_core::StopReason::ToolUse),
        ],
        vec![
            Ok(ProviderEvent::MessageStart),
            Ok(ProviderEvent::TextDelta {
                delta: "done".into(),
            }),
            end(kage_core::StopReason::EndTurn),
        ],
    ]);
    let workdir = tempfile::tempdir().unwrap();
    let mut cx = AgentContext::new("mock:m", "").with_workdir(workdir.path());
    cx.history.push(Arc::new(user_msg("go")));
    let mut events = Vec::new();
    kage_loop::run(
        &provider,
        tools,
        &mut cx,
        LoopConfig::default(),
        &mut NoopHooks,
        &CancelFlag::new(),
        |event| events.push(event),
    )
    .unwrap();
    let request = provider.last_request().unwrap();
    let result = request.messages.last().unwrap();
    (events, serde_json::to_value(&result.content).unwrap())
}

/// What the model read of `output` before results had displays.
fn model_content(output: &ToolOutput) -> Value {
    let mut content = vec![json!({
        "type": "tool_result_block",
        "call_id": "c1",
        "output": output.text,
        "is_error": output.is_error,
    })];
    content.extend(output.media.iter().map(|media| {
        let (kind, _) = media.mime.split_once('/').unwrap();
        json!({
            "type": kind,
            "source": {"kind": "base64", "data": media.data},
            "mime": media.mime,
        })
    }));
    Value::Array(content)
}

/// The connection of a client that offers `version` to a live run of
/// tools that kept their names.
fn live(version: Option<u32>, events: &[LoopEvent]) -> Connection {
    let events = events.to_vec();
    rehearse(version, move |negotiated| {
        live_updates(&events, &ToolRegistry::new(), negotiated)
    })
}

/// An answer to every prompt with the same `updates`.
fn always(updates: Vec<SessionUpdate>) -> impl Fn(bool) -> Vec<SessionUpdate> + Send + Sync {
    move |_| updates.clone()
}

/// The updates the bridge of the ordinary host sends for `events` of a
/// session that has `tools`.
fn ordinary(events: &[LoopEvent], tools: &ToolRegistry) -> Vec<Value> {
    let (_engine, mut bridge, session) = held_bridge();
    lock(&bridge.aliases).insert(session, Arc::new(tools.alias_map()));
    for event in events {
        bridge.handle(&Envelope {
            session,
            seq: 0,
            event: event.clone().into(),
        });
    }
    let held = lock(&bridge.held).remove(&session).unwrap();
    rehearse(None, always(held.updates)).updates()
}

/// The recording of `call` with its result and a last word after it.
fn timeline(call: &Recorded) -> Vec<TimelineItem> {
    let asked = Content::ToolCall {
        id: ToolCallId::new("c1"),
        name: call.name.clone(),
        input: call.input.clone(),
    };
    let result = serde_json::from_value(model_content(&call.output)).unwrap();
    let last = Content::Text {
        text: "done".into(),
    };
    [
        (Role::Assistant, vec![asked]),
        (Role::ToolResult, result),
        (Role::Assistant, vec![last]),
    ]
    .into_iter()
    .map(|(role, content)| TimelineItem::Message(Arc::new(Message::new(role, content, None))))
    .collect()
}

/// The updates of `connection` without the details beside the text.
fn without_details(connection: &Connection) -> Vec<Value> {
    let mut updates = connection.updates();
    for update in &mut updates {
        if let Some(block) = update
            .pointer_mut("/content/0")
            .and_then(Value::as_object_mut)
        {
            block.remove("_meta");
        }
    }
    updates
}

#[test]
fn every_built_in_tool_shows_what_its_real_output_means() {
    for call in recorded() {
        let (events, _) = dispatch(&call);
        let shown = live(Some(VERSION), &events).shown();
        assert_eq!(shown.len(), 1, "{}", call.name);
        assert_eq!(shown[0].text, call.output.text, "{}", call.name);
        assert_eq!(
            serde_json::to_value(&shown[0].details).unwrap(),
            call.details,
            "{}",
            call.name
        );
    }
}

#[test]
fn details_change_neither_the_model_input_nor_any_other_part_of_an_update() {
    for call in recorded() {
        let (events, model) = dispatch(&call);
        assert_eq!(model, model_content(&call.output), "{}", call.name);

        let ordinary = ordinary(&events, &ToolRegistry::new());
        assert!(
            ordinary.iter().any(|update| update["content"][0]["content"]
                == json!({"type": "text", "text": call.output.text})),
            "{}",
            call.name
        );
        for version in [None, Some(0), Some(2)] {
            let plain = live(version, &events);
            assert_eq!(plain.updates(), ordinary, "{} {version:?}", call.name);
        }
        let typed = live(Some(VERSION), &events);
        assert_ne!(typed.updates(), ordinary, "{}", call.name);
        assert_eq!(without_details(&typed), ordinary, "{}", call.name);
    }
}

#[test]
fn a_todo_write_is_followed_by_the_plan_it_stored() {
    let tools = kage_tools::builtin_registry();
    for (todos, plan, rows) in [
        (
            json!([{"title": "Build", "status": "done"}]),
            json!([{"content": "Build", "priority": "medium", "status": "completed"}]),
            json!([["done", "Build"]]),
        ),
        (json!([]), json!([]), json!([])),
    ] {
        let (events, _) = dispatch_with(&tools, "todo_list", &json!({"todos": todos}));
        let ordinary = ordinary(&events, &tools);
        let ended = ordinary
            .iter()
            .position(|update| update["status"] == "completed")
            .unwrap();
        assert_eq!(
            ordinary[ended + 1],
            json!({"sessionUpdate": "plan", "entries": plan})
        );
        assert_eq!(live(None, &events).updates(), ordinary);
        let typed = live(Some(VERSION), &events);
        assert_eq!(without_details(&typed), ordinary);
        let details = serde_json::to_value(&typed.shown()[0].details).unwrap();
        assert_eq!(details["body"]["rows"], rows);
        assert_eq!(
            details["facts"]["counts"][0],
            json!({"label": "tasks", "value": rows.as_array().unwrap().len()})
        );
    }

    let history = timeline(&recorded_call(ToolId::TodoList));
    for update in replayed_updates(&history, true) {
        assert!(!matches!(update, SessionUpdate::Plan(_)), "{update:?}");
    }
}

#[test]
fn a_renamed_tool_is_sent_as_the_ordinary_host_sends_it() {
    let failing = Recorded {
        input: json!({"command": "false"}),
        output: ToolOutput {
            structured: Some(json!({"exit_code": 1, "cwd": "/w"})),
            ..failed("(no output)\nexit: 1")
        },
        details: json!({
            "facts": {
                "title": "shell",
                "badges": [{"label": "failed", "tone": "error"}],
                "exit": {"state": "exited", "code": 1},
            },
            "body": {"kind": "run", "command": "false", "cwd": "/w"},
        }),
        ..recorded_call(ToolId::Shell)
    };
    for (call, advertised, kind, diffs) in [
        (failing, "run", "execute", 0),
        (recorded_call(ToolId::Edit), "revise", "edit", 1),
        (recorded_call(ToolId::Write), "create", "edit", 1),
    ] {
        let tools = ToolRegistry::new()
            .with(Arc::new(call.clone()))
            .rename(&call.name, advertised);
        let (mut events, model) = dispatch_with(&tools, advertised, &call.input);
        assert_eq!(model, model_content(&call.output), "{advertised}");
        let start = events
            .iter()
            .position(|event| matches!(event, LoopEvent::ToolCallStart { .. }))
            .unwrap();
        let streamed = LoopEvent::ToolCallArgsDelta {
            id: ToolCallId::new("c1"),
            name: advertised.to_owned(),
            input_partial: json!({}),
        };
        events.insert(start, streamed);

        let ordinary = ordinary(&events, &tools);
        let started = ordinary
            .iter()
            .find(|update| update["sessionUpdate"] == "tool_call")
            .unwrap();
        assert_eq!(started["title"], call.name);
        assert_eq!(started["name"], call.name);
        assert_eq!(started["kind"], kind);
        let sent = ordinary
            .iter()
            .filter_map(|update| update["content"].as_array())
            .flatten()
            .filter(|block| block["type"] == "diff")
            .count();
        assert_eq!(sent, diffs, "{advertised}");

        let plain = rehearse(None, always(live_updates(&events, &tools, false)));
        assert_eq!(plain.updates(), ordinary, "{advertised}");
        let typed = rehearse(Some(VERSION), always(live_updates(&events, &tools, true)));
        assert_eq!(without_details(&typed), ordinary, "{advertised}");
        let shown = typed.shown().remove(0);
        assert_eq!(shown.text, call.output.text, "{advertised}");
        let details = serde_json::to_value(shown.details).unwrap();
        assert_eq!(details, call.details, "{advertised}");
    }
}

#[test]
fn a_name_that_no_tool_is_known_by_shows_itself_and_the_text() {
    let call = Recorded {
        name: "run".into(),
        ..recorded_call(ToolId::Shell)
    };
    let (events, _) = dispatch(&call);
    for updates in [
        live_updates(&events, &ToolRegistry::new(), true),
        replayed_updates(&timeline(&call), true),
    ] {
        let shown = rehearse(Some(VERSION), always(updates)).shown().remove(0);
        assert_eq!(shown.text, call.output.text);
        assert_eq!(
            serde_json::to_value(shown.details).unwrap(),
            json!({"facts": {"title": "run"}, "body": {"kind": "text"}})
        );
    }
}

/// Every update that reaches a client over the real transport, which
/// ends the connection on a line that is too long.
fn delivered(updates: Vec<SessionUpdate>) -> Vec<Value> {
    let (host_reader, to_host) = std::io::pipe().unwrap();
    let (from_host, host_writer) = std::io::pipe().unwrap();
    let updates = always(updates);
    std::thread::spawn(move || serve(BufReader::new(host_reader), host_writer, updates));
    let (peer, inbound, _) = kage_jsonrpc::connect(BufReader::new(from_host), to_host);
    let offer = json!({"_meta": {"kage": {"display": {"version": VERSION}}}});
    let prompt = json!([{"type": "text", "text": "go"}]);
    for (method, params) in [
        (
            "initialize",
            json!({"protocolVersion": PROTOCOL_VERSION, "clientCapabilities": offer}),
        ),
        ("session/new", json!({"cwd": "/w", "mcpServers": []})),
        (
            "session/prompt",
            json!({"sessionId": "rehearsal", "prompt": prompt}),
        ),
    ] {
        peer.request(method, params).unwrap();
    }
    inbound
        .try_iter()
        .filter_map(|message| match message {
            Inbound::Notification { mut params, .. } => Some(params["update"].take()),
            Inbound::Request { .. } => None,
        })
        .collect()
}

#[test]
fn details_too_long_for_one_message_give_way_to_the_text() {
    let mut image = recorded_call(ToolId::Read);
    image.output.media = vec![ToolMedia {
        mime: "image/png".into(),
        data: format!("{}{}", &PNG[..20], "A".repeat(4 * 1024 * 1024 - 20)),
    }];
    let names: Vec<String> = (0..1_900).map(|n| format!("f{n}")).collect();
    let mut listing = recorded_call(ToolId::Find);
    listing.input["path"] = json!("dir/".repeat(1_150));
    listing.output.text = names.join("\n");
    listing.output.structured = Some(json!({"matches": names.len(), "truncated": false}));
    let counted = json!([{"label": "matches", "value": names.len()}]);

    for (call, counts) in [(image, None), (listing, Some(&counted))] {
        let (events, _) = dispatch(&call);
        let history = timeline(&call);
        let tools = ToolRegistry::new();
        for (plain, typed) in [
            (
                live_updates(&events, &tools, false),
                live_updates(&events, &tools, true),
            ),
            (
                replayed_updates(&history, false),
                replayed_updates(&history, true),
            ),
        ] {
            let plain = rehearse(None, always(plain)).updates();
            let connection = rehearse(Some(VERSION), always(typed.clone()));
            assert!(without_details(&connection) == plain, "{}", call.name);
            let delivered = delivered(typed);
            assert!(delivered == connection.updates(), "{}", call.name);
            assert!(
                delivered
                    .iter()
                    .any(|update| update["content"]["text"] == "done"),
                "{}",
                call.name
            );

            let shown = connection.shown().remove(0);
            assert_eq!(shown.text, call.output.text);
            let details = serde_json::to_value(shown.details).unwrap();
            assert_eq!(details["body"], json!({"kind": "text"}), "{}", call.name);
            assert_eq!(details["facts"].get("counts"), counts, "{}", call.name);
        }
    }
}

/// The details of `output` for a call of `name`, encoded.
fn details(name: &str, input: &Value, output: &ToolOutput) -> Value {
    let shown = tool::project(Some((name, input)), output);
    assert_eq!(shown.text, output.text);
    let details = shown.details.unwrap();
    assert_eq!(
        Details::from_record(&details.to_record()).as_ref(),
        Some(&details)
    );
    serde_json::to_value(details).unwrap()
}

fn failed(text: &str) -> ToolOutput {
    ToolOutput {
        is_error: true,
        text: text.into(),
        ..ToolOutput::default()
    }
}

/// The output of a call that worked. A null `structured` stands for none,
/// as in a replayed result.
fn wrote(text: &str, structured: Value) -> ToolOutput {
    ToolOutput {
        text: text.into(),
        structured: Some(structured).filter(|made| !made.is_null()),
        ..ToolOutput::default()
    }
}

#[test]
fn a_failed_call_claims_no_result() {
    for tool in tool::TOOLS.iter().copied() {
        let call = recorded_call(tool);
        let refused = failed("the call was refused");
        let kept = ToolOutput {
            is_error: true,
            text: "the call was refused".into(),
            ..call.output
        };
        let mut outputs = vec![refused];
        if tool != ToolId::Shell {
            outputs.push(kept);
        }
        for output in outputs {
            let shown = details(tool.name(), &call.input, &output);
            assert_eq!(shown["body"], json!({"kind": "text"}), "{tool:?}");
            assert_eq!(
                shown["facts"]["badges"],
                json!([{"label": "failed", "tone": "error"}]),
                "{tool:?}"
            );
            assert_eq!(shown["facts"].get("counts"), None, "{tool:?}");
            assert_eq!(shown["facts"].get("exit"), None, "{tool:?}");
        }

        let stopped = details(tool.name(), &call.input, &failed(TOOL_CANCELLED_TEXT));
        assert_eq!(stopped["body"], json!({"kind": "text"}), "{tool:?}");
        assert_eq!(
            stopped["facts"]["badges"],
            json!([{"label": "cancelled", "tone": "warning"}]),
            "{tool:?}"
        );
    }
}

#[test]
fn a_command_shows_only_the_ending_its_result_records() {
    let input = json!({"command": "make"});
    let ended = |text: &str, code: Option<Value>| {
        let output = ToolOutput {
            structured: code.map(|code| json!({"exit_code": code, "cwd": "/w"})),
            ..failed(text)
        };
        let shown = details("shell", &input, &output);
        assert_eq!(shown["body"]["command"], "make", "{text}");
        let facts = &shown["facts"];
        (facts["exit"].clone(), facts["badges"][0]["label"].clone())
    };
    assert_eq!(
        ended("stdout:\nbuilt\n\nexit: 0", Some(json!(0))),
        (Value::Null, json!("failed")),
        "a result that came after a cancel is no success"
    );
    assert_eq!(
        ended("(no output)\nexit: signal", Some(Value::Null)),
        (Value::Null, json!("ended by a signal"))
    );
    assert_eq!(
        ended("(no output)\nexit: 3", None),
        (json!({"state": "exited", "code": 3}), json!("failed"))
    );
    assert_eq!(
        ended("tool shell timed out after 50ms", None),
        (json!({"state": "timed_out"}), json!("failed"))
    );
}

#[test]
fn output_that_does_not_fit_its_tool_is_shown_as_text() {
    let agent = "<agent name=\"a\" session=\"01K62W8Q3T9V5M2C7X4B1N0R6S\" \
                 state=\"completed\">\nDone.\n</agent>";
    let swarm = format!(
        "completed: 2, failed: 0, cancelled: 0\n<swarm description=\"d\" item=\"a\">\n{agent}\n\
         </swarm>"
    );
    let short_hunk = json!({
        "path": "a",
        "replacements": 1,
        "diff": "--- a/a\n+++ b/a\n@@ -1,3 +1,2 @@\n-one\n+two\n",
    });
    for (name, text, structured) in [
        ("write", "wrote", json!({"path": "a", "bytes": "six"})),
        ("edit", "edited a (1 change)", short_hunk),
        ("shell", "no ending", Value::Null),
        ("grep", "a.rs:1:one\n(2 matches)\n", Value::Null),
        ("grep", "one\n(1 matches)\n", Value::Null),
        ("find", "a.rs", json!({"matches": 2})),
        ("ls", "f a.rs", json!({"count": 2})),
        ("ls", "x a.rs", Value::Null),
        ("web_fetch", "page", json!({"status": "ok"})),
        (
            "web_search",
            "1. One",
            json!({"results": [{"title": "One"}]}),
        ),
        (
            "todo_list",
            "Current todo list:\n  [x] Plan",
            json!([{"title": "Plan"}, {"title": "Build"}]),
        ),
        ("agent", "Agent started.", Value::Null),
        ("swarm", swarm.as_str(), Value::Null),
        (
            "ask_user_question",
            "The user answered:\n- Else?: No",
            Value::Null,
        ),
        ("generate_speech", "Made it.", json!({"model": null})),
        ("mcp_resource", "`srv` lists no resources.", Value::Null),
    ] {
        let input = json!({"command": "make", "questions": [{"question": "Where?"}]});
        let shown = details(name, &input, &wrote(text, structured));
        assert_eq!(shown["body"], json!({"kind": "text"}), "{name} {text}");
        assert_eq!(shown["facts"].get("counts"), None, "{name} {text}");
    }
}

#[test]
fn a_match_that_reads_in_two_ways_stays_whole_and_names_no_place() {
    let input = json!({"pattern": "needle", "path": "src"});
    for found in [
        "test:27:data.txt:1:needle",
        "a.rs:1:see b.rs:2:needle",
        "a.rs:99999999999:needle",
    ] {
        for structured in [json!({"matches": 1, "truncated": false}), Value::Null] {
            let output = wrote(&format!("{found}\n(1 matches)\n"), structured);
            let shown = details("grep", &input, &output);
            assert_eq!(shown["body"]["items"], json!([{"text": found}]));
        }
    }
}

/// The tools write the last line of a list that stopped early, and it is
/// read back here as the badge, never as one of the results.
#[test]
fn a_search_that_stopped_early_lists_what_it_found() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("a.rs"), "one\none\n").unwrap();
    std::fs::write(dir.path().join("b.rs"), "one\n").unwrap();
    let config =
        "tools.grep.max_matches = 1\ntools.find.max_entries = 1\ntools.ls.max_entries = 1\n";
    let config = kage_core::Config::parse(config).unwrap();
    let registry = kage_tools::configured_registry(&config.tools, &config.shell);
    let cancel = kage_core::CancelFlag::new();
    let cx = kage_tools::ToolContext::new(dir.path(), &cancel);
    for (name, rows) in [("grep", "items"), ("find", "items"), ("ls", "rows")] {
        let input = json!({"pattern": if name == "grep" { "one" } else { "*.rs" }});
        let output = registry
            .get(name)
            .unwrap()
            .execute(input.clone(), &cx)
            .unwrap();
        for structured in [output.structured.clone(), None] {
            if name == "find" && structured.is_none() {
                continue;
            }
            let output = ToolOutput {
                structured,
                ..output.clone()
            };
            let shown = details(name, &input, &output);
            let listed = shown["body"][rows].as_array().unwrap();
            assert_eq!(listed.len(), 1, "{name}: {shown}");
            assert_eq!(shown["facts"]["badges"][0]["label"], "truncated", "{name}");
        }
    }
}

#[test]
fn a_file_named_like_a_marker_is_still_a_file() {
    let note = "[Stopped at 1 entries, and there are more. Narrow the pattern or the path.]";
    let cut = format!("a.rs\n{note}");
    let named = |name: &str| json!([{"text": name, "target": {"kind": "path", "path": name}}]);
    let whole = |count: u64| json!({"matches": count, "count": count, "truncated": false});
    let partial = json!({"matches": 1, "truncated": true});
    for (text, structured, items, badge) in [
        ("(no matches)", whole(1), named("(no matches)"), None),
        ("(no matches)", whole(0), json!([]), None),
        (note, whole(1), named(note), None),
        (cut.as_str(), partial, named("a.rs"), Some("truncated")),
    ] {
        let shown = details("find", &json!({}), &wrote(text, structured));
        assert_eq!(shown["body"]["items"], items, "{text}");
        let count = items.as_array().unwrap().len();
        assert_eq!(shown["facts"]["counts"][0]["value"], count, "{text}");
        let label = shown["facts"]["badges"][0]["label"].as_str();
        assert_eq!(label, badge, "{text}");
    }
    for text in ["(no matches)", note, &cut] {
        let shown = details("find", &json!({}), &wrote(text, Value::Null));
        assert_eq!(shown["body"], json!({"kind": "text"}), "{text}");
        assert_eq!(shown["facts"].get("counts"), None, "{text}");
    }

    let listed = format!("f (empty)\n{note}");
    let partial = json!({"count": 1, "truncated": true});
    for (text, structured, rows) in [
        ("(empty)", whole(0), json!([])),
        ("(empty)", Value::Null, json!([])),
        ("f (empty)", whole(1), json!([["file", "(empty)"]])),
        (listed.as_str(), partial, json!([["file", "(empty)"]])),
        (listed.as_str(), Value::Null, json!([["file", "(empty)"]])),
    ] {
        let shown = details("ls", &json!({}), &wrote(text, structured));
        assert_eq!(shown["body"]["rows"], rows, "{text}");
    }
}

#[test]
fn a_path_is_shown_exactly_as_the_tool_reads_it() {
    let target = |name: &str, input: Value, output: &ToolOutput| {
        details(name, &input, output)["facts"]["target"].clone()
    };
    let text = wrote("hello", Value::Null);
    assert_eq!(
        target("read", json!({"path": "null", "start_line": 2}), &text),
        json!({"kind": "path", "path": "null", "line": 2})
    );
    let image = ToolOutput {
        media: vec![ToolMedia {
            mime: "image/png".into(),
            data: PNG.into(),
        }],
        ..text
    };
    assert_eq!(
        target("read", json!({"path": "a.png", "start_line": 2}), &image),
        json!({"kind": "path", "path": "a.png"})
    );

    let found = wrote("found", json!({"matches": 1, "truncated": false}));
    for (path, joined) in [
        (" null ", " null /found"),
        ("null", "found"),
        ("", "found"),
        ("src/", "src/found"),
    ] {
        let shown = details("find", &json!({"path": path}), &found);
        let target = &shown["body"]["items"][0]["target"]["path"];
        assert_eq!(target, joined, "{path:?}");
        let searched = shown["facts"]["target"]["path"].as_str();
        assert_eq!(searched.is_some(), joined != "found", "{path:?}");
    }
}

#[test]
fn a_task_is_never_read_out_of_the_title_of_another() {
    let todos = json!([{"title": "Build\n  [x] then test", "status": "pending"}]);
    let input = json!({"todos": todos});
    let text = "Todo list updated.\nCurrent todo list:\n  [ ] Build\n  [x] then test";
    for structured in [todos, Value::Null] {
        let shown = details("todo_list", &input, &wrote(text, structured));
        assert_eq!(
            shown["body"]["rows"],
            json!([["pending", "Build\n  [x] then test"]])
        );
        assert_eq!(
            shown["facts"]["counts"],
            json!([{"label": "tasks", "value": 1}, {"label": "done", "value": 0}])
        );
    }
    for input in [
        json!({}),
        json!({"todos": [{"title": "Build", "status": "pending"}]}),
    ] {
        let shown = details("todo_list", &input, &wrote(text, Value::Null));
        assert_eq!(shown["body"], json!({"kind": "text"}));
        assert_eq!(shown["facts"].get("counts"), None);
    }
}

#[test]
fn text_that_can_be_split_in_two_ways_is_not_split() {
    let input = json!({"questions": [{"question": "A"}, {"question": "B"}]});
    let answers = "The user answered:\n- A: one\n- B: embedded\n- B: two";
    let shown = details("ask_user_question", &input, &wrote(answers, Value::Null));
    assert_eq!(shown["body"], json!({"kind": "text"}));

    let report = |state: &str| {
        format!(
            "<agent name=\"a\" session=\"01K62W8Q3T9V5M2C7X4B1N0R6S\" state=\"{state}\">\n\
             Done.\n</agent>"
        )
    };
    let both = format!("{}\n\n{}", report("completed"), report("failed"));
    let swarm = format!(
        "completed: 1, failed: 0, cancelled: 0\n<swarm description=\"d\" item=\"a\">\n{both}\n\
         </swarm>"
    );
    for (name, text) in [("agent", both), ("swarm", swarm)] {
        let shown = details(name, &json!({}), &wrote(&text, Value::Null));
        assert_eq!(shown["body"], json!({"kind": "text"}), "{name}");
        assert_eq!(shown["facts"].get("badges"), None, "{name}");
    }
}

#[test]
fn a_file_that_holds_the_words_of_a_cut_is_not_called_cut() {
    let text = "hello\n\n[... truncated: showed zero bytes ...]";
    let shown = details("read", &json!({"path": "a"}), &wrote(text, Value::Null));
    assert_eq!(shown["facts"].get("badges"), None);
}

#[test]
fn a_tool_kage_does_not_know_shows_its_name_and_text() {
    let output = ToolOutput {
        text: " d sub\n".into(),
        structured: Some(json!({"exit_code": 0, "diff": "x"})),
        ..ToolOutput::default()
    };
    for (name, title) in [
        ("srv__ls", "srv.ls"),
        ("deploy", "deploy"),
        ("Read", "Read"),
    ] {
        assert_eq!(
            details(name, &json!({"path": "a"}), &output),
            json!({"facts": {"title": title}, "body": {"kind": "text"}})
        );
    }
    let orphan = tool::project(None, &output);
    assert_eq!(orphan, Display::prose(" d sub\n", None, Facts::default()));
}

#[test]
fn only_a_single_real_image_becomes_an_image_body() {
    let media = |mime: &str, data: &str| ToolMedia {
        mime: mime.into(),
        data: data.into(),
    };
    let png = media("image/png", PNG);
    for (media, kind) in [
        (vec![png.clone()], "image"),
        (vec![png.clone(), png], "text"),
        (vec![media("image/png", "aGVsbG8gd29ybGQ=")], "text"),
        (vec![media("application/pdf", PNG)], "text"),
        (vec![media("audio/mpeg", "SUQzBAAAAAAA")], "text"),
    ] {
        let output = ToolOutput {
            text: "a.png is an image (image/png, 16 B).".into(),
            media,
            ..ToolOutput::default()
        };
        for name in ["read", "generate_image", "edit_image"] {
            let shown = details(name, &json!({"path": "a.png"}), &output);
            assert_eq!(shown["body"]["kind"], kind, "{name} {:?}", output.media);
        }
    }
}

#[test]
fn details_do_not_restore_what_the_loop_cut() {
    let limits = OutputLimits::default();
    let lines = limits.lines + 100;
    let long = Recorded {
        output: ToolOutput {
            text: vec!["a.rs"; lines].join("\n"),
            structured: Some(json!({"matches": lines, "truncated": false})),
            ..ToolOutput::default()
        },
        ..recorded_call(ToolId::Find)
    };
    let mut wide = recorded_call(ToolId::Edit);
    wide.output.structured = Some(json!({
        "path": "src/a.rs",
        "replacements": 1,
        "diff": "x".repeat(MAX_STRUCTURED_BYTES),
    }));
    for call in [long, wide] {
        let (events, model) = dispatch(&call);
        let shown = live(Some(VERSION), &events).shown().remove(0);
        assert_eq!(model[0]["output"], shown.text, "{}", call.name);
        assert_ne!(shown.text, call.output.text, "{}", call.name);
        assert!(limits.fit(&shown.text), "{}", call.name);
        let details = serde_json::to_value(shown.details).unwrap();
        assert_eq!(details["body"], json!({"kind": "text"}), "{}", call.name);
        assert_eq!(
            details["facts"]["badges"],
            json!([{"label": "output omitted", "tone": "warning"}]),
            "{}",
            call.name
        );
    }
}

/// The lines of a session file from before results had displays. It
/// holds every recorded call with its result, then a compaction.
fn old_session(calls: &[Recorded]) -> String {
    use std::fmt::Write as _;

    let id = |n: usize| format!("01K62W8Q3T9V5M2C7X4B1N0R{n:02}");
    let ts = "2026-01-01T00:00:00Z";
    let mut lines = vec![json!({
        "type": "header",
        "version": 1,
        "session": id(99),
        "id": id(98),
        "ts": ts,
        "cwd": "/w",
        "model": "mock/m",
        "system_prompt": "",
    })];
    let mut say = |role: &str, content: Value| {
        let id = id(lines.len());
        lines.push(json!({
            "type": "message",
            "id": id,
            "ts": ts,
            "message": {"role": role, "content": content, "id": id, "parent": null, "ts": ts},
        }));
    };
    say("user", json!([{"type": "text", "text": "go"}]));
    for (n, call) in calls.iter().enumerate() {
        let call_id = format!("c{n}");
        let mut result = model_content(&call.output);
        result[0]["call_id"] = json!(call_id);
        say(
            "assistant",
            json!([{
                "type": "tool_call",
                "id": call_id,
                "name": call.name,
                "input": call.input,
            }]),
        );
        say("tool_result", result);
    }
    say("assistant", json!([{"type": "text", "text": "Done."}]));
    lines.push(json!({
        "type": "compaction",
        "id": id(97),
        "ts": ts,
        "kept": 1,
        "summarized": 2,
        "summary": "Earlier.",
    }));
    let mut file = String::new();
    for line in lines {
        writeln!(file, "{line}").unwrap();
    }
    file
}

/// The body a result of `tool` has when only its call, text and media
/// were kept.
fn kind_from_history(tool: ToolId) -> &'static str {
    match tool {
        ToolId::Read
        | ToolId::Write
        | ToolId::Edit
        | ToolId::WebFetch
        | ToolId::WebSearch
        | ToolId::SendMessage
        | ToolId::ExitPlan
        | ToolId::GenerateSpeech
        | ToolId::GenerateMusic => "text",
        ToolId::Shell => "run",
        ToolId::Grep | ToolId::Find => "list",
        ToolId::Ls | ToolId::TodoList | ToolId::Swarm => "table",
        ToolId::Agent | ToolId::AskUserQuestion => "key_value",
        ToolId::GenerateImage | ToolId::EditImage => "image",
        ToolId::McpResource => "tree",
    }
}

#[test]
fn an_old_session_loads_and_shows_what_it_kept() {
    let calls = recorded();
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("old.jsonl");
    std::fs::write(&path, old_session(&calls)).unwrap();
    let timeline = kage_session::replay(&path).unwrap().timeline;

    let kept = timeline.clone();
    let ordinary = rehearse(None, move |_| replay_updates(&kept, None)).updates();
    let kept = timeline.clone();
    let plain = rehearse(None, move |negotiated| replayed_updates(&kept, negotiated));
    assert_eq!(plain.updates(), ordinary);
    let typed = rehearse(Some(VERSION), move |negotiated| {
        replayed_updates(&timeline, negotiated)
    });
    assert_eq!(without_details(&typed), ordinary);

    let shown = typed.shown();
    assert_eq!(shown.len(), calls.len());
    for (shown, call) in shown.iter().zip(&calls) {
        assert_eq!(shown.text, call.output.text, "{}", call.name);
        let tool = tool::TOOLS.iter().find(|tool| tool.name() == call.name);
        let details = serde_json::to_value(&shown.details).unwrap();
        assert_eq!(
            details["body"]["kind"],
            kind_from_history(*tool.unwrap()),
            "{}",
            call.name
        );
        if call.name == "shell" {
            assert_eq!(details["facts"]["exit"], call.details["facts"]["exit"]);
        }
    }
}

/// One block of every kind a message holds.
fn every_content() -> [Content; 7] {
    [
        Content::Text {
            text: " said\n".into(),
        },
        Content::Thinking {
            text: "hm\n".into(),
            signature: Some(ThinkingSignature {
                model: "mock/m".into(),
                data: "opaque-signature".into(),
                redacted: false,
            }),
            duration_ms: Some(40),
        },
        Content::Image {
            source: MediaSource::Base64 { data: PNG.into() },
            mime: "image/png".into(),
        },
        Content::Audio {
            source: MediaSource::Base64 {
                data: "SUQzBAAAAAAA".into(),
            },
            mime: "audio/mpeg".into(),
        },
        Content::ToolCall {
            id: ToolCallId::new("c1"),
            name: "read".into(),
            input: json!({"path": "a"}),
        },
        Content::ToolResultBlock {
            call_id: ToolCallId::new("c2"),
            output: "a result without its call".into(),
            is_error: false,
        },
        Content::Custom {
            kind: "plugin:notes".into(),
            data: json!({"note": "opaque-data"}),
        },
    ]
}

/// The text and body kind a client shows for `content` alone.
fn shown_alone(role: Role, content: Content) -> Vec<(String, Value)> {
    let message = Message::new(role, vec![content], None);
    let timeline = vec![TimelineItem::Message(Arc::new(message))];
    let connection = rehearse(Some(VERSION), move |negotiated| {
        replayed_updates(&timeline, negotiated)
    });
    let wire = json!(connection.received).to_string();
    assert!(!wire.contains("opaque"), "{wire}");
    let state = connection.client.state();
    let items = &state.sessions["rehearsal"].items;
    items
        .iter()
        .flat_map(|item| state.transcript_displays(item))
        .skip(1)
        .map(|display| {
            let details = serde_json::to_value(display.details).unwrap();
            (display.text, details["body"]["kind"].clone())
        })
        .collect()
}

#[test]
fn every_content_block_reaches_the_client_without_opaque_data() {
    for content in every_content() {
        let expected = match &content {
            Content::Text { .. } => Some((" said\n", "text")),
            Content::Thinking { .. } => Some(("hm\n", "text")),
            Content::Image { .. } => Some(("[image/png]", "image")),
            Content::Audio { .. } => Some(("[audio/mpeg]", "text")),
            Content::ToolCall { .. } => Some(("read", "text")),
            Content::ToolResultBlock { .. } | Content::Custom { .. } => None,
        };
        let expected: Vec<(String, Value)> = expected
            .into_iter()
            .map(|(text, kind)| (text.to_owned(), json!(kind)))
            .collect();
        if matches!(
            content,
            Content::Text { .. } | Content::Image { .. } | Content::Audio { .. }
        ) {
            assert_eq!(shown_alone(Role::User, content.clone()), expected);
        }
        assert_eq!(shown_alone(Role::Assistant, content), expected);
    }
}
