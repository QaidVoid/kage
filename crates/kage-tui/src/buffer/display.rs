//! The typed display of a conversation block.

use kage_core::display::{Details, Display, Facts, Tone};

use super::{Block, ToolPhase};
use crate::view::turn::closing_text;

impl Block {
    /// What the block says, with the facts it holds about itself. The
    /// text is the one [`Buffer::block_text`](super::Buffer::block_text)
    /// copies. Fold, focus and timing state is not part of it.
    #[must_use]
    pub fn display(&self) -> Display {
        match self {
            Self::User { text } => Display::prose(text, None, Facts::default()),
            Self::Assistant { text, .. } => {
                Display::prose(text, Some("markdown"), Facts::default())
            }
            Self::Thinking {
                text, duration_ms, ..
            } => Display::prose(text, None, timed(Facts::titled("Thinking"), *duration_ms)),
            Self::ToolCall {
                name,
                input_pretty,
                phase,
                ..
            } => {
                let (label, tone) = phase_badge(*phase);
                let facts = Facts::titled(name).badge(label, tone);
                Display::prose(input_pretty, Some("json"), facts)
            }
            Self::ToolResult {
                name,
                output,
                is_error,
                duration_ms,
                ..
            } => {
                let mut facts = timed(Facts::titled(name), *duration_ms);
                if *is_error {
                    facts = facts.badge("failed", Tone::Error);
                }
                Display::prose(output, None, facts)
            }
            Self::Custom { kind, text, .. } => custom(kind, text),
            Self::Turn { text, fields, .. } => {
                Display::prose(closing_text(text, fields), None, Facts::default())
            }
        }
    }
}

/// A block the host or a plugin pushed. Only the kinds whose text has a
/// known shape say more than their kind and their text. A shell block is
/// only its text, because a command still running can print the line a
/// finished one closes with.
fn custom(kind: &str, text: &str) -> Display {
    let facts = Facts::titled(kind);
    let facts = match kind {
        "kage:agent" => {
            let Some(mut details) = Details::agent_report(text) else {
                return Display::prose(text, None, facts);
            };
            details.facts.title = facts.title;
            return Display {
                text: text.to_owned(),
                details: Some(details),
            };
        }
        "kage:error" => facts.badge("error", Tone::Error),
        "kage:warning" => facts.badge("warning", Tone::Warning),
        "kage:truncated" => facts.badge("truncated", Tone::Warning),
        _ => facts,
    };
    Display::prose(text, None, facts)
}

fn timed(facts: Facts, ms: Option<u64>) -> Facts {
    match ms {
        Some(ms) => facts.count("ms", ms),
        None => facts,
    }
}

fn phase_badge(phase: ToolPhase) -> (&'static str, Tone) {
    match phase {
        ToolPhase::Streaming => ("streaming", Tone::Neutral),
        ToolPhase::Queued => ("queued", Tone::Neutral),
        ToolPhase::Waiting => ("waiting", Tone::Neutral),
        ToolPhase::Approved => ("approved", Tone::Neutral),
        ToolPhase::Running => ("running", Tone::Neutral),
        ToolPhase::Done => ("done", Tone::Success),
        ToolPhase::Failed => ("failed", Tone::Error),
        ToolPhase::Denied => ("denied", Tone::Warning),
        ToolPhase::Interrupted => ("interrupted", Tone::Warning),
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use kage_core::protocol::{CompactionRecord, TimelineItem};
    use kage_core::{Content, MediaSource, Message, Role, ThinkingSignature, ToolCallId};
    use serde_json::{Value, json};

    use super::super::Buffer;
    use super::*;
    use crate::events::{
        ToolDurations, finish_shell, populate_from_history, push_user_text, show_running_shell,
    };

    const REPORT: &str = "<agent name=\"explore\" session=\"01K62W8Q3T9V5M2C7X4B1N0R6S\" \
                          state=\"completed\">\nFound it.\n</agent>";

    fn message(role: Role, content: Vec<Content>) -> TimelineItem {
        TimelineItem::Message(Arc::new(Message::new(role, content, None)))
    }

    fn text(text: &str) -> Content {
        Content::Text { text: text.into() }
    }

    /// A recorded conversation that replays as every block variant.
    fn recorded() -> Vec<TimelineItem> {
        vec![
            message(Role::User, vec![text("  fix\tit \u{2713}\n")]),
            message(
                Role::Assistant,
                vec![
                    Content::Thinking {
                        text: "hm\n".into(),
                        signature: Some(ThinkingSignature {
                            model: "mock/m".into(),
                            data: "opaque-signature".into(),
                            redacted: false,
                        }),
                        duration_ms: Some(40),
                    },
                    text("On **it**.\n"),
                    Content::ToolCall {
                        id: ToolCallId::new("c1"),
                        name: "shell".into(),
                        input: json!({"command": "false"}),
                    },
                    Content::Custom {
                        kind: "plugin:notes".into(),
                        data: json!({"hidden": "opaque-data"}),
                    },
                ],
            ),
            message(
                Role::ToolResult,
                vec![
                    Content::ToolResultBlock {
                        call_id: ToolCallId::new("c1"),
                        output: "(no output)\nexit: 1".into(),
                        is_error: true,
                    },
                    Content::Image {
                        source: MediaSource::Base64 {
                            data: "iVBORw0KGgoAAAANSUhEUg==".into(),
                        },
                        mime: "image/png".into(),
                    },
                ],
            ),
            message(Role::User, vec![text(REPORT)]),
            TimelineItem::Compaction(CompactionRecord {
                summarized: 4,
                kept: 2,
                before: Some(900),
                after: Some(100),
                summary: "Earlier work.".into(),
            }),
        ]
    }

    fn facts(display: &Display) -> Value {
        serde_json::to_value(&display.details.as_ref().unwrap().facts).unwrap()
    }

    fn body(display: &Display) -> Value {
        serde_json::to_value(&display.details.as_ref().unwrap().body).unwrap()
    }

    #[test]
    fn every_replayed_block_shows_the_text_it_copies() {
        let mut buffer = Buffer::new();
        populate_from_history(&mut buffer, &recorded(), &ToolDurations::default());
        let shown: Vec<Display> = buffer
            .blocks()
            .iter()
            .map(|block| block.display())
            .collect();
        for (index, display) in shown.iter().enumerate() {
            assert_eq!(buffer.block_text(index).as_ref(), Some(&display.text));
            let details = display.details.as_ref().unwrap();
            assert_eq!(
                Details::from_record(&details.to_record()).as_ref(),
                Some(details)
            );
        }

        let titles: Vec<Value> = shown
            .iter()
            .map(|display| facts(display)["title"].clone())
            .collect();
        assert_eq!(
            titles,
            [
                Value::Null,
                json!("Thinking"),
                Value::Null,
                json!("shell"),
                json!("shell"),
                json!("kage:image"),
                json!("kage:agent"),
                json!("kage:compaction"),
            ]
        );
        assert_eq!(shown[0].text, "  fix\tit \u{2713}\n");
        assert_eq!(
            facts(&shown[1])["counts"],
            json!([{"label": "ms", "value": 40}])
        );
        assert_eq!(
            body(&shown[2]),
            json!({"kind": "text", "language": "markdown"})
        );
        assert_eq!(body(&shown[3]), json!({"kind": "text", "language": "json"}));
        assert_eq!(
            facts(&shown[4])["badges"],
            json!([{"label": "failed", "tone": "error"}])
        );
        assert_eq!(
            body(&shown[5]),
            json!({"kind": "text"}),
            "a label is not the image it stands for"
        );
        assert_eq!(
            body(&shown[6])["entries"][1],
            json!({"key": "report", "value": "Found it."})
        );
        let all = format!("{shown:?}");
        assert!(!all.contains("opaque-signature") && !all.contains("opaque-data"));
    }

    #[test]
    fn a_shell_block_does_not_read_an_ending_from_its_output() {
        let shown = |buffer: &Buffer| {
            let display = buffer.blocks()[0].display();
            assert_eq!(Some(&display.text), buffer.block_text(0).as_ref());
            assert_eq!(facts(&display), json!({"title": "kage:shell"}));
            assert_eq!(body(&display), json!({"kind": "text"}));
            display
        };
        for (tail, output, code) in [
            ("(exit code 0)", "", Some(0)),
            ("(cancelled)", "cancelled", None),
            ("(killed by a signal)", "", None),
        ] {
            let mut running = Buffer::new();
            show_running_shell(&mut running, "make", tail);
            let mut finished = Buffer::new();
            finish_shell(&mut finished, "make", output, code);
            assert_eq!(shown(&running), shown(&finished), "{tail}");
        }
    }

    #[test]
    fn each_report_of_a_message_shows_its_own_outcome() {
        let first = REPORT.replace(" state=", " tools=\"2\" state=");
        let second = REPORT.replace("completed", "failed");
        let both = format!("{first}\n\n{second}");

        let mut buffer = Buffer::new();
        push_user_text(&mut buffer, both.clone());
        let shown: Vec<Value> = buffer
            .blocks()
            .iter()
            .map(|block| facts(&block.display()))
            .collect();
        assert_eq!(
            shown,
            [
                json!({
                    "title": "kage:agent",
                    "counts": [{"label": "tool calls", "value": 2}],
                    "badges": [{"label": "completed", "tone": "success"}],
                }),
                json!({
                    "title": "kage:agent",
                    "badges": [{"label": "failed", "tone": "error"}],
                }),
            ]
        );

        let mut joined = Buffer::new();
        joined.push_custom("kage:agent", &both, false);
        let display = joined.blocks()[0].display();
        assert_eq!(display.text, both);
        assert_eq!(facts(&display), json!({"title": "kage:agent"}));
        assert_eq!(body(&display), json!({"kind": "text"}));
    }

    #[test]
    fn a_plugin_block_or_a_broken_report_is_its_text() {
        for kind in ["plugin:tps", "kage:agent", "kage:notify"] {
            let mut buffer = Buffer::new();
            buffer.push_custom(kind, "<agent name=\"x\">\n 12 tok/s \n", false);
            let display = buffer.blocks()[0].display();
            assert_eq!(display.text, "<agent name=\"x\">\n 12 tok/s \n");
            assert_eq!(facts(&display), json!({"title": kind}));
            assert_eq!(body(&display), json!({"kind": "text"}));
        }
    }
}
