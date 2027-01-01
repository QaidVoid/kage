//! Reducer behavior on handcrafted frames: what the client records
//! itself, what extension facts it keeps, and what survives a reload.

use kage_acp_wire::{ClientCapabilities, ContentBlock, SubagentState, ToolCallStatus};
use kage_client::paste::Paste;
use kage_client::{Change, Client, Draft, Frame, PromptOutcome, RequestId, TranscriptItem};
use kage_core::user_text::Injected;
use serde_json::{Value, json};

/// The numeric id fixtures answer under.
fn n(id: u64) -> RequestId {
    RequestId::Number(id)
}

/// The numeric id a queued request will answer under.
fn request_id(frame: &Frame) -> u64 {
    match frame {
        Frame::Request {
            id: RequestId::Number(id),
            ..
        } => *id,
        other => panic!("expected a numeric request, got {other:?}"),
    }
}

/// A client that initialized against a steering kage agent running in
/// `/srv/proj`, and opened session `s1` with an empty cwd.
fn opened() -> Client {
    let mut client = Client::new();
    client.initialize(ClientCapabilities::default(), None);
    client.handle(Frame::Success {
        id: n(1),
        result: json!({
            "protocolVersion": 1,
            "agentCapabilities": {"steer": true},
            "agentInfo": {"name": "kage", "version": "0.1.0"},
            "_meta": {"kage": {"cwd": "/srv/proj"}},
        }),
    });
    client.new_session("", &[], None);
    client.handle(Frame::Success {
        id: n(2),
        result: json!({"sessionId": "s1"}),
    });
    let _ = client.take_outgoing();
    client
}

fn update(session: &str, update: &Value) -> Frame {
    Frame::Notification {
        method: "session/update".into(),
        params: json!({"sessionId": session, "update": update}),
    }
}

fn texts(content: &[ContentBlock]) -> Vec<&str> {
    content.iter().filter_map(ContentBlock::as_text).collect()
}

#[test]
fn the_agent_directory_names_a_session_opened_without_one() {
    let client = opened();
    assert_eq!(client.state().agent_cwd.as_deref(), Some("/srv/proj"));
    let session = client.state().session("s1").unwrap();
    assert_eq!(session.cwd.as_deref(), Some("/srv/proj"));
}

#[test]
fn sent_and_steered_prompts_are_recorded_as_user_rows() {
    let mut client = opened();
    let sent = client.prompt("s1", vec![ContentBlock::text("fix it")]);
    assert!(matches!(sent, PromptOutcome::Sent { .. }));
    client
        .steer("s1", vec![ContentBlock::text("hurry")])
        .unwrap();
    let queued = client.prompt("s1", vec![ContentBlock::text("later")]);
    assert_eq!(queued, PromptOutcome::Queued);

    let items = &client.state().session("s1").unwrap().items;
    assert_eq!(items.len(), 1, "the others wait: {items:#?}");
    let turn = json!({"sessionUpdate": "_kage/turn", "phase": "start"});
    client.handle(update("s1", &turn));
    let items = &client.state().session("s1").unwrap().items;
    assert_eq!(
        items.len(),
        2,
        "a queued prompt waits for its send: {items:#?}"
    );
    match &items[0] {
        TranscriptItem::User { content, steered } => {
            assert_eq!(texts(content), ["fix it"]);
            assert!(!steered);
        }
        other => panic!("expected the prompt, got {other:?}"),
    }
    assert!(matches!(
        &items[1],
        TranscriptItem::User { steered: true, .. }
    ));
}

#[test]
fn an_echoed_prompt_keeps_its_images_and_each_text_starts_a_prompt() {
    let mut client = opened();
    let chunk = |content: Value| {
        update(
            "s1",
            &json!({"sessionUpdate": "user_message_chunk", "content": content}),
        )
    };
    client.handle(chunk(json!({"type": "text", "text": "look"})));
    client.handle(chunk(
        json!({"type": "image", "data": "AAAA", "mimeType": "image/png"}),
    ));
    client.handle(chunk(
        json!({"type": "text", "text": "next, with no reply between"}),
    ));
    let items = &client.state().session("s1").unwrap().items;
    assert_eq!(items.len(), 2, "{items:#?}");
    match &items[0] {
        TranscriptItem::User { content, .. } => {
            assert_eq!(content.len(), 2, "the image rides its prompt");
            assert_eq!(texts(content), ["look"]);
        }
        other => panic!("expected the echo, got {other:?}"),
    }
}

#[test]
fn a_plan_review_keeps_its_document() {
    let mut client = opened();
    client.handle(Frame::Request {
        id: n(70),
        method: "session/request_permission".into(),
        params: json!({
            "sessionId": "s1",
            "toolCall": {"toolCallId": "call_plan", "title": "exit_plan"},
            "options": [{"optionId": "approve", "name": "Approve", "kind": "allow_once"}],
            "_meta": {"kage": {"planReview": {"plan": "# Plan\n\n1. Do it"}}},
        }),
    });
    let ask = &client.state().session("s1").unwrap().permissions[0];
    assert_eq!(ask.plan.as_deref(), Some("# Plan\n\n1. Do it"));
}

#[test]
fn swarm_calls_and_members_keep_their_batch_facts() {
    let mut client = opened();
    client.handle(update("s1", &json!({
            "sessionUpdate": "tool_call",
            "toolCallId": "call_swarm",
            "title": "swarm",
            "kind": "other",
            "status": "pending",
            "_meta": {"kage": {"swarm": {"members": ["a.rs", "b.rs"], "template": "Review {{item}}"}}},
        }),
    ));
    client.handle(update(
        "s1",
        &json!({
            "sessionUpdate": "subagent_update",
            "subagentSessionId": "c1",
            "name": "explore",
            "state": "paused",
            "reason": "rate limited, retrying in 3s",
            "swarm": {"id": "b1", "item": "a.rs", "index": 0, "total": 2},
        }),
    ));
    let state = client.state();
    let session = state.session("s1").unwrap();
    let TranscriptItem::ToolCall(call) = &session.items[0] else {
        panic!("expected the swarm call");
    };
    let swarm = call.swarm.as_ref().unwrap();
    assert_eq!(swarm.members, ["a.rs", "b.rs"]);
    assert_eq!(swarm.template.as_deref(), Some("Review {{item}}"));
    let member = &session.agents["c1"];
    assert_eq!(member.swarm.as_ref().unwrap().index, 0);
    assert_eq!(
        member.reason.as_deref(),
        Some("rate limited, retrying in 3s")
    );
    assert_eq!(
        state.session("c1").unwrap().parent.as_deref(),
        Some("s1"),
        "a child knows its parent"
    );

    client.handle(update("s1", &json!({"sessionUpdate": "subagent_update", "subagentSessionId": "c1", "state": "completed"}),
    ));
    let member = &client.state().session("s1").unwrap().agents["c1"];
    assert_eq!(member.state, Some(SubagentState::Completed));
    assert_eq!(member.reason, None, "the reason went with the pause");
}

#[test]
fn the_directory_follows_every_page() {
    let mut client = opened();
    let first = client.list_sessions(None, None);
    let _ = client.take_outgoing();
    client.handle(Frame::Success {
        id: n(first),
        result: json!({
            "sessions": [{"sessionId": "r1", "cwd": "/srv/proj"}],
            "nextCursor": "page2",
        }),
    });
    let outgoing = client.take_outgoing();
    let Frame::Request { id, method, params } = &outgoing[0] else {
        panic!("expected the next page request");
    };
    assert_eq!(method, "session/list");
    assert_eq!(params["cursor"], "page2");
    client.handle(Frame::Success {
        id: id.clone(),
        result: json!({"sessions": [{"sessionId": "r2", "cwd": "/srv/proj"}]}),
    });
    assert!(client.take_outgoing().is_empty(), "the last page ends it");
    let ids: Vec<&str> = client
        .state()
        .directory
        .iter()
        .map(|info| info.session_id.as_str())
        .collect();
    assert_eq!(ids, ["r1", "r2"]);
}

/// Closing a session drops its subagents with it, and a late update
/// does not bring either back; deleting one drops its directory row.
#[test]
fn a_closed_session_takes_its_subagents_and_stays_gone() {
    let mut client = opened();
    client.handle(update(
        "s1",
        &json!({"sessionUpdate": "subagent_update", "subagentSessionId": "c1", "name": "explore", "state": "running"}),
    ));
    client.handle(update(
        "c1",
        &json!({"sessionUpdate": "subagent_update", "subagentSessionId": "g1", "name": "explore", "state": "running"}),
    ));
    assert!(client.state().session("g1").is_some());
    let close = client.close_session("s1");
    client.handle(Frame::Success {
        id: n(close),
        result: json!({}),
    });
    for id in ["s1", "c1", "g1"] {
        assert!(client.state().session(id).is_none(), "{id} closed");
    }
    let late = json!({"sessionUpdate": "agent_message_chunk", "content": {"type": "text", "text": "late"}});
    client.handle(update("s1", &late));
    client.handle(update("c1", &late));
    assert!(client.state().session("s1").is_none(), "a late update");
    assert!(client.state().session("c1").is_none(), "a late update");

    let list = client.list_sessions(None, None);
    client.handle(Frame::Success {
        id: n(list),
        result: json!({"sessions": [{"sessionId": "r1", "cwd": "/srv/proj"}]}),
    });
    let delete = client.delete_session("r1");
    client.handle(Frame::Success {
        id: n(delete),
        result: json!({}),
    });
    assert!(client.state().directory.is_empty());
}

/// A compaction starting moves the session, not the transcript; its
/// completion moves both, as a plan does.
#[test]
fn compaction_and_plans_report_the_views_they_move() {
    let mut client = opened();
    let session = || Change::Session { id: "s1".into() };
    let transcript = || Change::Transcript { id: "s1".into() };
    let started = client.handle(update(
        "s1",
        &json!({"sessionUpdate": "_kage/compaction", "phase": "started"}),
    ));
    assert_eq!(started, [session()]);
    assert!(client.state().session("s1").unwrap().compacting);
    let complete = client.handle(update(
        "s1",
        &json!({"sessionUpdate": "_kage/compaction", "phase": "complete", "kept": 2}),
    ));
    assert_eq!(complete, [session(), transcript()]);
    let plan = client.handle(update(
        "s1",
        &json!({"sessionUpdate": "plan", "entries": []}),
    ));
    assert_eq!(plan, [session(), transcript()]);
}

/// A page that names its own cursor as the next one ends the paging
/// with an error instead of asking for itself forever, and
/// withdrawing from an unknown session's queue makes no session.
#[test]
fn a_repeating_cursor_ends_the_listing_with_an_error() {
    let mut client = opened();
    let first = client.list_sessions(None, Some("loop"));
    let _ = client.take_outgoing();
    let changes = client.handle(Frame::Success {
        id: n(first),
        result: json!({"sessions": [], "nextCursor": "loop"}),
    });
    assert!(
        changes
            .iter()
            .any(|change| matches!(change, Change::Failed { request, .. } if *request == first)),
        "a repeated cursor is reported: {changes:?}"
    );
    assert!(client.take_outgoing().is_empty());
    assert!(client.withdraw_queued("nobody", 0).is_empty());
    assert!(client.state().session("nobody").is_none());
}

/// An agent that alternates two cursors must not make the client fetch
/// the same two pages forever.
#[test]
fn alternating_cursors_end_the_listing_with_an_error() {
    let mut client = opened();
    let first = client.list_sessions(None, None);
    let _ = client.take_outgoing();
    client.handle(Frame::Success {
        id: n(first),
        result: json!({"sessions": [], "nextCursor": "a"}),
    });
    let second = request_id(&client.take_outgoing()[0]);
    client.handle(Frame::Success {
        id: n(second),
        result: json!({"sessions": [], "nextCursor": "b"}),
    });
    let third = request_id(&client.take_outgoing()[0]);
    let changes = client.handle(Frame::Success {
        id: n(third),
        result: json!({"sessions": [], "nextCursor": "a"}),
    });
    assert!(
        changes
            .iter()
            .any(|change| matches!(change, Change::Failed { request, .. } if *request == third)),
        "an already requested cursor is reported: {changes:?}"
    );
    assert!(
        client.take_outgoing().is_empty(),
        "an already requested cursor ends the listing"
    );
}

/// Initializing again is a new connection: the old connection's
/// sessions, transcripts and pending requests are discarded, while
/// request ids keep counting so the new connection never reuses one.
#[test]
fn reinitializing_discards_the_previous_connection_state() {
    let mut client = opened();
    assert!(client.state().session("s1").is_some());
    client.handle(update(
        "s1",
        &json!({"sessionUpdate": "agent_message_chunk", "content": {"type": "text", "text": "old"}}),
    ));
    let id = client.initialize(ClientCapabilities::default(), None);
    assert_eq!(id, 3, "request ids keep counting past the old connection");
    assert!(
        client.state().sessions.is_empty(),
        "the transcripts are gone"
    );
    assert!(client.state().protocol_version.is_none());
    let outgoing = client.take_outgoing();
    assert_eq!(outgoing.len(), 1);
    assert_eq!(request_id(&outgoing[0]), 3);
    let Frame::Request { method, .. } = &outgoing[0] else {
        panic!("expected the initialize request");
    };
    assert_eq!(method, "initialize");
}

/// A reconnect keeps what the user typed but never sent: a session's
/// draft and the prompts it held back, without the old transcript.
#[test]
fn reinitializing_keeps_unsent_drafts_and_held_prompts() {
    let mut client = opened();
    client.handle(update(
        "s1",
        &json!({"sessionUpdate": "agent_message_chunk", "content": {"type": "text", "text": "old"}}),
    ));
    let draft = Draft {
        text: "half a thought".to_owned(),
        pastes: vec![Paste::new(1, "pasted")],
        ..Draft::default()
    };
    client.set_draft("s1", draft.clone());
    assert!(matches!(
        client.prompt("s1", vec![ContentBlock::text("now")]),
        PromptOutcome::Sent { .. }
    ));
    assert_eq!(
        client.prompt("s1", vec![ContentBlock::text("later")]),
        PromptOutcome::Queued
    );
    client.initialize(ClientCapabilities::default(), None);
    let session = client
        .state()
        .session("s1")
        .expect("the draft keeps the session");
    assert_eq!(session.draft, Some(draft));
    assert_eq!(session.queue.len(), 1);
    assert!(session.items.is_empty(), "the transcript is gone");
}

/// No end of a run arrives for one that ended while the connection was
/// gone, so a prompt that waits for it goes out once the session is open.
#[test]
fn a_waiting_prompt_goes_out_once_the_session_is_open_again_and_idle() {
    for busy in [false, true] {
        let mut client = opened();
        let run =
            |phase: &str| update("s1", &json!({"sessionUpdate": "_kage/run", "phase": phase}));
        client.handle(run("start"));
        let held = client.prompt("s1", vec![ContentBlock::text("later")]);
        assert_eq!(held, PromptOutcome::Queued);
        let init = client.initialize(ClientCapabilities::default(), None);
        client.handle(Frame::Success {
            id: n(init),
            result: json!({"protocolVersion": 1, "agentCapabilities": {}}),
        });
        let (load, _) = client.load_session("s1", "/srv/proj", &[], None);
        let _ = client.take_outgoing();
        if busy {
            client.handle(run("start"));
        }
        client.handle(Frame::Success {
            id: n(load),
            result: json!({}),
        });
        let sent = client.take_outgoing();
        assert_eq!(sent.is_empty(), busy, "{sent:?}");
        if busy {
            client.handle(run("end"));
            assert_eq!(client.take_outgoing().len(), 1);
        }
        assert!(client.state().session("s1").unwrap().queue.is_empty());
    }
}

/// A request the old connection left pending does not answer after a
/// reinitialize, so it cannot recreate the session it belonged to.
#[test]
fn reinitializing_drops_the_old_connections_pending_request() {
    let mut client = Client::new();
    let init = client.initialize(ClientCapabilities::default(), None);
    client.handle(Frame::Success {
        id: n(init),
        result: json!({"protocolVersion": 1, "agentCapabilities": {}}),
    });
    let PromptOutcome::Sent { request_id: old } =
        client.prompt("s1", vec![ContentBlock::text("old ask")])
    else {
        panic!("expected the prompt to go out");
    };
    let id = client.initialize(ClientCapabilities::default(), None);
    assert_eq!(
        id,
        old + 1,
        "request ids keep counting past the old connection"
    );
    let changes = client.handle(Frame::Success {
        id: n(old),
        result: json!({"stopReason": "end_turn"}),
    });
    assert!(
        changes.is_empty(),
        "the old pending request is gone: {changes:?}"
    );
    assert!(
        !client.state().session("s1").is_some_and(|s| s.running),
        "the old answer does not bring the run back"
    );
}

/// A plan update belongs to the plan already in the transcript, even
/// when a notice landed after it.
#[test]
fn a_plan_update_after_a_notice_replaces_the_plan() {
    let mut client = opened();
    client.handle(update(
        "s1",
        &json!({"sessionUpdate": "plan", "entries": ["one"]}),
    ));
    client.handle(update(
        "s1",
        &json!({"sessionUpdate": "_kage/notice", "tone": "info", "text": "working"}),
    ));
    client.handle(update(
        "s1",
        &json!({"sessionUpdate": "plan", "entries": ["two"]}),
    ));
    let plans: Vec<_> = client
        .state()
        .session("s1")
        .unwrap()
        .items
        .iter()
        .filter_map(|item| match item {
            TranscriptItem::Plan { entries } => Some(entries),
            _ => None,
        })
        .collect();
    assert_eq!(plans.len(), 1, "the update must replace, not append");
    assert_eq!(plans[0], &vec![json!("two")]);
}

#[test]
fn a_reload_replays_history_but_keeps_what_only_the_client_holds() {
    let mut client = opened();
    client.prompt("s1", vec![ContentBlock::text("first")]);
    client.prompt("s1", vec![ContentBlock::text("held")]);
    let draft = Draft {
        text: "typing".to_owned(),
        pastes: vec![Paste::new(1, "pasted")],
        ..Draft::default()
    };
    client.set_draft("s1", draft.clone());
    client.load_session("s1", "/srv/proj", &[], None);
    let session = client.state().session("s1").unwrap();
    assert!(
        session.items.is_empty(),
        "the replay brings the history back"
    );
    assert!(!session.running, "the old run answers on a gone connection");
    assert_eq!(session.queue.len(), 1, "the held prompt stays");
    assert_eq!(session.draft, Some(draft));
    assert_eq!(session.cwd.as_deref(), Some("/srv/proj"));
}

#[test]
fn a_permission_ask_is_held_and_answered_with_the_picked_option() {
    let mut client = opened();
    let ask = Frame::Request {
        id: n(101),
        method: "session/request_permission".into(),
        params: json!({
            "sessionId": "s1",
            "toolCall": {"toolCallId": "call-sh", "title": "shell", "kind": "execute",
                          "status": "pending", "rawInput": {"command": "cargo test"}},
            "options": [
                {"optionId": "allow", "name": "Allow shell", "kind": "allow_once"},
                {"optionId": "reject", "name": "Reject", "kind": "reject_once"},
                {"optionId": "mystery", "name": "Mystery", "kind": "levity"},
            ],
        }),
    };
    let changes = client.handle(ask);
    assert!(
        changes.contains(&kage_client::Change::Permission { id: "s1".into() }),
        "{changes:?}"
    );
    let session = client.state().session("s1").unwrap();
    assert_eq!(session.permissions.len(), 1);
    let held = &session.permissions[0];
    assert_eq!(held.request_id, n(101));
    assert_eq!(held.tool_call.title.as_deref(), Some("shell"));
    assert_eq!(
        held.option_of(kage_acp_wire::PermissionOptionKind::AllowOnce),
        Some("allow"),
        "option_of answers the option id"
    );
    assert_eq!(held.options.len(), 3, "a narrow ask keeps every option");
    assert_eq!(
        held.options[2].kind,
        kage_acp_wire::PermissionOptionKind::Unknown,
        "an unknown kind falls back instead of failing the ask"
    );

    assert_eq!(
        client.reply_permission("s1", n(101), &kage_client::PermissionDecision::Allow),
        vec![
            kage_client::Change::Permission { id: "s1".into() },
            kage_client::Change::Transcript { id: "s1".into() },
        ],
        "the reply reports the ask it closed and the record it wrote"
    );
    let outgoing = client.take_outgoing();
    assert_eq!(
        outgoing.last(),
        Some(&Frame::Success {
            id: n(101),
            result: json!({"outcome": {"outcome": "selected", "optionId": "allow"}}),
        })
    );
    assert!(client.state().session("s1").unwrap().permissions.is_empty());
}

#[test]
fn the_directory_tolerates_an_empty_page_and_a_failure() {
    let mut client = opened();
    let first = client.list_sessions(None, None);
    let _ = client.take_outgoing();
    client.handle(Frame::Success {
        id: n(first),
        result: json!({"sessions": []}),
    });
    assert!(
        client.state().directory.is_empty(),
        "an empty page is empty"
    );

    let second = client.list_sessions(None, None);
    let _ = client.take_outgoing();
    client.handle(Frame::Failure {
        id: n(second),
        error: kage_client::RpcError {
            code: -32000,
            message: "the directory is down".into(),
            data: None,
        },
    });
    assert!(
        client.take_outgoing().is_empty(),
        "a failed listing asks for no retry"
    );
    assert!(client.state().directory.is_empty());
}

/// A failed prompt answer ends the run without appending a fake
/// reply, so the host can surface the error.
#[test]
fn a_failure_answer_to_a_prompt_ends_the_run() {
    let mut client = opened();
    let outcome = client.prompt("s1", vec![ContentBlock::text("go")]);
    assert_eq!(outcome, PromptOutcome::Sent { request_id: 3 });
    assert!(client.state().session("s1").unwrap().running);
    let _ = client.take_outgoing();

    client.handle(Frame::Failure {
        id: n(3),
        error: kage_client::RpcError {
            code: -32000,
            message: "provider exploded".into(),
            data: None,
        },
    });
    let session = client.state().session("s1").unwrap();
    assert!(!session.running, "the failed run ends");
    assert!(
        session
            .items
            .iter()
            .all(|item| !matches!(item, TranscriptItem::Assistant { .. })),
        "no assistant text is invented: {:?}",
        session.items
    );
}

#[test]
fn an_option_change_shows_at_once_and_a_refusal_restores_it() {
    let mut client = opened();
    client.handle(update(
        "s1",
        &json!({
            "sessionUpdate": "config_option_update",
            "configOptions": [{
                "id": "mode", "name": "Mode", "type": "select", "currentValue": "default",
                "options": [{"value": "default", "name": "Default"}, {"value": "plan", "name": "Plan"}],
            }],
        }),
    ));
    let mode = |client: &Client| {
        let session = client.state().session("s1").unwrap();
        (
            session.config_options[0].current_value.clone(),
            session.mode.clone(),
        )
    };
    let (id, shown) = client.set_config_option("s1", "mode", "plan");
    assert_eq!(
        shown,
        vec![kage_client::Change::Session { id: "s1".into() }],
        "the shown value is reported at once"
    );
    assert_eq!(mode(&client), ("plan".into(), Some("plan".into())));
    let error = kage_client::RpcError {
        code: -32602,
        message: "no".into(),
        data: None,
    };
    let changes = client.handle(Frame::Failure {
        id: n(id),
        error: error.clone(),
    });
    assert_eq!(
        changes,
        vec![
            kage_client::Change::Session { id: "s1".into() },
            kage_client::Change::Failed { request: id, error },
        ],
        "the restored value is reported with the refusal"
    );
    assert_eq!(
        mode(&client),
        ("default".into(), Some("default".into())),
        "the refused value is taken back"
    );
}

/// An answer that names no options confirms nothing, so the value
/// shown ahead of it reverts like a refusal does.
#[test]
fn an_answer_without_options_reverts_the_shown_value() {
    let mut client = opened();
    client.handle(update(
        "s1",
        &json!({
            "sessionUpdate": "config_option_update",
            "configOptions": [{
                "id": "mode", "name": "Mode", "type": "select", "currentValue": "default",
                "options": [{"value": "default", "name": "Default"}, {"value": "plan", "name": "Plan"}],
            }],
        }),
    ));
    let mode = |client: &Client| {
        let session = client.state().session("s1").unwrap();
        (
            session.config_options[0].current_value.clone(),
            session.mode.clone(),
        )
    };
    let (id, shown) = client.set_config_option("s1", "mode", "plan");
    assert_eq!(
        shown,
        vec![kage_client::Change::Session { id: "s1".into() }],
        "the shown value is reported at once"
    );
    assert_eq!(mode(&client), ("plan".into(), Some("plan".into())));
    let changes = client.handle(Frame::Success {
        id: n(id),
        result: json!({}),
    });
    assert_eq!(
        changes,
        vec![kage_client::Change::Session { id: "s1".into() }],
        "the revert is reported"
    );
    assert_eq!(
        mode(&client),
        ("default".into(), Some("default".into())),
        "an answer confirming nothing takes the shown value back"
    );
}

fn mode_options(current: &str) -> Value {
    json!({
        "configOptions": [{
            "id": "mode", "name": "Mode", "type": "select", "currentValue": current,
            "options": [
                {"value": "default", "name": "Default"},
                {"value": "plan", "name": "Plan"},
                {"value": "code", "name": "Code"},
            ],
        }],
    })
}

fn mode_update(current: &str) -> Value {
    let mut value = mode_options(current);
    value["sessionUpdate"] = json!("config_option_update");
    value
}

fn shown_mode(client: &Client) -> String {
    client.state().session("s1").unwrap().config_options[0]
        .current_value
        .clone()
}

#[test]
fn a_stale_open_success_keeps_the_newer_replay() {
    let mut client = opened();
    let (older, _) = client.load_session("s1", "/srv/proj", &[], None);
    let (newer, _) = client.load_session("s1", "/srv/proj", &[], None);
    client.handle(Frame::Success {
        id: n(newer),
        result: mode_options("plan"),
    });
    client.handle(Frame::Success {
        id: n(older),
        result: mode_options("default"),
    });
    assert_eq!(
        shown_mode(&client),
        "plan",
        "the older open must not overwrite the newer replay"
    );
}

#[test]
fn an_older_open_success_does_not_apply_while_a_newer_open_is_pending() {
    let mut client = opened();
    let (older, _) = client.load_session("s1", "/srv/proj", &[], None);
    let (newer, _) = client.load_session("s1", "/srv/proj", &[], None);
    client.handle(Frame::Success {
        id: n(older),
        result: mode_options("plan"),
    });
    assert!(
        client
            .state()
            .session("s1")
            .unwrap()
            .config_options
            .is_empty(),
        "the answer of a superseded open must not apply"
    );
    client.handle(Frame::Success {
        id: n(newer),
        result: mode_options("code"),
    });
    assert_eq!(shown_mode(&client), "code", "the newest open applies");
}

#[test]
fn a_stale_config_failure_keeps_the_newer_choice() {
    let mut client = opened();
    client.handle(update("s1", &mode_update("default")));
    let (older, _) = client.set_config_option("s1", "mode", "plan");
    let (newer, _) = client.set_config_option("s1", "mode", "code");
    client.handle(Frame::Success {
        id: n(newer),
        result: mode_options("code"),
    });
    client.handle(Frame::Failure {
        id: n(older),
        error: kage_client::RpcError {
            code: -32602,
            message: "no".into(),
            data: None,
        },
    });
    assert_eq!(
        shown_mode(&client),
        "code",
        "an obsolete failure must not roll back the newer choice"
    );
}

#[test]
fn a_stale_empty_config_success_keeps_the_newer_choice() {
    let mut client = opened();
    client.handle(update("s1", &mode_update("default")));
    let (older, _) = client.set_config_option("s1", "mode", "plan");
    let (newer, _) = client.set_config_option("s1", "mode", "code");
    client.handle(Frame::Success {
        id: n(newer),
        result: mode_options("code"),
    });
    client.handle(Frame::Success {
        id: n(older),
        result: json!({}),
    });
    assert_eq!(
        shown_mode(&client),
        "code",
        "an obsolete answer that confirms nothing must not revert the newer choice"
    );
}

#[test]
fn a_late_prompt_answer_does_not_recreate_a_closed_session() {
    for succeeds in [true, false] {
        let mut client = opened();
        let PromptOutcome::Sent { request_id } =
            client.prompt("s1", vec![ContentBlock::text("hi")])
        else {
            panic!("the idle session starts a run");
        };
        let close = client.close_session("s1");
        client.handle(Frame::Success {
            id: n(close),
            result: json!({}),
        });
        assert!(client.state().session("s1").is_none(), "close removes it");
        if succeeds {
            client.handle(Frame::Success {
                id: n(request_id),
                result: json!({"stopReason": "end_turn"}),
            });
        } else {
            client.handle(Frame::Failure {
                id: n(request_id),
                error: kage_client::RpcError {
                    code: -32603,
                    message: "late".into(),
                    data: None,
                },
            });
        }
        assert!(
            client.state().session("s1").is_none(),
            "a late prompt answer must not recreate it"
        );
    }
}

#[test]
fn closing_a_parent_invalidates_a_childs_pending_answer() {
    let mut client = opened();
    client.handle(update(
        "s1",
        &json!({"sessionUpdate": "subagent_update", "subagentSessionId": "c1",
                "name": "explore", "state": "running"}),
    ));
    assert!(client.state().session("c1").is_some());
    let PromptOutcome::Sent { request_id } = client.prompt("c1", vec![ContentBlock::text("child")])
    else {
        panic!("the idle child starts a run");
    };
    let close = client.close_session("s1");
    client.handle(Frame::Success {
        id: n(close),
        result: json!({}),
    });
    client.handle(Frame::Success {
        id: n(request_id),
        result: json!({"stopReason": "end_turn"}),
    });
    assert!(
        client.state().session("c1").is_none(),
        "a child answer must not recreate the closed child"
    );
}

#[test]
fn a_child_announced_after_its_parent_closed_stays_gone() {
    let mut client = opened();
    let close = client.close_session("s1");
    client.handle(Frame::Success {
        id: n(close),
        result: json!({}),
    });
    client.handle(update(
        "s1",
        &json!({"sessionUpdate": "subagent_update", "subagentSessionId": "c2",
                "name": "explore", "state": "running"}),
    ));
    client.handle(update(
        "c2",
        &json!({"sessionUpdate": "agent_message_chunk",
                "content": {"type": "text", "text": "late"}}),
    ));
    assert!(
        client.state().session("c2").is_none(),
        "a late child of a closed session must not appear"
    );
}

#[test]
fn a_late_permission_ask_does_not_recreate_a_closed_session() {
    let mut client = opened();
    let close = client.close_session("s1");
    client.handle(Frame::Success {
        id: n(close),
        result: json!({}),
    });
    let _ = client.take_outgoing();
    client.handle(Frame::Request {
        id: n(99),
        method: "session/request_permission".into(),
        params: json!({
            "sessionId": "s1",
            "toolCall": {"toolCallId": "call-1"},
            "options": [{"optionId": "reject", "name": "Reject", "kind": "reject_once"}],
        }),
    });
    assert!(
        client.state().session("s1").is_none(),
        "a late ask must not recreate it"
    );
    let outgoing = client.take_outgoing();
    assert_eq!(
        outgoing.len(),
        1,
        "the late ask is answered, not left hanging"
    );
    assert_eq!(
        outgoing[0].to_value()["result"]["outcome"]["outcome"],
        json!("cancelled")
    );
}

#[test]
fn reopening_before_the_close_answers_keeps_the_session() {
    let mut client = opened();
    let close = client.close_session("s1");
    let (open, _) = client.load_session("s1", "/srv/proj", &[], None);
    client.handle(Frame::Success {
        id: n(close),
        result: json!({}),
    });
    client.handle(Frame::Success {
        id: n(open),
        result: json!({}),
    });
    assert!(
        client.state().session("s1").is_some(),
        "the reopen sent after the close must win"
    );
    let _ = client.take_outgoing();
    client.handle(Frame::Request {
        id: n(99),
        method: "session/request_permission".into(),
        params: json!({
            "sessionId": "s1",
            "toolCall": {"toolCallId": "call-1"},
            "options": [{"optionId": "allow", "name": "Allow", "kind": "allow_once"}],
        }),
    });
    assert!(
        client.take_outgoing().is_empty(),
        "the reopened session is not still tombstoned"
    );
}

fn ask(id: u64) -> Frame {
    Frame::Request {
        id: n(id),
        method: "session/request_permission".into(),
        params: json!({
            "sessionId": "s1",
            "toolCall": {"toolCallId": "call-1"},
            "options": [{"optionId": "allow", "name": "Allow", "kind": "allow_once"}],
        }),
    }
}

/// A reattach raises the session's open asks again before the open
/// answers, and those must reach the user, not be cancelled as asks of
/// the closed session.
#[test]
fn an_ask_replayed_before_the_reopen_answers_is_kept() {
    for close_answers_first in [true, false] {
        let mut client = opened();
        let close = client.close_session("s1");
        let close_answer = Frame::Success {
            id: n(close),
            result: json!({}),
        };
        if close_answers_first {
            client.handle(close_answer.clone());
        }
        let (open, _) = client.load_session("s1", "/srv/proj", &[], None);
        if !close_answers_first {
            client.handle(close_answer);
        }
        let _ = client.take_outgoing();
        client.handle(ask(99));
        assert!(client.take_outgoing().is_empty(), "the ask was answered");
        client.handle(Frame::Success {
            id: n(open),
            result: json!({}),
        });
        let session = client.state().session("s1").expect("reopened");
        assert_eq!(session.permissions.len(), 1);
    }
}

/// When the reopen fails, an ask parked on it is cancelled instead of
/// left for the agent to wait on.
#[test]
fn a_failed_reopen_cancels_the_asks_parked_on_it() {
    let mut client = opened();
    let close = client.close_session("s1");
    client.handle(Frame::Success {
        id: n(close),
        result: json!({}),
    });
    let (open, _) = client.load_session("s1", "/srv/proj", &[], None);
    client.handle(ask(99));
    let _ = client.take_outgoing();
    client.handle(Frame::Failure {
        id: n(open),
        error: kage_client::RpcError {
            code: -32000,
            message: "gone".into(),
            data: None,
        },
    });
    let answers = client.take_outgoing();
    assert!(
        answers.iter().any(|frame| matches!(
            frame,
            Frame::Success { id, result } if *id == n(99) && result["outcome"]["outcome"] == "cancelled"
        )),
        "{answers:#?}"
    );
}

#[test]
fn a_reopen_keeps_the_replay_streamed_before_its_answer() {
    let mut client = opened();
    let close = client.close_session("s1");
    client.handle(Frame::Success {
        id: n(close),
        result: json!({}),
    });
    let (open, _) = client.load_session("s1", "/srv/proj", &[], None);
    client.handle(update(
        "s1",
        &json!({"sessionUpdate": "agent_message_chunk",
                "content": {"type": "text", "text": "replayed"}}),
    ));
    client.handle(Frame::Success {
        id: n(open),
        result: json!({}),
    });
    let session = client.state().session("s1").expect("reopened");
    assert!(
        matches!(
            session.items.last(),
            Some(TranscriptItem::Assistant { text }) if text == "replayed"
        ),
        "the replay streamed during the open must survive it: {:?}",
        session.items
    );
}

#[test]
fn a_close_answered_after_the_reopen_keeps_the_session() {
    let mut client = opened();
    let close = client.close_session("s1");
    let (open, _) = client.load_session("s1", "/srv/proj", &[], None);
    client.handle(Frame::Success {
        id: n(open),
        result: json!({}),
    });
    client.handle(Frame::Success {
        id: n(close),
        result: json!({}),
    });
    assert!(
        client.state().session("s1").is_some(),
        "the newer reopen must survive a late close answer"
    );
    let _ = client.take_outgoing();
    client.handle(Frame::Request {
        id: n(99),
        method: "session/request_permission".into(),
        params: json!({
            "sessionId": "s1",
            "toolCall": {"toolCallId": "call-1"},
            "options": [{"optionId": "allow", "name": "Allow", "kind": "allow_once"}],
        }),
    });
    assert!(
        client.take_outgoing().is_empty(),
        "an ask of the reopened session is not cancelled as closed"
    );
}

#[test]
fn a_failed_reopen_of_a_closed_session_leaves_it_closed() {
    let mut client = opened();
    let close = client.close_session("s1");
    client.handle(Frame::Success {
        id: n(close),
        result: json!({}),
    });
    let (open, _) = client.load_session("s1", "/srv/proj", &[], None);
    client.handle(Frame::Failure {
        id: n(open),
        error: kage_client::RpcError {
            code: -32603,
            message: "gone".into(),
            data: None,
        },
    });
    assert!(
        client.state().session("s1").is_none(),
        "a refused reopen must not leave a session behind"
    );
}

#[test]
fn a_stale_config_answer_does_not_overwrite_a_reopened_session() {
    let mut client = opened();
    client.handle(update("s1", &mode_update("default")));
    let (stale, _) = client.set_config_option("s1", "mode", "plan");
    let (open, _) = client.load_session("s1", "/srv/proj", &[], None);
    client.handle(Frame::Success {
        id: n(open),
        result: mode_options("default"),
    });
    client.handle(Frame::Success {
        id: n(stale),
        result: mode_options("plan"),
    });
    assert_eq!(
        shown_mode(&client),
        "default",
        "an answer from before the open must not move the options again"
    );
}

/// The mode an agent reports through either surface moves both: a
/// `config_option_update` moves the current mode, and a
/// `current_mode_update` moves the mode option.
#[test]
fn either_mode_report_keeps_the_mode_and_its_option_together() {
    let mut client = opened();
    let options = |current: &str| {
        json!({
            "sessionUpdate": "config_option_update",
            "configOptions": [{
                "id": "mode", "name": "Mode", "type": "select", "currentValue": current,
                "options": [{"value": "code", "name": "Code"}, {"value": "plan", "name": "Plan"}],
            }],
        })
    };
    let mode = |client: &Client| {
        let session = client.state().session("s1").unwrap();
        (
            session.config_options[0].current_value.clone(),
            session.mode.clone(),
        )
    };
    client.handle(update("s1", &options("plan")));
    assert_eq!(mode(&client), ("plan".into(), Some("plan".into())));
    client.handle(update("s1", &options("code")));
    assert_eq!(
        mode(&client),
        ("code".into(), Some("code".into())),
        "an option report moves the current mode"
    );
    client.handle(update(
        "s1",
        &json!({"sessionUpdate": "current_mode_update", "currentModeId": "plan"}),
    ));
    assert_eq!(
        mode(&client),
        ("plan".into(), Some("plan".into())),
        "a mode report moves the option"
    );
}

#[test]
fn a_failed_reopen_drops_the_children_its_replay_announced() {
    let mut client = opened();
    let close = client.close_session("s1");
    client.handle(Frame::Success {
        id: n(close),
        result: json!({}),
    });
    let (open, _) = client.load_session("s1", "/srv/proj", &[], None);
    client.handle(update(
        "s1",
        &json!({"sessionUpdate": "subagent_update", "subagentSessionId": "c2",
                "name": "explore", "state": "running"}),
    ));
    assert!(
        client.state().session("c2").is_some(),
        "the replay announces it"
    );
    client.handle(Frame::Failure {
        id: n(open),
        error: kage_client::RpcError {
            code: -32603,
            message: "gone".into(),
            data: None,
        },
    });
    assert!(
        client.state().session("s1").is_none(),
        "a refused reopen must not leave the session behind"
    );
    assert!(
        client.state().session("c2").is_none(),
        "a refused reopen must not leave a replayed child behind"
    );
}

#[test]
fn a_reopen_lets_a_replayed_childs_updates_in() {
    let mut client = opened();
    client.handle(update(
        "s1",
        &json!({"sessionUpdate": "subagent_update", "subagentSessionId": "c1",
                "name": "explore", "state": "running"}),
    ));
    client.handle(update(
        "c1",
        &json!({"sessionUpdate": "agent_message_chunk",
                "content": {"type": "text", "text": "before"}}),
    ));
    let close = client.close_session("s1");
    client.handle(Frame::Success {
        id: n(close),
        result: json!({}),
    });
    assert!(
        client.state().session("c1").is_none(),
        "the close removes it"
    );
    let (open, _) = client.load_session("s1", "/srv/proj", &[], None);
    client.handle(update(
        "s1",
        &json!({"sessionUpdate": "subagent_update", "subagentSessionId": "c1",
                "name": "explore", "state": "running"}),
    ));
    client.handle(update(
        "c1",
        &json!({"sessionUpdate": "agent_message_chunk",
                "content": {"type": "text", "text": "after"}}),
    ));
    client.handle(Frame::Success {
        id: n(open),
        result: json!({}),
    });
    let child = client
        .state()
        .session("c1")
        .expect("the replayed child returns");
    assert!(
        matches!(
            child.items.last(),
            Some(TranscriptItem::Assistant { text }) if text == "after"
        ),
        "the replayed child's updates must survive the close: {:?}",
        child.items
    );
}

#[test]
fn a_failed_reopen_does_not_leave_its_child_resurrectable() {
    let mut client = opened();
    client.handle(update(
        "s1",
        &json!({"sessionUpdate": "subagent_update", "subagentSessionId": "c1",
                "name": "explore", "state": "running"}),
    ));
    let close = client.close_session("s1");
    client.handle(Frame::Success {
        id: n(close),
        result: json!({}),
    });
    let (open, _) = client.load_session("s1", "/srv/proj", &[], None);
    client.handle(update(
        "s1",
        &json!({"sessionUpdate": "subagent_update", "subagentSessionId": "c1",
                "name": "explore", "state": "running"}),
    ));
    let (child_open, _) = client.load_session("c1", "/srv/proj", &[], None);
    client.handle(Frame::Success {
        id: n(child_open),
        result: json!({}),
    });
    assert!(
        client
            .state()
            .session("c1")
            .is_some_and(|child| child.opened),
        "the child is opened on its own"
    );
    client.handle(Frame::Failure {
        id: n(open),
        error: kage_client::RpcError {
            code: -32603,
            message: "gone".into(),
            data: None,
        },
    });
    assert!(
        client.state().session("s1").is_none(),
        "the refused reopen leaves no parent"
    );
    assert!(
        client.state().session("c1").is_none(),
        "the refused reopen takes the child with it"
    );
    client.handle(update(
        "c1",
        &json!({"sessionUpdate": "agent_message_chunk",
                "content": {"type": "text", "text": "late"}}),
    ));
    assert!(
        client.state().session("c1").is_none(),
        "a late update must not bring the child back: {:?}",
        client.state().session("c1")
    );
}

#[test]
fn a_failed_reopen_lets_a_pending_childs_open_finish() {
    let mut client = opened();
    let close = client.close_session("s1");
    client.handle(Frame::Success {
        id: n(close),
        result: json!({}),
    });
    let (open, _) = client.load_session("s1", "/srv/proj", &[], None);
    client.handle(update(
        "s1",
        &json!({"sessionUpdate": "subagent_update", "subagentSessionId": "c1",
                "name": "explore", "state": "running"}),
    ));
    let (child_open, _) = client.load_session("c1", "/srv/proj", &[], None);
    client.handle(Frame::Failure {
        id: n(open),
        error: kage_client::RpcError {
            code: -32603,
            message: "gone".into(),
            data: None,
        },
    });
    assert!(
        client.state().session("s1").is_none(),
        "the refused reopen leaves no parent"
    );
    assert!(
        client.state().session("c1").is_none(),
        "the refused reopen takes the child with it"
    );
    client.handle(update(
        "c1",
        &json!({"sessionUpdate": "agent_message_chunk",
                "content": {"type": "text", "text": "replayed"}}),
    ));
    assert!(
        client.state().session("c1").is_some(),
        "the child's own open keeps its replay coming"
    );
    client.handle(Frame::Success {
        id: n(child_open),
        result: json!({}),
    });
    let child = client
        .state()
        .session("c1")
        .expect("the child opens on its own");
    assert!(child.opened, "its answer opens it");
    assert!(
        matches!(
            child.items.last(),
            Some(TranscriptItem::Assistant { text }) if text == "replayed"
        ),
        "its replay survives the parent's failure: {:?}",
        child.items
    );
}

#[test]
fn a_closed_child_stays_closed_while_its_parent_runs() {
    let mut client = opened();
    client.handle(update(
        "s1",
        &json!({"sessionUpdate": "subagent_update", "subagentSessionId": "c1",
                "name": "explore", "state": "running"}),
    ));
    let close = client.close_session("c1");
    client.handle(Frame::Success {
        id: n(close),
        result: json!({}),
    });
    assert!(client.state().session("c1").is_none(), "the child closes");
    client.handle(update(
        "s1",
        &json!({"sessionUpdate": "subagent_update", "subagentSessionId": "c1",
                "name": "explore", "state": "done"}),
    ));
    client.handle(update(
        "c1",
        &json!({"sessionUpdate": "agent_message_chunk",
                "content": {"type": "text", "text": "late"}}),
    ));
    assert!(
        client.state().session("c1").is_none(),
        "a live parent's announcement must not reopen a closed child"
    );
}

#[test]
fn a_late_close_answer_keeps_a_replayed_child_of_the_reopened_parent() {
    let mut client = opened();
    client.handle(update(
        "s1",
        &json!({"sessionUpdate": "subagent_update", "subagentSessionId": "c1",
                "name": "explore", "state": "running"}),
    ));
    let close = client.close_session("s1");
    let (open, _) = client.load_session("s1", "/srv/proj", &[], None);
    client.handle(update(
        "s1",
        &json!({"sessionUpdate": "subagent_update", "subagentSessionId": "c1",
                "name": "explore", "state": "running"}),
    ));
    client.handle(Frame::Success {
        id: n(close),
        result: json!({}),
    });
    client.handle(update(
        "c1",
        &json!({"sessionUpdate": "agent_message_chunk",
                "content": {"type": "text", "text": "replayed"}}),
    ));
    client.handle(Frame::Success {
        id: n(open),
        result: json!({}),
    });
    let child = client
        .state()
        .session("c1")
        .expect("the replayed child survives");
    assert!(
        matches!(
            child.items.last(),
            Some(TranscriptItem::Assistant { text }) if text == "replayed"
        ),
        "the replayed child's update must survive the stale close: {:?}",
        child.items
    );
}

#[test]
fn a_late_open_answer_keeps_a_newer_config_choice() {
    let mut client = opened();
    client.handle(update("s1", &mode_update("default")));
    let (open, _) = client.load_session("s1", "/srv/proj", &[], None);
    let (config, _) = client.set_config_option("s1", "mode", "plan");
    client.handle(Frame::Success {
        id: n(config),
        result: mode_options("plan"),
    });
    client.handle(Frame::Success {
        id: n(open),
        result: mode_options("default"),
    });
    assert_eq!(
        shown_mode(&client),
        "plan",
        "an open older than the config choice must not overwrite it"
    );
}

#[test]
fn a_late_close_answer_keeps_a_replayed_grandchild_of_the_reopened_child() {
    let mut client = opened();
    client.handle(update(
        "s1",
        &json!({"sessionUpdate": "subagent_update", "subagentSessionId": "c1",
                "name": "explore", "state": "running"}),
    ));
    client.handle(update(
        "c1",
        &json!({"sessionUpdate": "subagent_update", "subagentSessionId": "g1",
                "name": "explore", "state": "running"}),
    ));
    let close = client.close_session("s1");
    let (open, _) = client.load_session("c1", "/srv/proj", &[], None);
    client.handle(Frame::Success {
        id: n(close),
        result: json!({}),
    });
    client.handle(update(
        "g1",
        &json!({"sessionUpdate": "agent_message_chunk",
                "content": {"type": "text", "text": "replayed"}}),
    ));
    client.handle(Frame::Success {
        id: n(open),
        result: json!({}),
    });
    let grandchild = client
        .state()
        .session("g1")
        .expect("the replayed grandchild survives");
    assert!(
        matches!(
            grandchild.items.last(),
            Some(TranscriptItem::Assistant { text }) if text == "replayed"
        ),
        "the replayed grandchild's update must survive the stale close: {:?}",
        grandchild.items
    );
}

#[test]
fn a_session_another_kage_records_reads_read_only_until_it_is_let_go() {
    let mut client = opened();
    let marked = client.handle(update(
        "s1",
        &json!({
            "sessionUpdate": "_kage/notice",
            "tone": "warn",
            "text": "held elsewhere",
            "kind": kage_acp_wire::READ_ONLY_NOTICE_KIND,
        }),
    ));
    let session = client.state().session("s1").unwrap();
    assert_eq!(session.read_only.as_deref(), Some("held elsewhere"));
    assert!(
        matches!(&session.items[..], [TranscriptItem::Notice { text, .. }] if text == "held elsewhere"),
        "the notice still shows: {:?}",
        session.items
    );
    assert!(!marked.contains(&Change::Released { id: "s1".into() }));

    let released = client.handle(update(
        "s1",
        &json!({
            "sessionUpdate": "_kage/notice",
            "tone": "info",
            "text": "let go",
            "kind": kage_acp_wire::RELEASED_NOTICE_KIND,
        }),
    ));
    assert!(released.contains(&Change::Released { id: "s1".into() }));
    assert_eq!(client.state().session("s1").unwrap().read_only, None);
}

#[test]
fn a_failed_load_of_an_unopened_session_keeps_its_directory() {
    let mut client = opened();
    let (request, _) = client.load_session("rec", "/srv/other", &[], None);
    client.handle(Frame::Failure {
        id: n(request),
        error: kage_client::RpcError {
            code: -32603,
            message: "locked".into(),
            data: None,
        },
    });
    assert_eq!(
        client.state().session("rec").unwrap().cwd.as_deref(),
        Some("/srv/other")
    );
}

#[test]
fn older_pages_land_before_a_windowed_load_until_the_start() {
    let mut client = opened();
    let chunk = |text: &str| {
        json!({
            "sessionUpdate": "agent_message_chunk",
            "content": {"type": "text", "text": text},
        })
    };
    let prompt = |text: &str| {
        json!({
            "sessionUpdate": "user_message_chunk",
            "content": {"type": "text", "text": text},
        })
    };
    client.handle(update(
        "s1",
        &json!({
            "sessionUpdate": "_kage/notice",
            "tone": "info",
            "text": "2 earlier prompts and their replies are not shown",
            "kind": kage_acp_wire::HISTORY_NOTICE_KIND,
        }),
    ));
    client.handle(update("s1", &prompt("third")));
    client.handle(update(
        "s1",
        &json!({"sessionUpdate": "session_info_update", "historyCursor": 4, "historyEnd": 6}),
    ));
    let session = client.state().session("s1").unwrap();
    assert_eq!(session.older, Some(4));
    assert_eq!(
        session.items.len(),
        1,
        "the notice is no item: {:?}",
        session.items
    );

    let asked = client.load_older("s1", 2).expect("an older page exists");
    assert_eq!(client.load_older("s1", 2), None, "one page at a time");
    let _ = client.take_outgoing();
    let changes = client.handle(Frame::Success {
        id: n(asked),
        result: json!({
            "updates": [prompt("second"), chunk("second reply")],
            "cursor": 2,
        }),
    });
    assert!(changes.contains(&Change::Prepended {
        id: "s1".into(),
        count: 2,
    }));
    let session = client.state().session("s1").unwrap();
    assert!(
        matches!(&session.items[..], [
            TranscriptItem::User { content, .. },
            TranscriptItem::Assistant { text },
            TranscriptItem::User { .. },
        ] if texts(content) == ["second"] && text == "second reply"),
        "{:?}",
        session.items
    );
    assert_eq!((session.older, session.prepended), (Some(2), 2));

    let asked = client.load_older("s1", 2).unwrap();
    client.handle(Frame::Success {
        id: n(asked),
        result: json!({"updates": [prompt("first")]}),
    });
    let session = client.state().session("s1").unwrap();
    assert_eq!((session.older, session.prepended), (None, 3));
    assert_eq!(client.load_older("s1", 2), None, "the start was reached");
}

#[test]
fn unloading_drops_an_idle_transcript_and_reloading_brings_back_its_window() {
    let mut client = opened();
    client.handle(update(
        "s1",
        &json!({"sessionUpdate": "agent_message_chunk", "content": {"type": "text", "text": "done"}}),
    ));
    client.handle(Frame::Request {
        id: n(70),
        method: "session/request_permission".into(),
        params: json!({
            "sessionId": "s1",
            "toolCall": {"toolCallId": "call", "title": "shell"},
            "options": [{"optionId": "yes", "name": "Allow", "kind": "allow_once"}],
        }),
    });
    assert!(!client.unload("s1"), "an open ask keeps the transcript");
    assert_eq!(client.state().session("s1").unwrap().items.len(), 1);

    client.reply_permission("s1", n(70), &kage_client::PermissionDecision::Allow);
    let _ = client.take_outgoing();
    assert!(
        client.unload("s1"),
        "an idle session lets go of its transcript"
    );
    let session = client.state().session("s1").unwrap();
    assert!(session.items.is_empty() && session.unloaded);
    assert!(
        !client.unload("s1"),
        "an unloaded session has nothing left to drop"
    );

    client.handle(update(
        "s1",
        &json!({"sessionUpdate": "agent_message_chunk", "content": {"type": "text", "text": "later"}}),
    ));
    client.handle(Frame::Request {
        id: n(71),
        method: "session/request_permission".into(),
        params: json!({
            "sessionId": "s1",
            "toolCall": {"toolCallId": "call2", "title": "shell"},
            "options": [{"optionId": "yes", "name": "Allow", "kind": "allow_once"}],
        }),
    });
    let session = client.state().session("s1").unwrap();
    assert!(
        session.items.len() == 1 && session.permissions.len() == 1,
        "an unloaded session keeps its asks and collects what arrives"
    );

    let asked = client
        .reload("s1", 256)
        .expect("an unloaded session reloads");
    assert_eq!(client.reload("s1", 256), None, "one reload at a time");
    assert!(client.take_outgoing().iter().any(|frame| matches!(frame,
        Frame::Request { method, params, .. }
            if method == "_kage/session/history" && params["cursor"] == u64::MAX)));
    let changes = client.handle(Frame::Success {
        id: n(asked),
        result: json!({
            "updates": [
                {"sessionUpdate": "user_message_chunk", "content": {"type": "text", "text": "go"}},
                {"sessionUpdate": "agent_message_chunk", "content": {"type": "text", "text": "done later"}},
                {"sessionUpdate": "user_message_chunk", "content": {"type": "text", "text": "next"}},
                {"sessionUpdate": "agent_message_chunk", "content": {"type": "text", "text": "streaming done"}},
            ],
            "cursor": 7,
        }),
    });
    assert!(changes.contains(&Change::Transcript { id: "s1".into() }));
    let session = client.state().session("s1").unwrap();
    assert!(!session.unloaded);
    assert!(
        matches!(&session.items[..], [
            TranscriptItem::User { .. },
            TranscriptItem::Assistant { text: done },
            TranscriptItem::User { content, .. },
            TranscriptItem::Assistant { text: streaming },
        ] if done == "done later" && texts(content) == ["next"] && streaming == "streaming done"),
        "the recorded window replaces what streamed meanwhile: {:?}",
        session.items
    );
    assert_eq!((session.older, session.prepended), (Some(7), 0));
    assert_eq!(
        session.permissions.len(),
        1,
        "the ask that arrived meanwhile survives the reload"
    );
    assert_eq!(client.reload("s1", 256), None, "a loaded session stays");
}

#[test]
fn a_failed_reload_can_be_asked_again() {
    let mut client = opened();
    assert!(client.unload("s1"));
    let asked = client.reload("s1", 256).unwrap();
    client.handle(Frame::Failure {
        id: n(asked),
        error: kage_client::RpcError::new(-32603, "gone"),
    });
    client.handle(update(
        "s1",
        &json!({"sessionUpdate": "agent_message_chunk", "content": {"type": "text", "text": "after"}}),
    ));
    let session = client.state().session("s1").unwrap();
    assert!(session.unloaded && session.items.len() == 1);
    assert!(client.reload("s1", 256).is_some());
}

#[test]
fn a_window_read_before_a_rewind_does_not_land_over_it() {
    let mut client = opened();
    assert!(client.unload("s1"));
    let asked = client.reload("s1", 256).unwrap();
    client.handle(update(
        "s1",
        &json!({"sessionUpdate": "_kage/session_replaced"}),
    ));
    client.handle(update(
        "s1",
        &json!({"sessionUpdate": "user_message_chunk", "content": {"type": "text", "text": "kept"}}),
    ));
    client.handle(Frame::Success {
        id: n(asked),
        result: json!({"updates": [
            {"sessionUpdate": "user_message_chunk", "content": {"type": "text", "text": "kept"}},
            {"sessionUpdate": "user_message_chunk", "content": {"type": "text", "text": "rewound away"}},
        ]}),
    });
    let session = client.state().session("s1").unwrap();
    assert!(!session.unloaded, "the replay is the session's window");
    assert_eq!(session.items.len(), 1, "{:?}", session.items);
}

#[test]
fn a_session_of_an_external_agent_keeps_its_transcript() {
    let mut client = opened();
    let asked = client.new_session_with_external_agent("/srv/proj", &[], "other");
    client.handle(Frame::Success {
        id: n(asked),
        result: json!({"sessionId": "x1"}),
    });
    client.handle(update(
        "x1",
        &json!({"sessionUpdate": "agent_message_chunk", "content": {"type": "text", "text": "hi"}}),
    ));
    assert!(
        !client.unload("x1"),
        "kage records no pages to bring it back from"
    );
    assert_eq!(client.state().session("x1").unwrap().items.len(), 1);
}

#[test]
fn a_window_that_lands_during_a_run_waits_for_the_run_to_end() {
    let mut client = opened();
    assert!(client.unload("s1"));
    let asked = client.reload("s1", 256).unwrap();
    client.handle(update(
        "s1",
        &json!({"sessionUpdate": "_kage/turn", "phase": "start"}),
    ));
    client.handle(Frame::Success {
        id: n(asked),
        result: json!({"updates": [
            {"sessionUpdate": "user_message_chunk", "content": {"type": "text", "text": "old"}},
        ]}),
    });
    let session = client.state().session("s1").unwrap();
    assert!(session.unloaded && session.items.is_empty());
    client.handle(update(
        "s1",
        &json!({"sessionUpdate": "_kage/turn", "phase": "end"}),
    ));
    assert!(client.reload("s1", 256).is_some());
}

#[test]
fn an_unloaded_session_collects_a_run_until_it_is_over() {
    let mut client = opened();
    assert!(client.unload("s1"));
    for value in [
        json!({"sessionUpdate": "_kage/run", "phase": "start"}),
        json!({"sessionUpdate": "_kage/turn", "phase": "start"}),
        json!({"sessionUpdate": "user_message_chunk", "content": {"type": "text", "text": "next"}}),
        json!({"sessionUpdate": "agent_message_chunk", "content": {"type": "text", "text": "streaming"}}),
        json!({"sessionUpdate": "_kage/turn", "phase": "end", "reason": "tool_calls"}),
    ] {
        client.handle(update("s1", &value));
    }
    let session = client.state().session("s1").unwrap();
    assert_eq!(session.items.len(), 3, "{:?}", session.items);
    assert_eq!(
        client.reload("s1", 256),
        None,
        "between the turns of a run another client drives, the window waits"
    );
    assert!(!client.unload("s1"), "the run is still under way");

    client.handle(update(
        "s1",
        &json!({"sessionUpdate": "_kage/run", "phase": "end", "stopReason": "end_turn"}),
    ));
    assert!(
        client.unload("s1"),
        "what the run collected goes once it ends"
    );
    assert!(client.state().session("s1").unwrap().items.is_empty());
    assert!(client.reload("s1", 256).is_some());
}

#[test]
fn a_run_that_was_stopped_says_when_it_ended() {
    let mut client = opened();
    for value in [
        json!({"sessionUpdate": "_kage/run", "phase": "start"}),
        json!({"sessionUpdate": "user_message_chunk", "content": {"type": "text", "text": "go"}}),
        json!({"sessionUpdate": "_kage/turn", "phase": "end", "reason": "tool_calls"}),
        json!({
            "sessionUpdate": "_kage/run", "phase": "end", "stopReason": "cancelled",
            "turn": "01J00000000000000000000000", "at": 1_700_000_000, "tookMs": 2_500,
        }),
    ] {
        client.handle(update("s1", &value));
    }
    let items = &client.state().session("s1").unwrap().items;
    assert!(
        matches!(
            items.last(),
            Some(TranscriptItem::TurnEnd {
                reason: None,
                at: Some(1_700_000_000),
                took_ms: Some(2_500),
                ..
            })
        ),
        "{items:?}"
    );
}

#[test]
fn a_call_no_run_works_on_any_more_is_over() {
    let status = |client: &Client, id: &str| {
        let items = &client.state().session(id).unwrap().items;
        let call = items.iter().rev().find_map(|item| match item {
            TranscriptItem::ToolCall(call) => Some(call.status),
            _ => None,
        });
        call.expect("no call")
    };
    let call = json!({
        "sessionUpdate": "tool_call", "toolCallId": "t1", "title": "shell", "status": "in_progress",
    });
    let mut client = opened();
    client.handle(update(
        "s1",
        &json!({"sessionUpdate": "_kage/run", "phase": "start"}),
    ));
    client.handle(update("s1", &call));
    assert_eq!(status(&client, "s1"), ToolCallStatus::InProgress);
    client.handle(update(
        "s1",
        &json!({"sessionUpdate": "_kage/run", "phase": "end", "stopReason": "cancelled"}),
    ));
    assert_eq!(status(&client, "s1"), ToolCallStatus::Failed);

    let agent = |state: &str| {
        json!({
            "sessionUpdate": "subagent_update", "subagentSessionId": "c1", "name": "explore",
            "state": state,
        })
    };
    client.handle(update("s1", &agent("running")));
    client.handle(update("c1", &call));
    assert_eq!(status(&client, "c1"), ToolCallStatus::InProgress);
    client.handle(update("s1", &agent("cancelled")));
    assert_eq!(status(&client, "c1"), ToolCallStatus::Failed);
}

#[test]
fn a_field_lands_on_the_turn_it_names() {
    let mut client = Client::new();
    let field = |turn: &str, text: &str| {
        json!({
            "sessionUpdate": "_kage/turn_field", "turn": turn,
            "package": "demo", "name": "speed", "text": text,
        })
    };
    for turn in ["t1", "t2"] {
        for sent in [
            json!({"sessionUpdate": "_kage/run", "phase": "start"}),
            json!({"sessionUpdate": "_kage/turn", "phase": "end"}),
            json!({"sessionUpdate": "_kage/run", "phase": "end", "turn": turn}),
        ] {
            client.handle(update("s", &sent));
        }
    }
    client.handle(update("s", &field("t1", "1 t/s")));
    client.handle(update("s", &field("t2", "2 t/s")));
    client.handle(update("s", &field("t1", "3 t/s")));
    let shown: Vec<_> = client.state().sessions["s"]
        .items
        .iter()
        .filter_map(|item| match item {
            TranscriptItem::TurnEnd { turn, fields, .. } => {
                Some((turn.clone().unwrap(), fields[0].text.clone()))
            }
            _ => None,
        })
        .collect();
    assert_eq!(
        shown,
        [("t1".into(), "3 t/s".into()), ("t2".into(), "2 t/s".into())]
    );
}

#[test]
fn a_field_shows_a_turn_that_ended_before_any_reply() {
    let mut client = Client::new();
    for sent in [
        json!({"sessionUpdate": "user_message_chunk", "content": {"type": "text", "text": "go"}}),
        json!({"sessionUpdate": "_kage/run", "phase": "start"}),
        json!({
            "sessionUpdate": "_kage/run", "phase": "end",
            "turn": "t1", "at": 1_700_000_000, "tookMs": 2_000,
        }),
    ] {
        client.handle(update("s", &sent));
    }
    let field = json!({
        "sessionUpdate": "_kage/turn_field", "turn": "t1",
        "package": "demo", "name": "speed", "text": "0 t/s",
    });
    client.handle(update("s", &field));
    assert!(matches!(
        client.state().sessions["s"].items.last(),
        Some(TranscriptItem::TurnEnd { took_ms: Some(2_000), fields, .. }) if fields.len() == 1
    ));
}

#[test]
fn what_kage_told_the_model_is_not_shown_as_a_prompt() {
    let mut client = Client::new();
    let report = "<agent name=\"general\" session=\"01ARZ3NDEKTSV4RRFFQ69G5FAV\" \
        state=\"completed\">\nall done\n</agent>";
    for text in [
        "[plan mode on] Plan before changing anything.",
        &format!("and then this\n\n{report}"),
    ] {
        let chunk = json!({
            "sessionUpdate": "user_message_chunk",
            "content": {"type": "text", "text": text},
        });
        client.handle(update("s1", &chunk));
    }
    let shell = json!({
        "sessionUpdate": "_kage/shell", "command": "ls", "finished": true,
        "output": "a.rs", "exitCode": 0,
    });
    client.handle(update("s1", &shell));
    let items = &client.state().session("s1").unwrap().items;
    let shown: Vec<_> = items
        .iter()
        .map(|item| match item {
            TranscriptItem::User { content, .. } => content[0].as_text().unwrap(),
            TranscriptItem::Injected(Injected::Note { label, .. }) => label,
            TranscriptItem::Injected(Injected::Report(report)) => &report.body,
            TranscriptItem::Injected(Injected::Shell(run)) => &run.output,
            other => panic!("unexpected {other:?}"),
        })
        .collect();
    assert_eq!(
        shown,
        ["Plan mode is on.", "and then this", "all done", "a.rs"]
    );
}
