//! Golden transcript replays and the steering gate.
//!
//! Each fixture is one connection's incoming frames in order, taken
//! from the flows `kage rpc` produces: a fix with tool calls, a
//! permission round trip, a cancel while asked, a run with
//! subagents, and a run that fails mid-turn. The tests drive a [`Client`] the way a host would,
//! sending the commands and feeding every fixture line, then assert
//! the state the replay left behind.

use std::fs;
use std::path::{Path, PathBuf};

use kage_acp_wire::{
    ClientCapabilities, ContentBlock, FsEntry, FsKind, FsListResult, FsOp, FsResult,
    RequestPermissionRequest, SessionNotification, StopReason, ToolCallStatus,
};
use kage_client::{
    Change, Client, Frame, PermissionDecision, PromptOutcome, RequestId, SteerError, TranscriptItem,
};

const PARENT: &str = "01KA5C0D1NG000000000000000";
const CHILD: &str = "01KA5C0D1NG000000000000001";

/// The numeric id fixtures answer and assert under.
fn n(id: u64) -> RequestId {
    RequestId::Number(id)
}

/// The fixtures directory of this crate.
fn fixtures() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests")
        .join("fixtures")
}

/// The transcript after the prompt this client sent, which comes
/// first: the agent echoes a prompt only to the other clients, so the
/// client records its own.
fn own_prompt(items: &[TranscriptItem]) -> &[TranscriptItem] {
    assert!(
        matches!(
            items.first(),
            Some(TranscriptItem::User { steered: false, .. })
        ),
        "the own prompt comes first: {items:#?}"
    );
    &items[1..]
}

/// The parsed frames of one fixture, in file order.
fn fixture(name: &str) -> Vec<Frame> {
    let text = fs::read_to_string(fixtures().join(name)).unwrap();
    text.lines()
        .filter(|line| !line.trim().is_empty())
        .map(|line| {
            let value: serde_json::Value = serde_json::from_str(line).unwrap();
            Frame::parse(&value).unwrap_or_else(|| panic!("unparseable line in {name}: {line}"))
        })
        .collect()
}

/// Feeds every frame and collects the changes in order.
fn drive(client: &mut Client, frames: &[Frame]) -> Vec<Change> {
    frames
        .iter()
        .flat_map(|frame| client.handle(frame.clone()))
        .collect()
}

fn text(message: &str) -> Vec<ContentBlock> {
    vec![ContentBlock::text(message)]
}

/// An `initialize` answer the gate tests build to measure: with or
/// without the steering capability.
fn init_result(steer: bool) -> Frame {
    Frame::Success {
        id: n(1),
        result: serde_json::json!({
            "protocolVersion": 1,
            "agentCapabilities": {"loadSession": true, "steer": steer},
        }),
    }
}

fn new_result(id: u64, session: &str) -> Frame {
    Frame::Success {
        id: n(id),
        result: serde_json::json!({"sessionId": session}),
    }
}

fn stop(id: u64, reason: &str) -> Frame {
    Frame::Success {
        id: n(id),
        result: serde_json::json!({"stopReason": reason}),
    }
}

/// A client through the handshake with one open session "s1", as the
/// gate tests start.
fn connected(steer: bool) -> Client {
    let mut client = Client::new();
    client.initialize(ClientCapabilities::default(), None);
    let _ = client.take_outgoing();
    client.handle(init_result(steer));
    client.new_session("/w", &[], None);
    let _ = client.take_outgoing();
    client.handle(new_result(2, "s1"));
    client
}

#[test]
fn every_fixture_line_parses_against_the_wire_types() {
    for name in [
        "fix-tools.jsonl",
        "approval.jsonl",
        "cancel.jsonl",
        "subagents.jsonl",
        "error.jsonl",
    ] {
        for frame in fixture(name) {
            match frame {
                Frame::Notification { method, params } => match method.as_str() {
                    "session/update" => {
                        let note: SessionNotification = serde_json::from_value(params).unwrap();
                        assert!(!note.session_id.is_empty(), "{name}");
                    }
                    "$/cancel_request" => {
                        assert!(
                            params
                                .get("requestId")
                                .and_then(serde_json::Value::as_u64)
                                .is_some(),
                            "{name}"
                        );
                    }
                    other => panic!("{name} carries an unexpected notification: {other}"),
                },
                Frame::Request { method, params, .. } => {
                    assert_eq!(method, "session/request_permission", "{name}");
                    let ask: RequestPermissionRequest = serde_json::from_value(params).unwrap();
                    assert_eq!(ask.options.len(), 3, "{name}");
                }
                Frame::Success { result, .. } => {
                    let object = result.as_object().unwrap();
                    assert!(
                        object.contains_key("sessionId")
                            || object.contains_key("stopReason")
                            || object.contains_key("protocolVersion"),
                        "{name}"
                    );
                }
                Frame::Failure { id, error } => {
                    assert_eq!(id, n(3), "{name}");
                    assert_eq!(error.code, -32603, "{name}");
                    assert!(!error.message.is_empty(), "{name}");
                }
            }
        }
    }
}

/// The reason of a turn end item, or `None` for any other item.
fn turn_reason(item: &TranscriptItem) -> Option<kage_acp_wire::TurnReason> {
    match item {
        TranscriptItem::TurnEnd { reason, .. } => *reason,
        _ => None,
    }
}

/// The ten items the fix fixture's prompt leaves in the transcript.
fn assert_fix_items(items: &[TranscriptItem]) {
    assert_eq!(items.len(), 10, "{items:#?}");
    let read = match &items[0] {
        TranscriptItem::ToolCall(call) => call,
        other => panic!("expected the read, got {other:?}"),
    };
    assert_eq!(read.title, "read");
    assert_eq!(read.status, ToolCallStatus::Completed);
    assert_eq!(read.input, Some(serde_json::json!({"path": "src/main.rs"})));
    assert!(read.text().starts_with("fn main()"));
    assert_eq!(
        turn_reason(&items[1]),
        Some(kage_acp_wire::TurnReason::ToolCalls)
    );
    assert_eq!(
        match &items[2] {
            TranscriptItem::Thinking { text, .. } => text.as_str(),
            other => panic!("expected thinking, got {other:?}"),
        },
        "The read confirms main dereferences an Option, so the fix is a match."
    );
    assert_eq!(
        match &items[3] {
            TranscriptItem::Assistant { text } => text.as_str(),
            other => panic!("expected an assistant message, got {other:?}"),
        },
        "Adding a match on the Option before printing."
    );
    let edit = match &items[4] {
        TranscriptItem::ToolCall(call) => call,
        other => panic!("expected the edit, got {other:?}"),
    };
    assert_eq!(edit.status, ToolCallStatus::Completed);
    assert_eq!(edit.text(), "patched src/main.rs");
    assert!(matches!(&items[5], TranscriptItem::ToolCall(_)));
    let plan = match &items[6] {
        TranscriptItem::Plan { entries } => entries,
        other => panic!("expected the plan, got {other:?}"),
    };
    assert_eq!(plan.len(), 3);
    assert_eq!(plan[1]["status"], "in_progress");
    assert!(matches!(&items[7], TranscriptItem::TurnEnd { .. }));
    assert_eq!(
        match &items[8] {
            TranscriptItem::Assistant { text } => text.as_str(),
            other => panic!("expected an assistant message, got {other:?}"),
        },
        "The null check is in; cargo test passes."
    );
    assert_eq!(
        turn_reason(&items[9]),
        Some(kage_acp_wire::TurnReason::NoToolCalls)
    );
}

#[test]
fn the_fix_fixture_replays_to_the_asserted_state() {
    let frames = fixture("fix-tools.jsonl");
    let mut client = Client::new();
    client.initialize(ClientCapabilities::default(), None);
    client.new_session("/w", &[], None);
    let _ = client.take_outgoing();
    let mut changes = drive(&mut client, &frames[..2]);

    let outcome = client.prompt(PARENT, text("fix the null check"));
    assert_eq!(outcome, PromptOutcome::Sent { request_id: 3 });
    let _ = client.take_outgoing();
    assert!(client.state().session(PARENT).unwrap().running);
    changes.extend(drive(&mut client, &frames[2..]));

    let transcript = changes
        .iter()
        .filter(|change| **change == Change::Transcript { id: PARENT.into() })
        .count();

    let state = client.state();
    assert_eq!(state.protocol_version, Some(1));
    let agent = state.agent.as_ref().unwrap();
    assert_eq!(agent.name, "kage");
    assert!(state.steer_available());

    let session = state.session(PARENT).unwrap();
    assert!(session.opened);
    assert_eq!(session.cwd.as_deref(), Some("/w"));
    assert_eq!(
        session.title.as_deref(),
        Some("Fix the null dereference in main")
    );
    assert_eq!(session.last_stop, Some(StopReason::EndTurn));
    assert!(!session.running);
    assert!(!session.in_turn);
    assert_eq!(session.config_options.len(), 3);
    assert_eq!(
        session.config_options[0].current_value,
        "zai-coding-plan/glm-4.7"
    );
    assert_eq!((session.usage.used, session.usage.size), (12480, 200_000));
    let tokens = session
        .usage
        .tokens
        .expect("the update carries kage's totals");
    assert_eq!(
        (
            tokens.input,
            tokens.output,
            tokens.cache_read,
            tokens.cache_write
        ),
        (3120, 860, 8400, 1100)
    );

    assert_fix_items(own_prompt(&session.items));
    assert_eq!(session.plan.as_ref().unwrap().len(), 3);
    assert!(client.take_outgoing().is_empty());
    // The fixture drives exactly fifteen transcript notifications; a
    // duplicate report would inflate this count.
    assert_eq!(
        transcript, 15,
        "every transcript move is reported exactly once"
    );
}

#[test]
fn the_approval_fixture_round_trips_a_permission_ask() {
    let frames = fixture("approval.jsonl");
    let mut client = Client::new();
    client.initialize(ClientCapabilities::default(), None);
    client.new_session("/w", &[], None);
    let _ = client.take_outgoing();
    drive(&mut client, &frames[..2]);
    let outcome = client.prompt(PARENT, text("run the tests"));
    assert_eq!(outcome, PromptOutcome::Sent { request_id: 3 });

    let mut changes = drive(&mut client, &frames[2..5]);
    assert!(
        changes.contains(&Change::Permission { id: PARENT.into() }),
        "{changes:?}"
    );
    let session = client.state().session(PARENT).unwrap();
    assert_eq!(session.permissions.len(), 1);
    let ask = &session.permissions[0];
    assert_eq!(ask.request_id, n(101));
    assert_eq!(ask.tool_call.title.as_deref(), Some("shell"));
    assert_eq!(
        ask.option_of(kage_acp_wire::PermissionOptionKind::AllowOnce),
        Some("allow")
    );

    assert_eq!(
        client.reply_permission(PARENT, n(101), &PermissionDecision::Allow),
        vec![
            Change::Permission { id: PARENT.into() },
            Change::Transcript { id: PARENT.into() },
        ],
        "the reply closes the ask and records the decision"
    );
    let outgoing = client.take_outgoing();
    assert_eq!(
        outgoing.last(),
        Some(&Frame::Success {
            id: n(101),
            result: serde_json::json!({"outcome": {"outcome": "selected", "optionId": "allow"}}),
        })
    );
    assert!(
        client
            .state()
            .session(PARENT)
            .unwrap()
            .permissions
            .is_empty()
    );
    {
        let session = client.state().session(PARENT).unwrap();
        assert!(
            matches!(
                &own_prompt(&session.items)[1],
                TranscriptItem::Decision {
                    subject,
                    label,
                    allowed: true,
                    feedback: None,
                } if subject == "cargo test" && label == "Allow shell"
            ),
            "the reply appended the decision record: {:?}",
            own_prompt(&session.items)[1]
        );
    }

    changes.extend(drive(&mut client, &frames[5..]));
    let session = client.state().session(PARENT).unwrap();
    assert_eq!(session.title.as_deref(), Some("cargo test green"));
    assert_eq!(session.last_stop, Some(StopReason::EndTurn));
    let call = match &own_prompt(&session.items)[0] {
        TranscriptItem::ToolCall(call) => call,
        other => panic!("expected the shell call, got {other:?}"),
    };
    assert_eq!(call.status, ToolCallStatus::Completed);
    assert!(
        call.text()
            .ends_with("test result: ok. 12 passed; 0 failed")
    );
    assert_eq!(call.raw_output, Some(serde_json::json!({"exit_code": 0})));
    assert!(matches!(
        own_prompt(&session.items)[2],
        TranscriptItem::TurnEnd { .. }
    ));
}

#[test]
fn the_cancel_fixture_withdraws_the_ask_and_ends_cancelled() {
    let frames = fixture("cancel.jsonl");
    let mut client = Client::new();
    client.initialize(ClientCapabilities::default(), None);
    client.new_session("/w", &[], None);
    let _ = client.take_outgoing();
    drive(&mut client, &frames[..2]);
    let outcome = client.prompt(PARENT, text("build it"));
    assert_eq!(outcome, PromptOutcome::Sent { request_id: 3 });

    let changes = drive(&mut client, &frames[2..6]);
    assert!(changes.contains(&Change::Permission { id: PARENT.into() }));
    assert!(
        changes.contains(&Change::AnsweredElsewhere {
            id: PARENT.into(),
            request_id: n(101),
        }),
        "the withdraw names the ask that closed: {changes:?}"
    );
    let session = client.state().session(PARENT).unwrap();
    assert!(
        session.permissions.is_empty(),
        "the withdraw emptied the ask queue"
    );
    assert_eq!(
        match &own_prompt(&session.items)[0] {
            TranscriptItem::ToolCall(call) => call.status,
            other => panic!("expected the shell call, got {other:?}"),
        },
        ToolCallStatus::Pending,
        "the call it was asking about stays honest"
    );
    assert!(session.running, "the response has not landed yet");

    client.handle(frames[6].clone());
    let session = client.state().session(PARENT).unwrap();
    assert_eq!(session.last_stop, Some(StopReason::Cancelled));
    assert!(!session.running);
    assert!(
        !session.in_turn,
        "the answer ended the run, though the wire never closed the turn"
    );
}

#[test]
fn the_error_fixture_surfaces_a_mid_turn_failure() {
    let frames = fixture("error.jsonl");
    let mut client = Client::new();
    client.initialize(ClientCapabilities::default(), None);
    client.new_session("/w", &[], None);
    let _ = client.take_outgoing();
    drive(&mut client, &frames[..2]);
    let outcome = client.prompt(PARENT, text("run the build"));
    assert_eq!(outcome, PromptOutcome::Sent { request_id: 3 });
    let _ = client.take_outgoing();
    assert!(client.state().session(PARENT).unwrap().running);

    let changes = drive(&mut client, &frames[2..]);
    let error = kage_client::RpcError::new(-32603, "provider stream failed: connection reset");
    assert!(
        changes.contains(&Change::Failed { request: 3, error }),
        "the mid-turn error is surfaced: {changes:?}"
    );
    let session = client.state().session(PARENT).unwrap();
    assert!(!session.running, "the failed answer released the run");
    assert!(
        !session.in_turn,
        "the failed answer ended the run, though the wire never closed the turn"
    );
    assert_eq!(session.last_stop, None, "no stop reason rode the error");
    assert_eq!(
        match &own_prompt(&session.items)[0] {
            TranscriptItem::Assistant { text } => text.as_str(),
            other => panic!("expected the mid-turn chunk, got {other:?}"),
        },
        "Reading the build output."
    );
    assert!(
        client.take_outgoing().is_empty(),
        "an empty queue flushes nothing after the failure"
    );
}

#[test]
fn the_ask_keeps_the_offered_options_verbatim_in_offer_order() {
    let frames = fixture("approval.jsonl");
    let mut client = Client::new();
    client.initialize(ClientCapabilities::default(), None);
    client.new_session("/w", &[], None);
    let _ = client.take_outgoing();
    drive(&mut client, &frames[..2]);
    let outcome = client.prompt(PARENT, text("run the tests"));
    assert_eq!(outcome, PromptOutcome::Sent { request_id: 3 });
    let _ = client.take_outgoing();
    drive(&mut client, &frames[2..5]);

    let asks = client.state().open_asks();
    assert_eq!(asks.len(), 1, "{asks:?}");
    let (session_id, ask) = asks[0];
    assert_eq!(session_id, PARENT);
    let ids: Vec<&str> = ask
        .options
        .iter()
        .map(|option| option.option_id.as_str())
        .collect();
    let names: Vec<&str> = ask
        .options
        .iter()
        .map(|option| option.name.as_str())
        .collect();
    let kinds: Vec<kage_acp_wire::PermissionOptionKind> =
        ask.options.iter().map(|option| option.kind).collect();
    assert_eq!(ids, vec!["allow", "allow_session", "reject"]);
    assert_eq!(
        names,
        vec![
            "Allow shell",
            "Allow shell for this session",
            "Reject shell",
        ]
    );
    assert_eq!(
        kinds,
        vec![
            kage_acp_wire::PermissionOptionKind::AllowOnce,
            kage_acp_wire::PermissionOptionKind::AllowAlways,
            kage_acp_wire::PermissionOptionKind::RejectOnce,
        ]
    );
}

#[test]
fn a_reraised_ask_replaces_its_echo_instead_of_duplicating() {
    let frames = fixture("approval.jsonl");
    let mut client = Client::new();
    client.initialize(ClientCapabilities::default(), None);
    client.new_session("/w", &[], None);
    let _ = client.take_outgoing();
    drive(&mut client, &frames[..2]);
    let outcome = client.prompt(PARENT, text("run the tests"));
    assert_eq!(outcome, PromptOutcome::Sent { request_id: 3 });
    let _ = client.take_outgoing();
    drive(&mut client, &frames[2..5]);

    // The same request id again, as a re-attach re-raises the ask,
    // this time with a narrower offer.
    let changes = client.handle(Frame::Request {
        id: n(101),
        method: "session/request_permission".into(),
        params: serde_json::json!({
            "sessionId": PARENT,
            "toolCall": {"toolCallId": "call-sh", "title": "shell", "kind": "execute",
                "status": "pending", "rawInput": {"command": "cargo test"}},
            "options": [{"optionId": "allow", "name": "Allow shell", "kind": "allow_once"}],
        }),
    });
    assert!(changes.contains(&Change::Permission { id: PARENT.into() }));
    let session = client.state().session(PARENT).unwrap();
    assert_eq!(session.permissions.len(), 1, "one ask per request id");
    assert_eq!(session.permissions[0].request_id, n(101));
    assert_eq!(
        session.permissions[0].options.len(),
        1,
        "the re-raised offer replaces the first, position kept"
    );

    // And the identical replay leaves exactly the one ask standing.
    client.handle(frames[4].clone());
    let session = client.state().session(PARENT).unwrap();
    assert_eq!(session.permissions.len(), 1);
    assert_eq!(session.permissions[0].options.len(), 3);
}

#[test]
fn feedback_rides_the_meta_channel_and_the_record_quotes_it() {
    let frames = fixture("approval.jsonl");
    let mut client = Client::new();
    client.initialize(ClientCapabilities::default(), None);
    client.new_session("/w", &[], None);
    let _ = client.take_outgoing();
    drive(&mut client, &frames[..2]);
    let outcome = client.prompt(PARENT, text("run the tests"));
    assert_eq!(outcome, PromptOutcome::Sent { request_id: 3 });
    let _ = client.take_outgoing();
    drive(&mut client, &frames[2..5]);

    assert!(
        !client
            .reply_permission(
                PARENT,
                n(101),
                &PermissionDecision::Feedback {
                    option_id: "reject".into(),
                    feedback: "use rustfmt first".into(),
                },
            )
            .is_empty()
    );
    let outgoing = client.take_outgoing();
    assert_eq!(
        outgoing.last(),
        Some(&Frame::Success {
            id: n(101),
            result: serde_json::json!({
                "outcome": {"outcome": "selected", "optionId": "reject"},
                "_meta": {"kage": {"planReview": {"revision": "use rustfmt first"}}},
            }),
        }),
        "the extended answer carries the text through _meta.kage.planReview"
    );
    let session = client.state().session(PARENT).unwrap();
    assert!(
        matches!(
            &own_prompt(&session.items)[1],
            TranscriptItem::Decision {
                subject,
                label,
                allowed: false,
                feedback: Some(text),
            } if subject == "cargo test" && label == "Reject shell" && text == "use rustfmt first"
        ),
        "the decision record quotes the feedback: {:?}",
        own_prompt(&session.items)[1]
    );
}

#[test]
fn a_dismissal_answers_cancelled_and_records_no_choice() {
    let frames = fixture("approval.jsonl");
    let mut client = Client::new();
    client.initialize(ClientCapabilities::default(), None);
    client.new_session("/w", &[], None);
    let _ = client.take_outgoing();
    drive(&mut client, &frames[..2]);
    let outcome = client.prompt(PARENT, text("run the tests"));
    assert_eq!(outcome, PromptOutcome::Sent { request_id: 3 });
    let _ = client.take_outgoing();
    drive(&mut client, &frames[2..5]);

    assert!(
        !client
            .reply_permission(PARENT, n(101), &PermissionDecision::Cancel)
            .is_empty()
    );
    let outgoing = client.take_outgoing();
    assert_eq!(
        outgoing.last(),
        Some(&Frame::Success {
            id: n(101),
            result: serde_json::json!({"outcome": {"outcome": "cancelled"}}),
        })
    );
    let session = client.state().session(PARENT).unwrap();
    assert!(
        matches!(
            &own_prompt(&session.items)[1],
            TranscriptItem::Decision {
                label,
                allowed: false,
                feedback: None,
                ..
            } if label == "cancelled"
        ),
        "{:?}",
        own_prompt(&session.items)[1]
    );
}

#[test]
fn the_subagent_fixture_builds_the_agent_tree_and_the_child_transcript() {
    let frames = fixture("subagents.jsonl");
    let mut client = Client::new();
    let caps = ClientCapabilities {
        subagents: Some(serde_json::json!({})),
        ..ClientCapabilities::default()
    };
    client.initialize(caps, None);
    client.new_session("/w", &[], None);
    let _ = client.take_outgoing();
    let mut changes = drive(&mut client, &frames[..2]);

    let outcome = client.prompt(PARENT, text("list the files"));
    assert_eq!(outcome, PromptOutcome::Sent { request_id: 3 });
    let _ = client.take_outgoing();
    changes.extend(drive(&mut client, &frames[2..8]));

    let parent = client.state().session(PARENT).unwrap();
    let child_agent = parent.agents.get(CHILD).unwrap();
    assert_eq!(child_agent.name.as_deref(), Some("general"));
    assert_eq!(child_agent.task.as_deref(), Some("list files"));
    assert!(child_agent.capabilities.unwrap().cancel);
    assert_eq!(child_agent.state, None, "still running");

    let child = client.state().session(CHILD).unwrap();
    assert!(!child.opened, "the child is heard, not opened");
    assert_eq!(child.permissions.len(), 1, "the child's tool call asks");
    assert_eq!(child.permissions[0].request_id, n(101));

    let asks = client.state().open_asks();
    assert_eq!(asks.len(), 1, "{asks:?}");
    assert_eq!(asks[0].0, CHILD, "the ask carries its asking session");
    assert_eq!(
        client.state().asker_byline(CHILD),
        Some("sub agent \u{b7} general".to_owned()),
        "the child ask names its subagent"
    );
    assert_eq!(client.state().asker_byline(PARENT), None);

    assert!(
        !client
            .reply_permission(CHILD, n(101), &PermissionDecision::Allow)
            .is_empty()
    );
    assert!(
        client
            .take_outgoing()
            .last()
            .is_some_and(|frame| { matches!(frame, Frame::Success { id, .. } if *id == n(101)) })
    );
    changes.extend(drive(&mut client, &frames[8..]));

    let parent = client.state().session(PARENT).unwrap();
    let child_agent = parent.agents.get(CHILD).unwrap();
    assert_eq!(
        child_agent.state,
        Some(kage_acp_wire::SubagentState::Completed)
    );
    assert_eq!(parent.title.as_deref(), Some("List the project files"));
    assert_eq!(parent.last_stop, Some(StopReason::EndTurn));
    let call = match &own_prompt(&parent.items)[0] {
        TranscriptItem::ToolCall(call) => call,
        other => panic!("expected the agent call, got {other:?}"),
    };
    assert_eq!(call.tool_call_id, "call-agent");
    assert_eq!(
        call.status,
        ToolCallStatus::Pending,
        "the parent call stays honest"
    );
    assert_eq!(own_prompt(&parent.items).len(), 4, "{:#?}", parent.items);

    let child = client.state().session(CHILD).unwrap();
    assert!(!child.running);
    assert!(child.permissions.is_empty());
    assert_eq!(child.items.len(), 5, "{:#?}", child.items);
    assert!(
        matches!(
            &child.items[1],
            TranscriptItem::Decision {
                subject,
                label,
                allowed: true,
                feedback: None,
            } if subject == "/w" && label == "Allow ls"
        ),
        "the child's answer recorded its own decision"
    );
    let child_call = match &child.items[0] {
        TranscriptItem::ToolCall(call) => call,
        other => panic!("expected the ls call, got {other:?}"),
    };
    assert_eq!(child_call.title, "ls");
    assert_eq!(child_call.status, ToolCallStatus::Completed);
    assert_eq!(child_call.text(), "main.rs\nlib.rs");
    assert_eq!(
        match &child.items[3] {
            TranscriptItem::Assistant { text } => text.as_str(),
            other => panic!("expected the child reply, got {other:?}"),
        },
        "Listed main.rs and lib.rs."
    );
    assert!(
        changes
            .iter()
            .any(|change| { *change == Change::Agents { id: PARENT.into() } })
    );
}

#[test]
fn a_prompt_queues_while_a_run_is_in_flight_even_with_the_capability() {
    let mut client = connected(true);
    assert_eq!(
        client.prompt("s1", text("go")),
        PromptOutcome::Sent { request_id: 3 }
    );
    let _ = client.take_outgoing();
    assert_eq!(
        client.prompt("s1", text("later")),
        PromptOutcome::Queued,
        "plain prompts queue while a run is in flight"
    );
    assert!(
        client.take_outgoing().is_empty(),
        "a queued prompt sends nothing"
    );
    let session = client.state().session("s1").unwrap();
    assert_eq!(session.queue.len(), 1);
    assert_eq!(session.queue[0].prompt, text("later"));
}

#[test]
fn a_prompt_queues_without_the_steer_capability() {
    let mut client = connected(false);
    assert!(!client.state().steer_available());

    assert_eq!(
        client.prompt("s1", text("go")),
        PromptOutcome::Sent { request_id: 3 }
    );
    let _ = client.take_outgoing();
    assert_eq!(
        client.prompt("s1", text("later")),
        PromptOutcome::Queued,
        "a run is in flight and the agent cannot steer"
    );
    assert!(
        client.take_outgoing().is_empty(),
        "a queued prompt sends nothing"
    );
    let session = client.state().session("s1").unwrap();
    assert_eq!(session.queue.len(), 1);

    client.handle(stop(3, "end_turn"));
    let session = client.state().session("s1").unwrap();
    assert!(session.running, "the queued prompt became the run");
    assert!(
        session.queue.is_empty(),
        "the run ended, so the queue flushed"
    );

    let outgoing = client.take_outgoing();
    assert_eq!(outgoing.len(), 1, "{outgoing:?}");
    match &outgoing[0] {
        Frame::Request { id, method, params } if *id == n(4) => {
            assert_eq!(method, "session/prompt");
            assert!(params.get("delivery").is_none(), "queued prompts go plain");
            assert_eq!(params["prompt"][0]["text"], "later");
        }
        other => panic!("expected the flushed prompt, got {other:?}"),
    }
    assert!(client.state().session("s1").unwrap().running);
}

#[test]
fn steer_joins_a_run_only_when_advertised_and_in_flight() {
    let mut client = connected(true);
    assert_eq!(
        client.prompt("s1", text("go")),
        PromptOutcome::Sent { request_id: 3 }
    );
    let _ = client.take_outgoing();

    assert_eq!(
        client.steer("s1", text("hurry")),
        Ok(4),
        "the advertised capability steers the run in flight"
    );
    let session = client.state().session("s1").unwrap();
    assert!(session.queue.is_empty(), "steered prompts never queue");
    let outgoing = client.take_outgoing();
    match &outgoing[0] {
        Frame::Request { id, params, .. } if *id == n(4) => {
            assert_eq!(params["delivery"], "steer");
            assert_eq!(params["prompt"][0]["text"], "hurry");
        }
        other => panic!("expected the steered prompt, got {other:?}"),
    }

    client.handle(stop(4, "end_turn"));
    assert!(
        client.state().session("s1").unwrap().running,
        "the steered prompt does not end the run it joined"
    );
    client.handle(stop(3, "end_turn"));
    assert!(!client.state().session("s1").unwrap().running);

    assert_eq!(
        client.steer("s1", text("late")),
        Err(SteerError::NotRunning),
        "an idle session has no run to steer"
    );
    assert!(client.take_outgoing().is_empty());
}

#[test]
fn steer_refuses_when_the_capability_was_not_advertised() {
    let mut client = connected(false);
    assert_eq!(
        client.prompt("s1", text("go")),
        PromptOutcome::Sent { request_id: 3 }
    );
    let _ = client.take_outgoing();
    assert_eq!(
        client.steer("s1", text("hurry")),
        Err(SteerError::NotAdvertised)
    );
    assert!(
        client.take_outgoing().is_empty(),
        "a refused steer sends nothing"
    );
    assert!(client.state().session("s1").unwrap().queue.is_empty());
}

#[test]
fn queued_prompts_withdraw_and_promote_to_steer() {
    let mut client = connected(true);
    assert_eq!(
        client.prompt("s1", text("go")),
        PromptOutcome::Sent { request_id: 3 }
    );
    let _ = client.take_outgoing();
    assert_eq!(client.prompt("s1", text("first")), PromptOutcome::Queued);
    assert_eq!(client.prompt("s1", text("second")), PromptOutcome::Queued);
    assert_eq!(client.state().session("s1").unwrap().queue.len(), 2);

    assert_eq!(
        client.withdraw_queued("s1", 0),
        vec![Change::Session { id: "s1".into() }],
        "the held prompt is dropped"
    );
    assert_eq!(
        client.state().session("s1").unwrap().queue[0].prompt,
        text("second")
    );
    assert!(
        client.withdraw_queued("s1", 5).is_empty(),
        "nothing at the index"
    );
    assert_eq!(client.state().session("s1").unwrap().queue.len(), 1);
    assert!(
        client.take_outgoing().is_empty(),
        "withdrawal sends nothing"
    );

    assert_eq!(client.steer_queued("s1", 0), Ok(4));
    let outgoing = client.take_outgoing();
    match &outgoing[0] {
        Frame::Request { id, params, .. } if *id == n(4) => {
            assert_eq!(params["delivery"], "steer");
            assert_eq!(params["prompt"][0]["text"], "second");
        }
        other => panic!("expected the promoted prompt, got {other:?}"),
    }
    assert!(client.state().session("s1").unwrap().queue.is_empty());
}

#[test]
fn drafts_round_trip_per_session() {
    let mut client = connected(false);
    assert_eq!(client.state().draft("s1"), None);
    assert!(client.set_draft("s1", "fix the loop"));
    assert_eq!(client.state().draft("s1"), Some("fix the loop"));
    assert!(
        !client.set_draft("ghost", "lost"),
        "a session the state has not heard of holds no draft"
    );
    assert!(client.set_draft("s1", ""));
    assert_eq!(client.state().draft("s1"), Some(""));
}

#[test]
fn a_config_write_answers_with_the_snapshot_or_fails() {
    let mut client = Client::new();
    client.initialize(ClientCapabilities::default(), None);
    let _ = client.take_outgoing();
    let id = client.config_set(
        Some("s1"),
        &["mcp", "servers", "hub"],
        Some(serde_json::json!({"url": "https://hub"})),
    );
    assert_eq!(
        client.take_outgoing(),
        vec![Frame::Request {
            id: n(id),
            method: "_kage/config/set".into(),
            params: serde_json::json!({
                "sessionId": "s1",
                "path": ["mcp", "servers", "hub"],
                "value": {"url": "https://hub"},
            }),
        }]
    );
    let snapshot = serde_json::json!({"mcp": {"servers": {"hub": {"url": "https://hub"}}}});
    let changes = drive(
        &mut client,
        &[Frame::Success {
            id: n(id),
            result: snapshot.clone(),
        }],
    );
    assert_eq!(
        changes,
        vec![Change::Config {
            request: id,
            config: snapshot
        }]
    );

    let id = client.config_set(None, &["permissions", "tools", "shell"], None);
    let sent = client.take_outgoing();
    assert!(matches!(
        &sent[0],
        Frame::Request { params, .. } if params["value"].is_null() && params.get("sessionId").is_none()
    ));
    let error = kage_client::RpcError::new(-32602, "permissions: empty tool name");
    let changes = drive(
        &mut client,
        &[Frame::Failure {
            id: n(id),
            error: error.clone(),
        }],
    );
    assert_eq!(changes, vec![Change::Failed { request: id, error }]);
    let id = client.config_test(kage_acp_wire::ProviderProbe {
        id: "lab".into(),
        ..Default::default()
    });
    let _ = client.take_outgoing();
    let changes = drive(
        &mut client,
        &[Frame::Success {
            id: n(id),
            result: serde_json::json!({
                "ok": true, "status": 200, "message": "GET /models", "millis": 5,
                "models": [{"id": "m1", "context": 8000}],
            }),
        }],
    );
    let [Change::Tested { request, result }] = changes.as_slice() else {
        panic!("{changes:?}");
    };
    assert_eq!(*request, id);
    assert!(result.ok);
    assert_eq!(result.models[0].context, Some(8000));

    let id = client.auth_set("lab", Some("sk".into()));
    let sent = client.take_outgoing();
    assert!(matches!(
        &sent[0],
        Frame::Request { method, params, .. }
            if method == "_kage/auth/set" && params["provider"] == "lab" && params["key"] == "sk"
    ));
    let changes = drive(
        &mut client,
        &[Frame::Success {
            id: n(id),
            result: serde_json::json!({}),
        }],
    );
    assert_eq!(
        changes,
        vec![Change::KeySaved {
            provider: "lab".into()
        }]
    );
}

#[test]
fn directory_and_plugin_answers_arrive_under_their_ids() {
    let mut client = Client::new();
    client.initialize(ClientCapabilities::default(), None);
    let _ = client.take_outgoing();
    let id = client.providers_directory(None, None);
    let sent = client.take_outgoing();
    assert!(matches!(
        &sent[0],
        Frame::Request { method, params, .. }
            if method == "_kage/providers/directory" && params.get("url").is_none()
    ));
    let changes = drive(
        &mut client,
        &[Frame::Success {
            id: n(id),
            result: serde_json::json!({"providers": [
                {"id": "lab", "name": "Lab", "env": [], "models": [{"id": "m", "name": "M"}]}
            ]}),
        }],
    );
    let [Change::ProviderDirectory { request, providers }] = changes.as_slice() else {
        panic!("{changes:?}");
    };
    assert_eq!(*request, id);
    assert_eq!(providers[0].models[0].id, "m");

    let id = client.plugin_install("https://example.com/clock.lua", false);
    let _ = client.take_outgoing();
    let changes = drive(
        &mut client,
        &[Frame::Success {
            id: n(id),
            result: serde_json::json!({"name": "clock"}),
        }],
    );
    assert_eq!(changes, vec![Change::Plugins { request: id }]);

    let id = client.registry_search("web", false);
    let sent = client.take_outgoing();
    assert!(
        format!("{sent:?}").contains("_kage/registry/search"),
        "{sent:?}"
    );
    let changes = drive(
        &mut client,
        &[Frame::Success {
            id: n(id),
            result: serde_json::json!({
                "registry": "https://kura.test/",
                "packages": [{"name": "web", "version": "0.1.0",
                    "capabilities": [{"name": "net", "summary": "make outbound HTTP requests"}]}]
            }),
        }],
    );
    let [Change::Registry { request, result }] = changes.as_slice() else {
        panic!("{changes:?}");
    };
    assert_eq!(*request, id);
    assert_eq!(result.packages[0].capabilities[0].name, "net");

    let id = client.registry_install("web", None, false);
    let _ = client.take_outgoing();
    let changes = drive(
        &mut client,
        &[Frame::Success {
            id: n(id),
            result: serde_json::json!({"name": "web", "version": "0.1.0", "capabilities": ["net"]}),
        }],
    );
    let [Change::RegistryInstalled { request, result }] = changes.as_slice() else {
        panic!("{changes:?}");
    };
    assert_eq!((*request, result.version.as_str()), (id, "0.1.0"));
}

#[test]
fn one_shot_answers_arrive_as_changes() {
    let mut client = Client::new();
    client.initialize(ClientCapabilities::default(), None);
    client.new_session("/w", &[], None);
    let _ = client.take_outgoing();
    client.handle(new_result(2, "s1"));

    client.config_get();
    let changes = drive(
        &mut client,
        &[Frame::Success {
            id: n(3),
            result: serde_json::json!({"providers": {}, "permissions": {}}),
        }],
    );
    assert_eq!(
        changes,
        vec![Change::Config {
            request: 3,
            config: serde_json::json!({"providers": {}, "permissions": {}}),
        }]
    );

    client.fs("s1", FsOp::List, "");
    let changes = drive(
        &mut client,
        &[Frame::Success {
            id: n(4),
            result: serde_json::to_value(FsResult::List(FsListResult {
                entries: vec![FsEntry {
                    path: "src".into(),
                    kind: FsKind::Directory,
                    size: 0,
                }],
                truncated: false,
            }))
            .unwrap(),
        }],
    );
    assert_eq!(
        changes,
        vec![Change::Fs {
            session_id: "s1".into(),
            result: FsResult::List(FsListResult {
                entries: vec![FsEntry {
                    path: "src".into(),
                    kind: FsKind::Directory,
                    size: 0,
                }],
                truncated: false,
            }),
        }]
    );
}

#[test]
fn list_pages_merge_and_config_and_close_land_on_the_session() {
    let mut client = Client::new();
    client.initialize(ClientCapabilities::default(), None);
    client.new_session("/w", &[], None);
    let _ = client.take_outgoing();
    client.handle(new_result(2, "s1"));

    client.list_sessions(Some("/w"), None);
    let changes = drive(
        &mut client,
        &[Frame::Success {
            id: n(3),
            result: serde_json::json!({"sessions": [
                {"sessionId": "rec-1", "cwd": "/w", "title": "Fix the build"}
            ]}),
        }],
    );
    assert_eq!(changes, vec![Change::Directory]);
    assert_eq!(client.state().directory.len(), 1);
    assert_eq!(
        client.state().directory[0].title.as_deref(),
        Some("Fix the build")
    );

    client.list_sessions(Some("/w"), Some("50"));
    drive(
        &mut client,
        &[Frame::Success {
            id: n(4),
            result: serde_json::json!({"sessions": [
                {"sessionId": "rec-1", "cwd": "/w", "title": "Renamed"},
                {"sessionId": "rec-2", "cwd": "/w"}
            ]}),
        }],
    );
    assert_eq!(client.state().directory.len(), 2, "pages merge by id");
    assert_eq!(
        client.state().directory[0].title.as_deref(),
        Some("Renamed")
    );

    drive(
        &mut client,
        &[Frame::Notification {
            method: "session/update".into(),
            params: serde_json::json!({"sessionId": "s1", "update": {"sessionUpdate":
                "config_option_update", "configOptions": [{
                "id": "mode", "name": "Mode", "category": "mode",
                "type": "select", "currentValue": "default", "options": []
            }]}}),
        }],
    );
    let (request, shown) = client.set_config_option("s1", "mode", "ask");
    assert_eq!(
        shown,
        vec![Change::Session { id: "s1".into() }],
        "the optimistic value is reported at once"
    );
    let changes = drive(
        &mut client,
        &[Frame::Success {
            id: n(request),
            result: serde_json::json!({"configOptions": [{
                "id": "mode", "name": "Mode", "category": "mode",
                "type": "select", "currentValue": "ask", "options": []
            }]}),
        }],
    );
    assert_eq!(changes, vec![Change::Session { id: "s1".into() }]);
    assert_eq!(
        client.state().session("s1").unwrap().config_options[0].current_value,
        "ask"
    );

    client.close_session("s1");
    let changes = drive(
        &mut client,
        &[Frame::Success {
            id: n(6),
            result: serde_json::json!({}),
        }],
    );
    assert_eq!(changes, vec![Change::Session { id: "s1".into() }]);
    assert!(
        client.state().session("s1").is_none(),
        "the release removed it"
    );
}

#[test]
fn unheard_of_answers_and_frames_change_nothing() {
    let mut client = Client::new();
    assert_eq!(
        drive(
            &mut client,
            &[Frame::Success {
                id: n(99),
                result: serde_json::json!({})
            }]
        ),
        Vec::<Change>::new()
    );
    assert_eq!(
        drive(
            &mut client,
            &[Frame::Notification {
                method: "other/notification".into(),
                params: serde_json::json!({}),
            }],
        ),
        Vec::<Change>::new()
    );
}

#[test]
fn an_unknown_update_is_reported_not_dropped() {
    let mut client = Client::new();
    let changes = drive(
        &mut client,
        &[Frame::Notification {
            method: "session/update".into(),
            params: serde_json::json!({
                "sessionId": "s1",
                "update": {"sessionUpdate": "from the future"},
            }),
        }],
    );
    assert_eq!(
        changes,
        vec![Change::Unknown {
            session_id: Some("s1".into()),
            method: "session/update".into(),
        }],
        "an unknown update kind is named, not dropped"
    );

    let changes = drive(
        &mut client,
        &[Frame::Notification {
            method: "session/update".into(),
            params: serde_json::json!({"sessionId": "s1", "update": "not an object"}),
        }],
    );
    assert_eq!(
        changes,
        vec![Change::Unknown {
            session_id: Some("s1".into()),
            method: "session/update".into(),
        }],
        "an unreadable update is named, not dropped"
    );

    let changes = drive(
        &mut client,
        &[Frame::Notification {
            method: "session/update".into(),
            params: serde_json::json!({"update": {"sessionUpdate": 7}}),
        }],
    );
    assert_eq!(
        changes,
        vec![Change::Unknown {
            session_id: None,
            method: "session/update".into(),
        }],
        "an update without a session is still named"
    );
    assert!(client.take_outgoing().is_empty());
}

#[test]
fn server_requests_outside_the_permission_ask_are_refused() {
    let mut client = Client::new();
    client.handle(Frame::Request {
        id: n(5),
        method: "fs/read_text_file".into(),
        params: serde_json::json!({"sessionId": "s1", "path": "a"}),
    });
    let outgoing = client.take_outgoing();
    assert_eq!(
        outgoing,
        vec![Frame::Failure {
            id: n(5),
            error: kage_client::RpcError::method_not_found("fs/read_text_file"),
        }]
    );

    client.handle(Frame::Request {
        id: n(6),
        method: "session/request_permission".into(),
        params: serde_json::json!({"toolCall": {}}),
    });
    let outgoing = client.take_outgoing();
    assert_eq!(
        outgoing.len(),
        1,
        "a malformed ask is refused, not swallowed"
    );
    assert!(matches!(
        &outgoing[0],
        Frame::Failure { id, error } if *id == n(6) && error.code == -32602
    ));
}

#[test]
fn an_interrupt_keeps_the_session_running_until_its_own_run_ends() {
    let mut client = connected(false);
    assert_eq!(
        client.prompt("s1", text("go")),
        PromptOutcome::Sent { request_id: 3 }
    );
    assert_eq!(client.prompt("s1", text("later")), PromptOutcome::Queued);
    assert_eq!(client.interrupt("s1", text("now")), 4);
    let outgoing = client.take_outgoing();
    match &outgoing[1] {
        Frame::Request { id, params, .. } if *id == n(4) => {
            assert_eq!(params["delivery"], "interrupt");
            assert_eq!(params["prompt"][0]["text"], "now");
        }
        other => panic!("expected the interrupt, got {other:?}"),
    }

    client.handle(stop(3, "cancelled"));
    assert!(
        client.state().session("s1").unwrap().running,
        "the stopped run answered, but the interrupt's run is going"
    );
    assert!(
        client.take_outgoing().is_empty(),
        "the queue waits for the interrupt's run"
    );

    client.handle(stop(4, "end_turn"));
    let outgoing = client.take_outgoing();
    assert!(
        matches!(&outgoing[0], Frame::Request { id, params, .. }
            if *id == n(5) && params["prompt"][0]["text"] == "later"),
        "{outgoing:?}"
    );
}

#[test]
fn prompt_first_holds_ahead_of_the_queue() {
    let mut client = connected(false);
    let _ = client.prompt("s1", text("go"));
    let _ = client.take_outgoing();
    assert_eq!(client.prompt("s1", text("later")), PromptOutcome::Queued);
    assert_eq!(
        client.prompt_first("s1", text("now")),
        PromptOutcome::Queued
    );
    let queue = &client.state().session("s1").unwrap().queue;
    assert_eq!(queue[0].prompt, text("now"));
    assert_eq!(queue[1].prompt, text("later"));
}

#[test]
fn a_failed_prompt_answer_releases_the_run_and_flushes_the_queue() {
    let mut client = connected(false);
    assert_eq!(
        client.prompt("s1", text("go")),
        PromptOutcome::Sent { request_id: 3 }
    );
    let _ = client.take_outgoing();
    assert_eq!(client.prompt("s1", text("later")), PromptOutcome::Queued);
    let changes = client.handle(Frame::Failure {
        id: n(3),
        error: kage_client::RpcError::new(-32603, "session is busy"),
    });
    for change in [
        Change::Session { id: "s1".into() },
        Change::Transcript { id: "s1".into() },
    ] {
        assert!(changes.contains(&change), "{change:?} in {changes:?}");
    }
    assert!(
        client.state().session("s1").unwrap().running,
        "the failed run released, so the queued prompt took over"
    );
    let outgoing = client.take_outgoing();
    assert!(matches!(&outgoing[0], Frame::Request { id, .. } if *id == n(4)));
}

/// Of two overlapping loads of one session, only the newer one may
/// put the old session back when it fails: an older load that fails
/// after the newer one landed leaves the newer replay alone, and a
/// failed load keeps the draft typed while it was in flight.
#[test]
fn only_the_newest_load_rolls_back_and_the_draft_survives() {
    let mut client = connected(false);
    let (older, _) = client.load_session("s1", "/w", &[], None);
    let (newer, changes) = client.load_session("s1", "/w", &[], None);
    assert!(changes.contains(&Change::Transcript { id: "s1".into() }));
    client.handle(Frame::Notification {
        method: "session/update".into(),
        params: serde_json::json!({"sessionId": "s1", "update": {
            "sessionUpdate": "agent_message_chunk",
            "content": {"type": "text", "text": "replayed"},
        }}),
    });
    client.handle(Frame::Success {
        id: n(newer),
        result: serde_json::json!({}),
    });
    client.handle(Frame::Failure {
        id: n(older),
        error: kage_client::RpcError::new(-32603, "late"),
    });
    assert!(
        !client.state().session("s1").unwrap().items.is_empty(),
        "the older load's failure left the newer replay"
    );

    let (last, _) = client.load_session("s1", "/w", &[], None);
    client.set_draft("s1", "typed meanwhile");
    let changes = client.handle(Frame::Failure {
        id: n(last),
        error: kage_client::RpcError::new(-32603, "gone"),
    });
    assert!(changes.contains(&Change::Agents { id: "s1".into() }));
    assert_eq!(
        client.state().session("s1").unwrap().draft.as_deref(),
        Some("typed meanwhile")
    );
}

#[test]
fn a_fork_names_its_prompt_by_text_and_occurrence() {
    let mut client = connected(false);
    for (request, prompt) in [(3, "again"), (4, "next"), (5, "again")] {
        client.prompt("s1", text(prompt));
        client.handle(stop(request, "end_turn"));
    }
    let _ = client.take_outgoing();
    let session = client.state().session("s1").unwrap();
    let last = session
        .items
        .iter()
        .rposition(|item| matches!(item, TranscriptItem::User { .. }))
        .unwrap();
    let before = session.prompt_ref(last).unwrap();
    assert_eq!(
        (before.text.as_deref(), before.occurrence, before.later),
        (Some("again"), 1, Some(0))
    );
    assert_eq!(session.prompt_ref(last + 1), None);

    let id = client.fork_session("s1", Some(before), None);
    let outgoing = client.take_outgoing();
    let Frame::Request { method, params, .. } = &outgoing[0] else {
        panic!("a fork is a request: {outgoing:?}");
    };
    assert_eq!(method, "_kage/session/fork");
    assert_eq!(
        params,
        &serde_json::json!({"sessionId": "s1", "before": {"text": "again", "occurrence": 1, "later": 0}})
    );
    let changes = client.handle(Frame::Success {
        id: n(id),
        result: serde_json::json!({"sessionId": "s2"}),
    });
    assert_eq!(
        changes,
        [Change::Forked {
            from: "s1".into(),
            to: "s2".into()
        }]
    );

    let id = client.export_session("s1");
    let changes = client.handle(Frame::Success {
        id: n(id),
        result: serde_json::json!({"markdown": "# s1"}),
    });
    assert_eq!(
        changes,
        [Change::Exported {
            session_id: "s1".into(),
            markdown: "# s1".into()
        }]
    );
}

#[test]
fn engine_options_list_and_set_answer_with_every_option() {
    let mut client = connected(false);
    let _ = client.take_outgoing();
    let listed = serde_json::json!({"options": [{
        "name": "agent_max_depth", "toml": "agents.max_depth", "doc": "How deep.",
        "kind": "int", "min": 0, "max": 3, "default": 1, "value": 2,
        "configured": true, "live": false,
    }]});
    let id = client.set_engine_option("agent_max_depth", serde_json::json!(2));
    let outgoing = client.take_outgoing();
    let Frame::Request { method, params, .. } = &outgoing[0] else {
        panic!("a set is a request: {outgoing:?}");
    };
    assert_eq!(method, "_kage/options/set");
    assert_eq!(
        params,
        &serde_json::json!({"name": "agent_max_depth", "value": 2})
    );
    let changes = client.handle(Frame::Success {
        id: n(id),
        result: listed,
    });
    let [Change::Options { options }] = changes.as_slice() else {
        panic!("one options change: {changes:?}");
    };
    assert_eq!(options[0].value, serde_json::json!(2));
}
