//! Typed display details on tool content, for both ends of a connection.
//!
//! The text block of the content is the canonical text. The details ride
//! on the same block under `_meta.kage.display`, only when both peers
//! agreed to them, and never replace the text.
//!
//! [`State::transcript_displays`] gives every other transcript item the
//! same shape from what the item already holds.

use kage_acp_wire::{
    ChunkMeta, ContentBlock, KageMeta, MessageChunk, NoticeTone, SessionUpdate, ToolCallContent,
    ToolCallStatus, TurnReason,
};
use kage_core::display::{Body, Details, Display, Exit, Facts, KeyValue, Target, Tone};
use kage_core::message::ShellRun;
use kage_core::resource_block;
use kage_core::user_text::Injected;
use serde_json::Value;

use crate::state::{State, ToolCallItem, TranscriptItem};

const _: () = assert!(
    kage_core::display::VERSION == kage_acp_wire::display::VERSION,
    "the negotiated version is the version of the encoded details"
);

/// The tool content that sends `display`. Without the capability in
/// `negotiated`, as [`kage_acp_wire::display::negotiate`] reports it,
/// this is the plain text block every ACP client reads.
#[must_use]
pub fn encode(display: Display, negotiated: bool) -> ToolCallContent {
    let Display { text, details } = display;
    let meta = details.filter(|_| negotiated).map(|details| ChunkMeta {
        kage: KageMeta {
            display: Some(Box::new(details.to_record())),
            ..KageMeta::default()
        },
    });
    ToolCallContent::Content(MessageChunk {
        content: ContentBlock::text(text),
        meta,
    })
}

/// Removes the display details from the tool content `update` brings, for
/// peers that have not agreed to them. A later agreement must not reveal
/// details that arrived before it, so they are dropped on arrival. The
/// text and all other metadata stay as they are.
pub(crate) fn discard_details(update: &mut SessionUpdate) {
    let content = match update {
        SessionUpdate::ToolCall(call) => Some(&mut call.content),
        SessionUpdate::ToolCallUpdate(update) => update.content.as_mut(),
        _ => None,
    };
    for piece in content.into_iter().flatten() {
        if let ToolCallContent::Content(chunk) = piece
            && let Some(meta) = &mut chunk.meta
        {
            meta.kage.display = None;
        }
    }
}

/// The display a piece of tool content carries, or `None` for content
/// that contributes no text. The text always comes from the block itself.
pub(crate) fn decode(content: &ToolCallContent, negotiated: bool) -> Option<Display> {
    let ToolCallContent::Content(chunk) = content else {
        return None;
    };
    let details = chunk
        .meta
        .as_ref()
        .filter(|_| negotiated && chunk.content.as_text().is_some())
        .and_then(|meta| meta.kage.display.as_deref())
        .and_then(Details::from_record);
    Some(Display {
        text: ToolCallItem::block_text(&chunk.content)?,
        details,
    })
}

impl State {
    /// What `item` has to show, always with details. A prompt has one
    /// entry for each text, image and clip. Its links and resources are
    /// for the model and have none. A tool call has the entries of
    /// [`Self::displays`], where text that came without details is plain
    /// content, and an entry that says its title when it has no text yet.
    /// Media and diffs of a call stay in its content. A turn that ends in
    /// tool calls has no entry, because the run goes on. Every other item
    /// has one.
    #[must_use]
    pub fn transcript_displays(&self, item: &TranscriptItem) -> Vec<Display> {
        let shown = match item {
            TranscriptItem::User { content, steered } => {
                let mut facts = Facts::default();
                if *steered {
                    facts = facts.badge("steered", Tone::Neutral);
                }
                return content
                    .iter()
                    .filter_map(|block| prompt_block(block, facts.clone()))
                    .collect();
            }
            TranscriptItem::Injected(Injected::Note { label, .. }) => {
                Display::prose(label, None, Facts::default())
            }
            TranscriptItem::Injected(Injected::Mail(mail)) => {
                let facts = Facts::titled(format!("Message from {}", mail.from));
                Display::prose(&mail.body, Some("markdown"), facts)
            }
            TranscriptItem::Injected(part) => prompt_text(&part.to_text(), Facts::default()),
            TranscriptItem::ToolCall(call) => return self.call_displays(call),
            TranscriptItem::Assistant { text } => {
                Display::prose(text, Some("markdown"), Facts::default())
            }
            TranscriptItem::Media { mime, data } => media(mime, data, Facts::default()),
            TranscriptItem::Thinking { text, took_ms } => {
                Display::prose(text, None, timed(Facts::titled("Thinking"), *took_ms))
            }
            TranscriptItem::TurnEnd {
                reason, took_ms, ..
            } => {
                if *reason == Some(TurnReason::ToolCalls) {
                    return Vec::new();
                }
                Display::prose("Turn ended", None, timed(Facts::default(), *took_ms))
            }
            TranscriptItem::Notice { tone, text } => {
                let (label, tone) = match tone {
                    NoticeTone::Info => ("info", Tone::Neutral),
                    NoticeTone::Warn => ("warning", Tone::Warning),
                    NoticeTone::Error => ("error", Tone::Error),
                    NoticeTone::Success => ("success", Tone::Success),
                };
                Display::prose(text, None, Facts::default().badge(label, tone))
            }
            TranscriptItem::Compaction {
                kept,
                before,
                after,
                summarized,
                ..
            } => compaction(*kept, *before, *after, *summarized),
            TranscriptItem::Plan { entries } => plan(entries),
            TranscriptItem::Decision {
                subject,
                label,
                feedback,
                ..
            } => decision(subject, label, feedback.as_deref()),
        };
        vec![shown]
    }

    fn call_displays(&self, call: &ToolCallItem) -> Vec<Display> {
        let mut facts = Facts::titled(&call.title);
        facts.target = call
            .locations
            .iter()
            .flatten()
            .next()
            .map(|at| Target::Path {
                path: at.path.clone(),
                line: at.line,
            });
        if call.status == ToolCallStatus::Failed {
            facts = facts.badge("failed", Tone::Error);
        }
        let shown = self.displays(call);
        if shown.is_empty() {
            return vec![Display::prose(&call.title, None, facts)];
        }
        shown
            .into_iter()
            .map(|display| match display.details {
                Some(_) => display,
                None => Display::prose(display.text, None, facts.clone()),
            })
            .collect()
    }
}

/// One block of a prompt, or `None` when the user does not see it in the
/// transcript. A recorded prompt holds the contents of an attached
/// resource as framed text, which stays out like the resource itself.
fn prompt_block(block: &ContentBlock, facts: Facts) -> Option<Display> {
    match block {
        ContentBlock::Text(text) => resource_block::parse(&text.text)
            .is_none()
            .then(|| prompt_text(&text.text, facts)),
        ContentBlock::Image(blob) | ContentBlock::Audio(blob) => {
            Some(media(&blob.mime_type, &blob.data, facts))
        }
        ContentBlock::ResourceLink(_) | ContentBlock::Resource(_) | ContentBlock::Unknown => None,
    }
}

/// The text of a prompt, which can also be a command the user ran or the
/// report of an agent. Only the recorded exit says how a command ended,
/// because its output can hold any words.
fn prompt_text(text: &str, mut facts: Facts) -> Display {
    let details = if let Some(run) = ShellRun::parse(text) {
        match run.exit_code {
            Some(code) => facts.exit = Some(Exit::Exited { code }),
            None => facts = facts.badge("ended by a signal", Tone::Error),
        }
        Details {
            facts,
            body: Body::Run {
                command: run.command,
                cwd: None,
            },
        }
    } else if let Some(mut details) = Details::agent_report(text) {
        details.facts.badges.extend(facts.badges);
        details
    } else {
        return Display::prose(text, None, facts);
    };
    Display {
        text: text.to_owned(),
        details: Some(details),
    }
}

/// Media under a label that names their type. Only a real image has a
/// body of its own.
fn media(mime: &str, data: &str, facts: Facts) -> Display {
    let mut shown = Display::prose(format!("[{mime}]"), None, facts);
    if let (Some(details), Some(image)) = (&mut shown.details, Body::image(mime, data)) {
        details.body = image;
    }
    shown
}

/// The counts a compaction reported. Its summary is written for the model
/// and stays out. `kept` is zero when the agent did not report it, so
/// that alone is no count.
fn compaction(
    kept: u64,
    before: Option<u64>,
    after: Option<u64>,
    summarized: Option<u64>,
) -> Display {
    let mut text = format!("Compacted older turns, kept {kept}");
    if let Some(summarized) = summarized {
        text = format!("{text}, summarized {summarized}");
    }
    if let (Some(before), Some(after)) = (before, after) {
        text = format!("{text} ({before} to {after} tokens)");
    }
    let kept = (kept > 0 || summarized.is_some()).then_some(kept);
    let counts = [
        ("summarized", summarized),
        ("kept", kept),
        ("tokens before", before),
        ("tokens after", after),
    ];
    let mut facts = Facts::titled("Compacted context");
    for (label, count) in counts {
        if let Some(count) = count {
            facts = facts.count(label, count);
        }
    }
    Display::prose(text, None, facts)
}

/// The entries of a plan with the status the agent gave each one.
fn plan(entries: &[Value]) -> Display {
    let rows: Vec<Vec<String>> = entries
        .iter()
        .map(|entry| {
            let field = |name: &str| entry[name].as_str().unwrap_or("unknown");
            vec![
                field("status").replace('_', " "),
                field("content").to_owned(),
            ]
        })
        .collect();
    let lines: Vec<String> = rows.iter().map(|row| row.join(": ")).collect();
    Display {
        text: lines.join("\n"),
        details: Some(Details {
            facts: Facts::titled("Plan"),
            body: Body::Table {
                columns: vec!["status".into(), "task".into()],
                rows,
            },
        }),
    }
}

/// What an ask was about and the answer `label` in one line.
#[must_use]
pub fn answered(subject: &str, label: &str) -> String {
    let colon = if subject.ends_with('?') { "" } else { ":" };
    format!("{subject}{colon} {label}")
}

/// What an ask was about and what this client answered.
fn decision(subject: &str, label: &str, feedback: Option<&str>) -> Display {
    let mut text = answered(subject, label);
    let mut entries = vec![
        KeyValue::new("request", subject),
        KeyValue::new("answer", label),
    ];
    if let Some(feedback) = feedback {
        text.push('\n');
        text.push_str(feedback);
        entries.push(KeyValue::new("feedback", feedback));
    }
    Display {
        text,
        details: Some(Details {
            facts: Facts::default(),
            body: Body::KeyValue { entries },
        }),
    }
}

fn timed(facts: Facts, ms: Option<u64>) -> Facts {
    match ms {
        Some(ms) => facts.count("ms", ms),
        None => facts,
    }
}
