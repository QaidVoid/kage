//! Typed display details as a [`Client`] negotiates and reads them.
//!
//! Every message a test delivers is serialized to text and parsed again,
//! as a transport would hand it over.

use kage_acp_wire::display::{Offer, VERSION};
use kage_acp_wire::{ClientCapabilities, ClientMeta, KageClientCapabilities};
use kage_client::display::encode;
use kage_client::{Change, Client, Frame, ToolCallItem, TranscriptItem};
use kage_core::display::{Body, Details, Display, Facts, ListItem};
use serde_json::{Value, json};

const TEXT: &str = "one\n  two\t\u{2713}\n";

fn receive(client: &mut Client, message: &Value) -> Vec<Change> {
    let parsed: Value = serde_json::from_str(&message.to_string()).unwrap();
    client.handle(Frame::parse(&parsed).unwrap())
}

/// Answers the request `id` with `result`.
fn answer(client: &mut Client, id: u64, result: &Value) -> Vec<Change> {
    receive(
        client,
        &json!({"jsonrpc": "2.0", "id": id, "result": result}),
    )
}

/// Delivers `update` on the session `s1`.
fn notify(client: &mut Client, update: &Value) {
    receive(
        client,
        &json!({
            "jsonrpc": "2.0",
            "method": "session/update",
            "params": {"sessionId": "s1", "update": update},
        }),
    );
}

/// A client that offered `version`, when given, and the id of its
/// unanswered `initialize` request.
fn offering(version: Option<u32>) -> (Client, u64) {
    let mut client = Client::new();
    let capabilities = ClientCapabilities {
        meta: Some(ClientMeta {
            kage: Some(KageClientCapabilities {
                display: version.map(|version| Offer { version }),
                ..KageClientCapabilities::default()
            }),
        }),
        ..ClientCapabilities::default()
    };
    let id = client.initialize(capabilities, None);
    (client, id)
}

/// Answers the `initialize` request `id` with `agent` as the agent's
/// kage facts.
fn initialized(client: &mut Client, id: u64, agent: &Value) {
    let result = json!({
        "protocolVersion": 1,
        "agentCapabilities": {},
        "_meta": {"kage": agent},
    });
    answer(client, id, &result);
}

fn connected(version: Option<u32>, agent: &Value) -> Client {
    let (mut client, id) = offering(version);
    initialized(&mut client, id, agent);
    client
}

fn offer() -> Value {
    json!({"display": {"version": VERSION}})
}

fn capable() -> Client {
    connected(Some(VERSION), &offer())
}

/// A finished tool call named `id` with one piece of `content`.
fn tool_call(id: &str, content: &Value) -> Value {
    json!({
        "sessionUpdate": "tool_call",
        "toolCallId": id,
        "title": "tool",
        "status": "completed",
        "content": [content],
    })
}

fn deliver(client: &mut Client, id: &str, content: &Value) {
    notify(client, &tool_call(id, content));
}

/// Replaces the content of the call `id`.
fn replace(client: &mut Client, id: &str, content: &Value) {
    notify(
        client,
        &json!({
            "sessionUpdate": "tool_call_update",
            "toolCallId": id,
            "content": [content],
        }),
    );
}

fn call<'a>(client: &'a Client, id: &str) -> &'a ToolCallItem {
    client.state().sessions["s1"]
        .items
        .iter()
        .find_map(|item| match item {
            TranscriptItem::ToolCall(call) if call.tool_call_id == id => Some(call),
            _ => None,
        })
        .unwrap()
}

fn shown(client: &Client, id: &str) -> Vec<Display> {
    client.state().displays(call(client, id))
}

/// Whether each of the calls `ids`, which have one display each, shows
/// details.
fn have_details(client: &Client, ids: &[&str]) -> Vec<bool> {
    ids.iter()
        .flat_map(|id| shown(client, id))
        .map(|display| display.details.is_some())
        .collect()
}

fn plain(text: &str) -> Display {
    Display {
        text: text.into(),
        details: None,
    }
}

fn detailed() -> Display {
    Display {
        text: TEXT.into(),
        details: Some(Details {
            facts: Facts {
                title: Some("Items".into()),
                ..Facts::default()
            },
            body: Body::List {
                items: vec![ListItem {
                    text: "one".into(),
                    target: None,
                }],
            },
        }),
    }
}

/// The content a capable agent sends for [`detailed`].
fn detailed_content() -> Value {
    serde_json::to_value(encode(detailed(), true)).unwrap()
}

/// [`detailed_content`] with `record` in place of the details it encodes.
fn content_with(record: &Value) -> Value {
    let mut content = detailed_content();
    content["_meta"]["kage"]["display"] = record.clone();
    content
}

#[test]
fn agreeing_peers_exchange_the_details_beside_the_text() {
    let mut client = capable();
    deliver(&mut client, "c1", &detailed_content());
    assert_eq!(shown(&client, "c1"), [detailed()]);
    assert_eq!(call(&client, "c1").text(), TEXT);
}

#[test]
fn details_this_build_cannot_read_leave_the_exact_text_and_the_next_update() {
    let list = json!({"kind": "list", "items": []});
    for record in [
        json!({"version": 1, "details": {"body": {"kind": "hologram", "beams": [1, {"a": 2}]}}}),
        json!({"version": 2, "details": {"body": list}}),
        json!({"version": 2, "scene": {"layers": 3}}),
        json!({"version": 1, "details": {"facts": {"title": 7}, "body": list}}),
        json!({"version": 1, "details": {"body": {"kind": "table", "columns": 2}}}),
        json!({"version": "newest"}),
        json!([]),
        json!("list"),
    ] {
        let mut client = capable();
        deliver(&mut client, "future", &content_with(&record));
        assert_eq!(shown(&client, "future"), [plain(TEXT)], "{record}");
        assert_eq!(call(&client, "future").text(), TEXT, "{record}");

        deliver(&mut client, "next", &detailed_content());
        assert_eq!(shown(&client, "next"), [detailed()], "{record}");

        notify(
            &mut client,
            &json!({
                "sessionUpdate": "agent_message_chunk",
                "content": {"type": "text", "text": "still here"},
            }),
        );
        let items = &client.state().sessions["s1"].items;
        assert_eq!(
            items.last(),
            Some(&TranscriptItem::Assistant {
                text: "still here".into()
            }),
            "{record}"
        );
    }
}

#[test]
fn details_nobody_agreed_to_are_not_read() {
    for (version, agent) in [
        (None, &offer()),
        (Some(2), &offer()),
        (Some(VERSION), &json!({})),
        (Some(VERSION), &json!({"display": {"version": 2}})),
        (Some(VERSION), &json!({"display": "yes"})),
    ] {
        let mut client = connected(version, agent);
        assert!(client.state().capabilities.is_some(), "{version:?} {agent}");
        deliver(&mut client, "c1", &detailed_content());
        assert_eq!(shown(&client, "c1"), [plain(TEXT)], "{version:?} {agent}");
    }
}

#[test]
fn an_agreement_does_not_reveal_details_that_arrived_before_it() {
    let content = detailed_content();
    let (mut client, handshake) = offering(Some(VERSION));
    deliver(&mut client, "first", &content);
    deliver(&mut client, "second", &content);
    replace(&mut client, "second", &content);
    assert_eq!(have_details(&client, &["first", "second"]), [false, false]);

    initialized(&mut client, handshake, &offer());
    assert!(client.state().display_details);
    deliver(&mut client, "third", &content);
    assert_eq!(
        have_details(&client, &["first", "second", "third"]),
        [false, false, true]
    );
    assert_eq!(shown(&client, "first"), [plain(TEXT)]);
    assert_eq!(shown(&client, "second"), [plain(TEXT)]);

    replace(&mut client, "second", &content);
    for id in ["first", "third"] {
        notify(
            &mut client,
            &json!({
                "sessionUpdate": "tool_call_update",
                "toolCallId": id,
                "title": "renamed",
            }),
        );
        assert_eq!(call(&client, id).title, "renamed");
    }
    assert_eq!(
        have_details(&client, &["first", "second", "third"]),
        [false, true, true],
        "an update without content leaves the content alone"
    );
}

#[test]
fn dropping_early_details_keeps_the_metadata_beside_them() {
    let mut content = detailed_content();
    content["_meta"]["kage"]["durationMs"] = json!(7);
    let mut kept = content.clone();
    kept["_meta"]["kage"]
        .as_object_mut()
        .unwrap()
        .remove("display");

    let (mut client, _) = offering(Some(VERSION));
    deliver(&mut client, "c1", &content);
    let held = serde_json::to_value(&call(&client, "c1").content).unwrap();
    assert_eq!(held, json!([kept]));
}

/// Both kinds of history page land before the agreement in one round and
/// after it in the other.
#[test]
fn history_pages_keep_only_details_that_were_agreed_to() {
    let content = detailed_content();
    for agreed in [false, true] {
        let (mut client, handshake) = offering(Some(VERSION));
        if agreed {
            initialized(&mut client, handshake, &offer());
        }
        notify(
            &mut client,
            &json!({"sessionUpdate": "session_info_update", "historyCursor": 6}),
        );

        let request = client.load_older("s1", 1).unwrap();
        let page = json!({"updates": [tool_call("older", &content)], "cursor": 4});
        let changes = answer(&mut client, request, &page);
        assert_eq!(have_details(&client, &["older"]), [agreed]);
        let reported = changes
            .iter()
            .find_map(|change| match change {
                Change::HistoryPage { updates, .. } => Some(updates),
                _ => None,
            })
            .unwrap();
        let reported = serde_json::to_value(reported).unwrap();
        let kage = &reported[0]["content"][0]["_meta"]["kage"];
        assert_eq!(kage.get("display").is_some(), agreed);

        assert!(client.unload("s1"));
        let request = client.reload("s1", 1).unwrap();
        let page = json!({"updates": [tool_call("latest", &content)]});
        answer(&mut client, request, &page);
        assert_eq!(have_details(&client, &["latest"]), [agreed]);

        if !agreed {
            initialized(&mut client, handshake, &offer());
            assert!(client.state().display_details);
            assert_eq!(shown(&client, "latest"), [plain(TEXT)]);
        }
    }
}

#[test]
fn a_new_handshake_forgets_the_earlier_agreement() {
    let mut client = capable();
    assert!(client.state().display_details);
    client.initialize(ClientCapabilities::default(), None);
    assert!(!client.state().display_details);
}
