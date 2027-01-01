//! Reading a recorded session without building all of it.
//!
//! A long session is a file of 100 MB and more. Most of that is the output
//! of tools, which a compaction took out of the model's view long ago and
//! which a client shows only when somebody scrolls that far back. Building
//! every message of it takes longer than reading the file, and the memory it
//! needs for a moment stays with a host that runs for days.
//!
//! [`Outline::read`] goes over the file once as [`crate::replay`] does, with
//! the same order, checks and totals. It leaves out the text of what the
//! model and its tools wrote and keeps where each message starts instead. The
//! history the model still reads comes complete, and
//! [`RecordedTimeline::load`] reads back the part of the timeline a client
//! shows.

use std::borrow::Cow;
use std::collections::{HashMap, HashSet};
use std::fs::File;
use std::io::{BufRead, BufReader, Read, Seek};
use std::ops::Range;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use chrono::{DateTime, Utc};
use kage_core::message::{MediaSource, ToolCallId};
use kage_core::protocol::TimelineItem;
use kage_core::{Content, Message, MessageId, Role, TokenUsage};
use serde::Deserialize;

use crate::entry::{EntryId, MessageEntry, SessionEntry};
use crate::error::SessionError;
use crate::reader::{SessionReader, decode_line};
use crate::resume::{ReplayResult, capped, replay_tree};
use crate::tree::SessionTree;

/// A recorded session, with its timeline still in the file.
#[derive(Debug)]
pub struct Outline {
    /// What [`crate::replay`] returns for the file, except that its
    /// `timeline` is empty.
    pub replay: ReplayResult,
    /// The timeline that `replay` leaves out.
    pub timeline: RecordedTimeline,
}

impl Outline {
    /// Reads the native session at `path`.
    ///
    /// # Errors
    ///
    /// As [`crate::replay`].
    pub fn read(path: &Path) -> Result<Self, SessionError> {
        Self::of_file(path, open(path)?)
    }

    /// [`Self::read`] of the session already open as `file`.
    pub(crate) fn of_file(path: &Path, file: File) -> Result<Self, SessionError> {
        let (mut replay, reader) = skim(path, file)?;
        let bytes = reader.offset();
        let (file, starts) = reader.into_skimmed();
        let mut messages = Messages::new(path, &starts, file)?;
        for message in &mut replay.history {
            *message = messages.complete(message)?;
        }
        let items = std::mem::take(&mut replay.timeline);
        Ok(Self {
            replay,
            timeline: RecordedTimeline {
                path: path.to_path_buf(),
                bytes,
                items,
                starts,
            },
        })
    }
}

/// The messages of the native session at `path` that record the agents it
/// started, as [`ReplayResult::agent_messages`] gives them.
///
/// # Errors
///
/// As [`crate::replay`].
pub fn agent_messages(path: &Path) -> Result<Vec<Message>, SessionError> {
    let (replay, _) = skim(path, open(path)?)?;
    Ok(replay.agent_messages().cloned().collect())
}

fn open(path: &Path) -> Result<File, SessionError> {
    File::open(path).map_err(|source| SessionError::Io {
        path: path.to_path_buf(),
        source,
    })
}

/// The replay of `file` with empty messages, and the reader that knows where
/// their text is.
fn skim(path: &Path, file: File) -> Result<(ReplayResult, SessionReader), SessionError> {
    let mut reader = SessionReader::skimming(path.to_path_buf(), file)?;
    let tree = SessionTree::read_reader(path, &mut reader)?;
    Ok((replay_tree(path, tree)?, reader))
}

/// The timeline of a recorded session, read from its file where it is shown.
#[derive(Debug)]
pub struct RecordedTimeline {
    path: PathBuf,
    /// How much of the file was read.
    bytes: u64,
    items: Vec<TimelineItem>,
    starts: HashMap<MessageId, u64>,
}

impl RecordedTimeline {
    /// Every item, oldest first. Messages of the model and of tools have all
    /// their blocks, but the blocks are empty: only the id and the name of a
    /// tool call are there. Prompts, compactions, fields of turns, and calls
    /// that started agents with their results, are complete.
    #[must_use]
    pub fn items(&self) -> &[TimelineItem] {
        &self.items
    }

    /// Whether the message `id` is among the items.
    #[must_use]
    pub fn holds(&self, id: MessageId) -> bool {
        self.items
            .iter()
            .any(|item| matches!(item, TimelineItem::Message(message) if message.id == id))
    }

    /// Whether this is the timeline of the session at `path` as the file is
    /// now. Session files only grow, so the length tells.
    #[must_use]
    pub fn is_current(&self, path: &Path) -> bool {
        self.path == path && std::fs::metadata(path).is_ok_and(|meta| meta.len() == self.bytes)
    }

    /// The complete items of `range`, read from the file. A range past the
    /// end has none.
    ///
    /// # Errors
    ///
    /// When the file cannot be read, or no longer holds these messages.
    pub fn load(&self, range: Range<usize>) -> Result<Vec<TimelineItem>, SessionError> {
        let file = BufReader::new(open(&self.path)?);
        let mut messages = Messages::new(&self.path, &self.starts, file)?;
        self.items
            .get(range)
            .unwrap_or_default()
            .iter()
            .map(|item| match item {
                TimelineItem::Message(message) => {
                    messages.complete(message).map(TimelineItem::Message)
                }
                other => Ok(other.clone()),
            })
            .collect()
    }
}

/// Reads complete messages back from the places a [`Skim`] noted.
struct Messages<'a> {
    path: &'a Path,
    starts: &'a HashMap<MessageId, u64>,
    file: BufReader<File>,
    /// Where in the file the next read starts.
    at: u64,
}

impl<'a> Messages<'a> {
    fn new(
        path: &'a Path,
        starts: &'a HashMap<MessageId, u64>,
        mut file: BufReader<File>,
    ) -> Result<Self, SessionError> {
        file.rewind().map_err(|source| SessionError::Io {
            path: path.to_path_buf(),
            source,
        })?;
        Ok(Self {
            path,
            starts,
            file,
            at: 0,
        })
    }

    /// `message` with what its file holds, or itself when it was never
    /// emptied.
    fn complete(&mut self, message: &Arc<Message>) -> Result<Arc<Message>, SessionError> {
        let Some(&start) = self.starts.get(&message.id) else {
            return Ok(Arc::clone(message));
        };
        let io = |source| SessionError::Io {
            path: self.path.to_path_buf(),
            source,
        };
        let mut line = Vec::new();
        let ahead = i64::try_from(start).unwrap_or(i64::MAX) - i64::try_from(self.at).unwrap_or(0);
        self.file.seek_relative(ahead).map_err(io)?;
        let read = (&mut self.file)
            .take(crate::MAX_ENTRY_BYTES.saturating_add(1))
            .read_until(b'\n', &mut line)
            .map_err(io)?;
        self.at = start.saturating_add(u64::try_from(read).unwrap_or(u64::MAX));
        let terminated = line.last() == Some(&b'\n');
        match decode_line(self.path, start, &line, terminated)? {
            Some(SessionEntry::Message(entry)) if entry.message.id == message.id => {
                Ok(capped(entry.message))
            }
            _ => Err(io(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                "the session file was rewritten while it was open",
            ))),
        }
    }
}

/// What a [`SessionReader`] keeps while it reads only the outline of a file.
#[derive(Debug, Default)]
pub(crate) struct Skim {
    /// Where the line of each emptied message starts. Two lines with the
    /// same id hold the same message.
    pub(crate) starts: HashMap<MessageId, u64>,
    /// The calls that started agents. They and their results stay complete,
    /// because a resumed session lists its agents from them.
    agents: HashSet<String>,
}

impl Skim {
    /// The entry on `line`, which starts at `start`, without the text of its
    /// message. `None` for a line that has to be decoded in full: anything
    /// but a message of the model or of a tool, or one that is not as
    /// expected.
    pub(crate) fn read(&mut self, line: &[u8], start: u64) -> Option<SessionEntry> {
        if !line.starts_with(br#"{"type":"message","#) {
            return None;
        }
        let entry: SkimmedEntry = serde_json::from_slice(line).ok()?;
        let message = entry.message;
        if !matches!(message.role, Role::Assistant | Role::ToolResult) {
            return None;
        }
        if self.is_about_agents(&message.content) {
            return None;
        }
        let content = message
            .content
            .into_iter()
            .map(SkimmedBlock::empty)
            .collect::<Option<Vec<_>>>()?;
        self.starts.entry(message.id).or_insert(start);
        Some(SessionEntry::Message(MessageEntry {
            id: entry.id,
            ts: entry.ts,
            message: Arc::new(Message {
                role: message.role,
                content,
                id: message.id,
                parent: message.parent,
                ts: message.ts,
            }),
            usage: entry.usage,
        }))
    }

    /// Whether `content` starts agents or holds the result of one. Notes the
    /// calls that start them, for their results further down the file.
    fn is_about_agents(&mut self, content: &[SkimmedBlock]) -> bool {
        let mut found = false;
        for block in content {
            if let (Some(id), Some("agent" | "swarm")) = (&block.id, block.name.as_deref()) {
                self.agents.insert(id.clone());
                found = true;
            }
            let result = block.call_id.as_ref();
            found |= result.is_some_and(|call| self.agents.contains(call));
        }
        found
    }
}

impl SkimmedBlock<'_> {
    /// The block without its text, or `None` when it is of a kind this does
    /// not know.
    fn empty(self) -> Option<Content> {
        let media = || MediaSource::Url { url: String::new() };
        Some(match self.kind.as_ref() {
            "text" => Content::Text {
                text: String::new(),
            },
            "thinking" => Content::Thinking {
                text: String::new(),
                signature: None,
                duration_ms: None,
            },
            "image" => Content::Image {
                source: media(),
                mime: String::new(),
            },
            "audio" => Content::Audio {
                source: media(),
                mime: String::new(),
            },
            "tool_call" => Content::ToolCall {
                id: ToolCallId::new(self.id?),
                name: self.name?,
                input: serde_json::Value::Null,
            },
            "tool_result_block" => Content::ToolResultBlock {
                call_id: ToolCallId::new(self.call_id?),
                output: String::new(),
                is_error: self.is_error?,
            },
            _ => return None,
        })
    }
}

/// The parts of a [`MessageEntry`] an outline keeps.
#[derive(Deserialize)]
struct SkimmedEntry<'a> {
    id: EntryId,
    ts: DateTime<Utc>,
    #[serde(borrow)]
    message: SkimmedMessage<'a>,
    #[serde(default)]
    usage: Option<TokenUsage>,
}

#[derive(Deserialize)]
struct SkimmedMessage<'a> {
    role: Role,
    #[serde(borrow)]
    content: Vec<SkimmedBlock<'a>>,
    id: MessageId,
    parent: Option<MessageId>,
    ts: DateTime<Utc>,
}

#[derive(Deserialize)]
struct SkimmedBlock<'a> {
    #[serde(borrow, rename = "type")]
    kind: Cow<'a, str>,
    id: Option<String>,
    name: Option<String>,
    call_id: Option<String>,
    is_error: Option<bool>,
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use tempfile::tempdir;

    use super::*;
    use crate::SessionWriter;
    use crate::entry::{BranchEntry, Compaction, FORMAT_VERSION, Header, SessionId};

    fn message(role: Role, content: Vec<Content>) -> SessionEntry {
        SessionEntry::Message(MessageEntry {
            id: EntryId::new(),
            ts: Utc::now(),
            message: Arc::new(Message::new(role, content, None)),
            usage: (role == Role::Assistant).then_some(TokenUsage {
                input: 10,
                output: 5,
                cache_read: 2,
                cache_write: 1,
            }),
        })
    }

    fn text(role: Role, text: &str) -> SessionEntry {
        message(role, vec![Content::Text { text: text.into() }])
    }

    fn calls(ids: &[&str], name: &str) -> SessionEntry {
        let mut content = vec![Content::Thinking {
            text: "hm".into(),
            signature: None,
            duration_ms: Some(40),
        }];
        content.extend(ids.iter().map(|id| Content::ToolCall {
            id: ToolCallId::new(*id),
            name: name.into(),
            input: serde_json::json!({"description": "look", "path": "a.rs"}),
        }));
        message(Role::Assistant, content)
    }

    fn result(id: &str, output: &str) -> SessionEntry {
        let block = Content::ToolResultBlock {
            call_id: ToolCallId::new(id),
            output: output.into(),
            is_error: false,
        };
        let shot = Content::Image {
            source: MediaSource::Base64 {
                data: "AAAA".repeat(20_000),
            },
            mime: "image/png".into(),
        };
        let mut content = vec![block];
        content.extend(id.starts_with('c').then_some(shot));
        message(Role::ToolResult, content)
    }

    fn session(dir: &Path, entries: &[SessionEntry]) -> PathBuf {
        let path = dir.join("session.jsonl");
        let header = Header {
            version: FORMAT_VERSION,
            session: SessionId::new(),
            id: EntryId::new(),
            ts: Utc::now(),
            cwd: PathBuf::from("/work"),
            model: "x:y".into(),
            system_prompt: "sys".into(),
            backend: None,
            parent_session: None,
            parent_entry: None,
        };
        let mut writer = SessionWriter::create(&path, header).unwrap();
        writer.append_many(entries).unwrap();
        path
    }

    /// A conversation with an abandoned branch, a compaction, two agents,
    /// media and a result longer than a live run keeps.
    fn long_session(dir: &Path) -> PathBuf {
        let first = text(Role::User, "first prompt");
        let branch = SessionEntry::Branch(BranchEntry {
            id: EntryId::new(),
            ts: Utc::now(),
            at: first.id(),
        });
        let compaction = SessionEntry::Compaction(Compaction {
            id: EntryId::new(),
            ts: Utc::now(),
            kept: 1,
            summarized: 7,
            summary: "what happened".into(),
            before: Some(900),
        });
        session(
            dir,
            &[
                first,
                text(Role::Assistant, "left behind"),
                branch,
                calls(&["c1"], "read"),
                result(
                    "c1",
                    &"long ".repeat(kage_core::OutputLimits::WIDEST.bytes / 4),
                ),
                calls(&["a1", "a2"], "agent"),
                result("a1", "<agent session=\"x\">found it</agent>"),
                result("a2", "<agent session=\"y\">nothing there</agent>"),
                text(Role::Assistant, "done with the first"),
                text(Role::User, "second prompt"),
                compaction,
                calls(&["c2"], "read"),
                result("c2", "short"),
                text(Role::Assistant, "done"),
            ],
        )
    }

    #[test]
    fn an_outline_loads_back_to_the_whole_replay() {
        let dir = tempdir().unwrap();
        let path = long_session(dir.path());
        let whole = crate::replay(&path).unwrap();
        let outline = Outline::read(&path).unwrap();

        let all = 0..outline.timeline.items().len();
        assert_eq!(outline.timeline.load(all).unwrap(), whole.timeline);
        assert_eq!(
            outline.timeline.load(3..5).unwrap(),
            whole.timeline[3..5].to_vec()
        );
        let same_history = outline.replay.history[1..] == whole.history[1..];
        assert!(same_history, "the model reads the same conversation");
        assert_eq!(
            whole.compacted_agents.len(),
            3,
            "the calls and both results"
        );
        assert_eq!(outline.replay.compacted_agents, whole.compacted_agents);
        let agents: Vec<Message> = whole.agent_messages().cloned().collect();
        assert_eq!(agent_messages(&path).unwrap(), agents);
        assert_eq!(outline.replay.accounting, whole.accounting);
        assert_eq!(outline.replay.usage_total, whole.usage_total);
        assert_eq!(outline.replay.tool_durations, whole.tool_durations);
        assert_eq!(outline.replay.times, whole.times);
    }

    #[test]
    fn an_outline_holds_no_text_of_the_model_or_of_tools() {
        let dir = tempdir().unwrap();
        let outline = Outline::read(&long_session(dir.path())).unwrap();
        let shown = serde_json::to_string(outline.timeline.items()).unwrap();
        for gone in ["long long", "AAAA", "done with the first"] {
            assert!(!shown.contains(gone), "{gone} is still in memory");
        }
        for kept in [
            "first prompt",
            "second prompt",
            "nothing there",
            "what happened",
        ] {
            assert!(shown.contains(kept), "{kept} is missing");
        }
    }

    #[test]
    fn a_session_opened_with_its_outline_still_appends_at_the_end() {
        let dir = tempdir().unwrap();
        let path = long_session(dir.path());
        let before = std::fs::read(&path).unwrap();
        let (mut writer, outline) = SessionWriter::open_native_outline(&path).unwrap().unwrap();
        writer.append(&text(Role::User, "third prompt")).unwrap();

        let after = std::fs::read(&path).unwrap();
        assert!(after.starts_with(&before), "nothing was overwritten");
        assert_eq!(
            crate::replay(&path).unwrap().timeline.len(),
            outline.timeline.items().len() + 1
        );
    }
}
