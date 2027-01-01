//! Withdrawal requests preserve host queue outcomes and original attachments.

use kage_client::wire::{ClientCapabilities, ContentBlock, PromptDelivery, SESSION_BUSY};
use kage_client::{Change, Client, Frame, RequestId, RpcError, TranscriptItem};
use serde_json::{Value, json};

#[test]
fn host_withdrawal_returns_the_original_prompt_to_its_session() {
    let mut client = Client::new();
    let request = client.withdraw_prompt("session", PromptDelivery::Steer);
    assert_eq!(
        client.take_outgoing(),
        [Frame::Request {
            id: RequestId::Number(request),
            method: "_kage/prompt/withdraw".into(),
            params: json!({"sessionId": "session", "delivery": "steer"}),
        }]
    );
    let content = json!([
        {"type": "text", "text": "edit this"},
        {"type": "image", "mimeType": "image/png", "data": "AAAA"}
    ]);
    let changes = client.handle(Frame::Success {
        id: RequestId::Number(request),
        result: json!({"delivery": "steer", "content": content}),
    });
    assert!(
        matches!(&changes[..], [Change::PromptWithdrawn { session_id, delivery: PromptDelivery::Steer, content, .. }] if session_id == "session" && content.len() == 2)
    );
    assert_eq!(changes[0].session_id(), Some("session"));
}

#[test]
fn an_empty_withdrawal_result_preserves_the_actual_host_outcome() {
    let mut client = Client::new();
    let request = client.withdraw_prompt("session", PromptDelivery::Steer);
    let changes = client.handle(Frame::Success {
        id: RequestId::Number(request),
        result: json!({"delivery": "steer"}),
    });
    assert!(
        matches!(&changes[..], [Change::PromptWithdrawn { content, .. }] if content.is_empty())
    );
}

#[test]
fn malformed_withdrawal_answers_report_failure_without_returning_a_prompt() {
    let mut client = Client::new();
    let request = client.withdraw_prompt("session", PromptDelivery::Steer);
    let changes = client.handle(Frame::Success {
        id: RequestId::Number(request),
        result: json!({"delivery": "invalid"}),
    });
    assert!(matches!(&changes[..], [Change::Failed { request: id, .. }] if *id == request));
}

fn answer(client: &mut Client, id: u64, result: Value) -> Vec<Change> {
    let id = RequestId::Number(id);
    client.handle(Frame::Success { id, result })
}

fn connect(client: &mut Client) {
    let id = client.initialize(ClientCapabilities::default(), None);
    let steers = json!({"protocolVersion": 1, "agentCapabilities": {"steer": true}});
    answer(client, id, steers);
}

fn update(client: &mut Client, update: &Value) -> Vec<Change> {
    client.handle(Frame::Notification {
        method: "session/update".into(),
        params: json!({"sessionId": "s1", "update": update}),
    })
}

fn say(text: &str) -> Vec<ContentBlock> {
    vec![ContentBlock::text(text)]
}

fn returned(changes: &[Change]) -> Vec<&str> {
    let texts = changes.iter().filter_map(|change| match change {
        Change::PromptReturned { content, .. } => content[0].as_text(),
        _ => None,
    });
    texts.collect()
}

#[test]
fn a_steer_the_stopped_run_never_read_comes_back() {
    let mut client = Client::new();
    connect(&mut client);
    let _ = client.prompt("s1", say("go"));
    client.steer("s1", say("also the docs")).unwrap();
    let withdrawn = json!({
        "sessionUpdate": "_kage/prompt_withdrawn", "delivery": "steer",
        "content": [{"type": "text", "text": "also the docs"}],
    });
    let changes = update(&mut client, &withdrawn);
    assert_eq!(returned(&changes), ["also the docs"]);
    let session = client.state().session("s1").unwrap();
    assert!(session.steers.is_empty());
    assert_eq!(session.items.len(), 1, "only the first prompt was read");

    let again = update(&mut client, &withdrawn);
    assert!(again.is_empty(), "a steer of another client stays there");
}

/// The ids the prompts and steers sent since the last call went out under.
fn sent_ids(client: &mut Client) -> Vec<String> {
    let frames = client.take_outgoing().into_iter();
    let ids = frames.filter_map(|frame| match frame {
        Frame::Request { method, params, .. } if method == "session/prompt" => {
            Some(params["messageId"].as_str().expect("an id").to_owned())
        }
        _ => None,
    });
    ids.collect()
}

#[test]
fn a_new_connection_asks_what_became_of_the_unanswered_prompts() {
    let mut client = Client::new();
    connect(&mut client);
    let _ = client.prompt("s1", say("go"));
    for steer in ["read", "waiting", "lost"] {
        client.steer("s1", say(steer)).unwrap();
    }
    let ids = sent_ids(&mut client);

    connect(&mut client);
    client.take_outgoing();
    let (open, _) = client.load_session("s1", "/w", &[], None);
    let Some(Frame::Request { params, .. }) = client.take_outgoing().pop() else {
        panic!("the load went out");
    };
    assert_eq!(params["_meta"]["kage"]["sentPrompts"], json!(ids));
    let state = json!({
        "sessionUpdate": "_kage/sent_prompts", "waiting": [ids[2]], "lost": [ids[3]],
    });
    update(&mut client, &state);
    let changes = answer(&mut client, open, json!({}));

    assert_eq!(returned(&changes), ["lost"]);
    let session = client.state().session("s1").unwrap();
    let waiting: Vec<_> = session.steers.iter().map(|s| s.prompt.clone()).collect();
    assert_eq!(waiting, [say("waiting")]);

    update(
        &mut client,
        &json!({"sessionUpdate": "_kage/turn", "phase": "start"}),
    );
    let items = &client.state().session("s1").unwrap().items;
    assert!(matches!(
        items.last(),
        Some(TranscriptItem::User { steered: true, .. })
    ));
}

#[test]
fn a_prompt_waits_for_the_run_another_client_started() {
    let mut client = Client::new();
    connect(&mut client);
    let run = |phase| json!({"sessionUpdate": "_kage/run", "phase": phase});
    update(&mut client, &run("start"));
    client.take_outgoing();
    let _ = client.prompt("s1", say("next"));
    assert!(sent_ids(&mut client).is_empty());

    update(&mut client, &run("end"));
    assert_eq!(sent_ids(&mut client).len(), 1);
    assert!(client.state().session("s1").unwrap().queue.is_empty());
}

/// Answers the prompt sent as `id` with the error `code`.
fn refuse(client: &mut Client, id: u64, code: i64) -> Vec<Change> {
    client.handle(Frame::Failure {
        id: RequestId::Number(id),
        error: RpcError {
            code,
            message: "refused".into(),
            data: None,
        },
    })
}

#[test]
fn a_prompt_the_host_refused_comes_back_and_leaves_the_transcript() {
    let mut client = Client::new();
    connect(&mut client);
    let kage_client::PromptOutcome::Sent { request_id } = client.prompt("s1", say("go")) else {
        panic!("an idle session takes the prompt");
    };
    let changes = refuse(&mut client, request_id, -32_602);
    assert_eq!(returned(&changes), ["go"]);
    assert!(client.state().session("s1").unwrap().items.is_empty());
}

#[test]
fn a_prompt_behind_another_clients_waits_and_goes_first_after_that_run() {
    let mut client = Client::new();
    connect(&mut client);
    let kage_client::PromptOutcome::Sent { request_id } = client.prompt("s1", say("mine")) else {
        panic!("an idle session takes the prompt");
    };
    let _ = client.prompt("s1", say("later"));
    client.take_outgoing();

    let changes = refuse(&mut client, request_id, SESSION_BUSY);
    assert!(returned(&changes).is_empty());
    assert!(
        !changes
            .iter()
            .any(|change| matches!(change, Change::Failed { .. }))
    );
    assert!(sent_ids(&mut client).is_empty(), "the other run still goes");
    let session = client.state().session("s1").unwrap();
    assert!(session.items.is_empty());
    assert!(!session.running);
    assert_eq!(session.queue.len(), 2);

    let run = |phase| json!({"sessionUpdate": "_kage/run", "phase": phase});
    update(&mut client, &run("start"));
    update(&mut client, &run("end"));
    assert_eq!(sent_ids(&mut client).len(), 1);
    let session = client.state().session("s1").unwrap();
    assert_eq!(session.queue[0].prompt, say("later"));
}
