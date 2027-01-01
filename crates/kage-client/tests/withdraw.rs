//! Withdrawal requests preserve host queue outcomes and original attachments.

use kage_client::wire::{ClientCapabilities, ContentBlock, PromptDelivery};
use kage_client::{Change, Client, Frame, RequestId, TranscriptItem};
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

#[test]
fn a_prompt_lost_with_the_connection_comes_back_when_the_session_opens_again() {
    for arrived in [false, true] {
        let mut client = Client::new();
        connect(&mut client);
        let first = client.prompt("s1", say("go on"));
        let kage_client::PromptOutcome::Sent { request_id } = first else {
            panic!("the first prompt went out");
        };
        answer(&mut client, request_id, json!({"stopReason": "end_turn"}));
        let _ = client.prompt("s1", say("go on"));

        connect(&mut client);
        let (open, _) = client.load_session("s1", "/w", &[], None);
        for _ in 0..=usize::from(arrived) {
            let chunk = json!({
                "sessionUpdate": "user_message_chunk",
                "content": {"type": "text", "text": "go on"},
            });
            update(&mut client, &chunk);
        }
        let changes = answer(&mut client, open, json!({}));
        let expected: &[&str] = if arrived { &[] } else { &["go on"] };
        assert_eq!(returned(&changes), expected, "arrived: {arrived}");
        let items = &client.state().session("s1").unwrap().items;
        assert!(matches!(items.last(), Some(TranscriptItem::User { .. })));
    }
}
