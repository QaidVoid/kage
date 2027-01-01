//! Typed display details as a [`Client`] negotiates and reads them.
//!
//! Every message a test delivers is serialized to text and parsed again,
//! as a transport would hand it over.

use kage_acp_wire::display::{Offer, VERSION};
use kage_acp_wire::{
    ClientCapabilities, ClientMeta, ContentBlock, KageClientCapabilities, TurnReason,
};
use kage_client::display::encode;
use kage_client::{Change, Client, Frame, ToolCallItem, TranscriptItem};
use kage_core::display::{Body, Details, Display, Facts, ListItem};
use kage_core::message::ShellRun;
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

/// The text and the encoded details of everything `item` shows. Each
/// record is read back first, as a client that received it would.
fn item_shows(client: &Client, item: &TranscriptItem) -> Vec<(String, Value)> {
    client
        .state()
        .transcript_displays(item)
        .into_iter()
        .map(|display| {
            let details = display.details.unwrap();
            assert_eq!(
                Details::from_record(&details.to_record()).as_ref(),
                Some(&details)
            );
            (display.text, serde_json::to_value(details).unwrap())
        })
        .collect()
}

const PNG: &str = "iVBORw0KGgoAAAANSUhEUg==";

/// Delivers a prompt of every block type and one of every other update
/// that adds to the transcript.
fn converse(client: &mut Client) {
    let prompt = [
        json!({"type": "text", "text": TEXT}),
        json!({"type": "image", "data": PNG, "mimeType": "image/png"}),
        json!({"type": "audio", "data": "SUQz", "mimeType": "audio/mpeg"}),
        json!({"type": "resource_link", "uri": "https://example.invalid/a", "name": "a"}),
        json!({"type": "resource", "resource": {"uri": "test://a", "text": " held\n"}}),
        json!({"type": "resource", "resource": {"uri": "test://b", "blob": "aGk="}}),
        json!({"type": "hologram", "beams": 3}),
    ];
    for content in prompt {
        notify(
            client,
            &json!({"sessionUpdate": "user_message_chunk", "content": content}),
        );
    }
    for update in [
        json!({
            "sessionUpdate": "agent_thought_chunk",
            "content": {"type": "text", "text": "hm\n"},
            "_meta": {"kage": {"durationMs": 40}},
        }),
        json!({
            "sessionUpdate": "agent_message_chunk",
            "content": {"type": "text", "text": TEXT},
        }),
        json!({
            "sessionUpdate": "agent_message_chunk",
            "content": {"type": "image", "data": "aGVsbG8gd29ybGQ=", "mimeType": "image/png"},
        }),
        tool_call("c1", &detailed_content()),
        json!({
            "sessionUpdate": "plan",
            "entries": [{"content": "Build", "priority": "medium", "status": "in_progress"}],
        }),
        json!({"sessionUpdate": "_kage/notice", "tone": "warn", "text": "careful"}),
        json!({
            "sessionUpdate": "_kage/compaction",
            "phase": "complete",
            "kept": 2,
            "summarized": 5,
            "before": 900,
            "summary": " Earlier.\n",
        }),
        json!({"sessionUpdate": "_kage/turn", "phase": "end", "tookMs": 70}),
    ] {
        notify(client, &update);
    }
}

#[test]
fn every_transcript_item_shows_its_exact_text_with_details() {
    let mut client = capable();
    converse(&mut client);
    let items = &client.state().sessions["s1"].items;
    let kinds: Vec<&str> = items.iter().map(kind).collect();
    assert_eq!(
        kinds,
        [
            "user",
            "thinking",
            "assistant",
            "media",
            "tool call",
            "plan",
            "notice",
            "compaction",
            "turn end",
        ]
    );
    let shown: Vec<Value> = items
        .iter()
        .flat_map(|item| item_shows(&client, item))
        .map(|(text, details)| json!([text, details["facts"], details["body"]]))
        .collect();
    let list = json!({"kind": "list", "items": [{"text": "one"}]});
    let markdown = json!({"kind": "text", "language": "markdown"});
    let image = json!({"kind": "image", "mime": "image/png", "data": PNG});
    let tasks = json!({
        "kind": "table",
        "columns": ["status", "task"],
        "rows": [["in progress", "Build"]],
    });
    let compacted = json!({
        "title": "Compacted context",
        "counts": [
            {"label": "summarized", "value": 5},
            {"label": "kept", "value": 2},
            {"label": "tokens before", "value": 900},
        ],
    });
    let ms = |ms: u64| json!([{"label": "ms", "value": ms}]);
    let warning = json!([{"label": "warning", "tone": "warning"}]);
    let text = json!({"kind": "text"});
    assert_eq!(
        json!(shown),
        json!([
            [TEXT, {}, text],
            ["[image/png]", {}, image],
            ["[audio/mpeg]", {}, text],
            ["hm\n", {"title": "Thinking", "counts": ms(40)}, text],
            [TEXT, {}, markdown],
            ["[image/png]", {}, text],
            [TEXT, {"title": "Items"}, list],
            ["in progress: Build", {"title": "Plan"}, tasks],
            ["careful", {"badges": warning}, text],
            ["Compacted older turns, kept 2, summarized 5", compacted, text],
            ["Turn ended", {"counts": ms(70)}, text],
        ])
    );
}

fn kind(item: &TranscriptItem) -> &'static str {
    match item {
        TranscriptItem::User { .. } => "user",
        TranscriptItem::Injected(_) => "injected",
        TranscriptItem::Assistant { .. } => "assistant",
        TranscriptItem::Media { .. } => "media",
        TranscriptItem::Thinking { .. } => "thinking",
        TranscriptItem::ToolCall(_) => "tool call",
        TranscriptItem::TurnEnd { .. } => "turn end",
        TranscriptItem::Notice { .. } => "notice",
        TranscriptItem::Compaction { .. } => "compaction",
        TranscriptItem::Plan { .. } => "plan",
        TranscriptItem::Decision { .. } => "decision",
    }
}

#[test]
fn a_decision_shows_the_answer_and_not_what_it_allows() {
    let decision = |allowed| TranscriptItem::Decision {
        subject: "Shell".into(),
        label: "Reject".into(),
        allowed,
        feedback: Some("use make".into()),
    };
    let client = capable();
    let shown = item_shows(&client, &decision(false));
    assert_eq!(
        shown,
        [(
            "Shell: Reject\nuse make".to_owned(),
            json!({
                "facts": {},
                "body": {"kind": "key_value", "entries": [
                    {"key": "request", "value": "Shell"},
                    {"key": "answer", "value": "Reject"},
                    {"key": "feedback", "value": "use make"},
                ]},
            }),
        )]
    );
    assert_eq!(item_shows(&client, &decision(true)), shown);

    let answer = TranscriptItem::Decision {
        subject: "Which storage?".into(),
        label: "SQLite".into(),
        allowed: true,
        feedback: None,
    };
    assert_eq!(item_shows(&client, &answer)[0].0, "Which storage? SQLite");
}

#[test]
fn a_prompt_that_carries_a_command_or_a_report_says_how_it_ended() {
    let client = capable();
    let facts = |text: &str, steered| {
        let item = TranscriptItem::User {
            content: vec![ContentBlock::text(text)],
            steered,
        };
        let mut shown = item_shows(&client, &item);
        assert_eq!(shown.len(), 1);
        let (canonical, mut details) = shown.remove(0);
        assert_eq!(canonical, text);
        (
            details["body"]["kind"].take(),
            details["facts"]["exit"].take(),
            details["facts"]["badges"].take(),
        )
    };
    let run = |exit_code, output: &str| {
        ShellRun {
            command: "make".into(),
            exit_code,
            output: output.into(),
        }
        .to_text()
    };
    assert_eq!(
        facts(&run(Some(2), "no rule"), false),
        (
            json!("run"),
            json!({"state": "exited", "code": 2}),
            Value::Null
        )
    );
    assert_eq!(
        facts(&run(None, "partly\ncancelled"), false),
        (
            json!("run"),
            Value::Null,
            json!([{"label": "ended by a signal", "tone": "error"}])
        ),
        "the last line of the output is not how the command ended"
    );
    let report = "<agent name=\"explore\" session=\"01K62W8Q3T9V5M2C7X4B1N0R6S\" \
                  state=\"completed\">\nFound it.\n</agent>";
    assert_eq!(
        facts(report, true),
        (
            json!("key_value"),
            Value::Null,
            json!([
                {"label": "completed", "tone": "success"},
                {"label": "steered", "tone": "neutral"},
            ])
        )
    );
    let failed = report.replace("completed", "failed");
    assert_eq!(
        facts(&format!("{report}\n\n{failed}"), false),
        (json!("text"), Value::Null, Value::Null),
        "two reports have no single outcome"
    );
}

#[test]
fn an_attachment_of_a_prompt_stays_out_of_what_the_user_said() {
    let client = capable();
    let held = "private attachment contents";
    let framed = kage_core::resource_block::render("test://a", None, None, held);
    let live = json!({"type": "resource", "resource": {"uri": "test://a", "text": held}});
    let recorded = json!({"type": "text", "text": framed});
    let link = json!({"type": "resource_link", "uri": "file:///a", "name": "a"});
    for attached in [live, recorded, link] {
        let content = json!([
            {"type": "text", "text": "review this"},
            attached,
            {"type": "image", "data": PNG, "mimeType": "image/png"},
        ]);
        let item = TranscriptItem::User {
            content: serde_json::from_value(content).unwrap(),
            steered: false,
        };
        let texts: Vec<String> = item_shows(&client, &item)
            .into_iter()
            .map(|(text, _)| text)
            .collect();
        assert_eq!(texts, ["review this", "[image/png]"], "{attached}");
    }
}

#[test]
fn a_turn_that_goes_on_with_tool_calls_has_not_ended() {
    let client = capable();
    let texts = |reason| -> Vec<String> {
        let item = TranscriptItem::TurnEnd {
            reason,
            at: None,
            took_ms: Some(70),
            fields: Vec::new(),
            turn: None,
        };
        let shown = item_shows(&client, &item).into_iter();
        shown.map(|(text, _)| text).collect()
    };
    assert!(texts(Some(TurnReason::ToolCalls)).is_empty());
    assert_eq!(texts(Some(TurnReason::NoToolCalls)), ["Turn ended"]);
    assert_eq!(texts(None), ["Turn ended"]);
}

#[test]
fn a_compaction_shows_the_counts_it_reported_and_not_its_summary() {
    let client = capable();
    let shown = |kept, before, after, summarized| {
        let item = TranscriptItem::Compaction {
            kept,
            before,
            after,
            summarized,
            summary: Some("for the model".into()),
        };
        let (text, details) = item_shows(&client, &item).remove(0);
        assert_eq!(details["body"], json!({"kind": "text"}));
        let counts: Vec<(String, u64)> = details["facts"]["counts"]
            .as_array()
            .into_iter()
            .flatten()
            .map(|count| {
                let label = count["label"].as_str().unwrap().to_owned();
                (label, count["value"].as_u64().unwrap())
            })
            .collect();
        (text, counts)
    };
    let count = |label: &str, value: u64| (label.to_owned(), value);
    assert_eq!(
        shown(4, None, None, None),
        (
            "Compacted older turns, kept 4".to_owned(),
            vec![count("kept", 4)]
        )
    );
    assert_eq!(
        shown(0, None, Some(100), Some(5)),
        (
            "Compacted older turns, kept 0, summarized 5".to_owned(),
            vec![
                count("summarized", 5),
                count("kept", 0),
                count("tokens after", 100)
            ]
        )
    );
    assert_eq!(
        shown(0, Some(900), Some(100), None),
        (
            "Compacted older turns, kept 0 (900 to 100 tokens)".to_owned(),
            vec![count("tokens before", 900), count("tokens after", 100)]
        ),
        "an unreported number is not a count"
    );
}

#[test]
fn a_call_without_details_shows_its_text_and_what_the_call_says() {
    let mut client = connected(None, &json!({}));
    notify(
        &mut client,
        &json!({
            "sessionUpdate": "tool_call",
            "toolCallId": "c1",
            "title": "Read",
            "locations": [{"path": "/w/a.rs", "line": 3}],
        }),
    );
    let mut facts = json!({
        "title": "Read",
        "target": {"kind": "path", "path": "/w/a.rs", "line": 3},
    });
    let item = |client: &Client| TranscriptItem::ToolCall(call(client, "c1").clone());
    let details = |facts: &Value| json!({"facts": facts, "body": {"kind": "text"}});
    assert_eq!(
        item_shows(&client, &item(&client)),
        [("Read".to_owned(), details(&facts))]
    );

    notify(
        &mut client,
        &json!({
            "sessionUpdate": "tool_call_update",
            "toolCallId": "c1",
            "status": "failed",
            "content": [detailed_content()],
        }),
    );
    facts["badges"] = json!([{"label": "failed", "tone": "error"}]);
    assert_eq!(
        item_shows(&client, &item(&client)),
        [(TEXT.to_owned(), details(&facts))]
    );
}

#[test]
fn a_new_handshake_forgets_the_earlier_agreement() {
    let mut client = capable();
    assert!(client.state().display_details);
    client.initialize(ClientCapabilities::default(), None);
    assert!(!client.state().display_details);
}
