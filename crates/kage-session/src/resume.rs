//! Replay a session file back into an in-memory history.
//!
//! [`replay`] walks the active chain of a session, as
//! [`crate::tree::SessionTree`] defines it, and reconstructs the
//! [`Vec<Message>`] that the loop's `cx.history` would hold
//! immediately after the last recorded entry. Compactions are applied
//! exactly as the loop applied them at write time: the named number of
//! leading messages is dropped and replaced by a synthetic user
//! message carrying the recorded summary text, matching the role and
//! framing the live loop inserts so a resumed history is
//! byte-identical to a fresh one. Entries on abandoned branches are
//! skipped, so model, title, usage and compaction are all
//! chain-local.
//!
//! [`find_by_prefix`] and [`find_last`] resolve a session file path from a
//! directory either by id prefix or by most-recent header timestamp.

use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use chrono::{DateTime, Utc};
use kage_core::protocol::{CompactionRecord, TimelineItem};
use kage_core::{Content, CostStatus, Message, MessageId, Role, TokenUsage};

use crate::entry::{Compaction, Header, MessageEntry, SessionEntry};
use crate::error::SessionError;
use crate::tree::SessionTree;

/// Result of replaying a session: enough state to seed an `AgentContext`
/// and resume from the last recorded turn.
#[derive(Debug)]
pub struct ReplayResult {
    /// The session's header, carrying provenance and the original model.
    pub header: Header,
    /// Reconstructed conversation history, post-compaction. Each message
    /// is shared with its [`TimelineItem::Message`].
    pub history: Vec<Arc<Message>>,
    /// The messages compaction summarized out of `history` that hold an
    /// `agent` or `swarm` call or an agent's result, in file order. The
    /// agents they record still ran, so a resume lists them.
    pub compacted_agents: Vec<Arc<Message>>,
    /// Active model id at the end of the session, taking any
    /// [`SessionEntry::ModelChange`] entries into account.
    pub model: String,
    /// Tool-call durations recovered from the entry timestamps. Key is
    /// the `ToolCallId` as a string; value is milliseconds from the
    /// call's `MessageEntry.ts` to the matching result's `ts`.
    pub tool_durations: HashMap<String, u64>,
    /// Sum of persisted message usage and [`crate::RejectedUsage`] on the
    /// active chain, including usage preceding compactions. Returned as four
    /// scalars instead of a `TokenUsage` to keep this crate's public surface free of
    /// `kage-core` types in result-only positions; the host folds it
    /// into `AgentContext::budget` on resume.
    pub usage_total: ReplayUsage,
    /// Billable usage and saved dollar estimates belonging to this session.
    /// Forked agents exclude the context inherited before their own marker.
    pub accounting: ReplayAccounting,
    /// Time the session spent working, rebuilt from entry timestamps.
    /// Forked agents exclude the context inherited before their own marker.
    pub times: ReplayTimes,
    /// Wire identifier of the most recent
    /// [`SessionEntry::ThinkingLevelChange`], or `None` if the session
    /// never recorded one. The host parses it back into a
    /// `ThinkingLevel` and seeds `AgentContext::thinking_level` so a
    /// resumed session keeps the level the user last selected.
    pub thinking_level: Option<String>,
    /// Text of the most recent [`SessionEntry::Title`], or `None` if the
    /// session never recorded one.
    pub title: Option<String>,
    /// Latest swarm mode recorded by a
    /// `kage:swarm_mode` custom entry, or `None` if the session never
    /// toggled it. The host seeds its swarm mode flag from this so a
    /// resumed session keeps the mode without injecting the block
    /// again.
    pub swarm_mode: Option<bool>,
    /// Latest plan mode recorded by a `kage:plan_mode` custom entry, or
    /// `None` if the session never toggled it.
    pub plan_mode: Option<bool>,
    /// The conversation as the user saw it, oldest first: every
    /// message in order with each compaction as a card at the point
    /// it ran, carrying the counts and tokens the file records. A
    /// compaction shrinks the model's `history`, never this view.
    pub timeline: Vec<TimelineItem>,
}

impl ReplayResult {
    /// Every message that records an agent the session started: the
    /// ones compaction summarized away, then the history, in order.
    pub fn agent_messages(&self) -> impl Iterator<Item = &Message> {
        self.compacted_agents
            .iter()
            .chain(&self.history)
            .map(AsRef::as_ref)
    }
}

/// Billable totals reconstructed from the selected session ancestry.
///
/// Saved known amounts are never repriced. Legacy usage is grouped by its
/// historical model so the host can estimate it using current pricing.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct ReplayAccounting {
    /// Charged tokens belonging to this session, excluding an agent's prefix.
    pub usage: TokenUsage,
    /// Subtotal of saved known USD estimates, without legacy estimates.
    pub cost: f64,
    /// Quality of the subtotal and any legacy usage awaiting estimation.
    pub cost_status: CostStatus,
    /// Usage without a cost annotation, keyed by canonical historical model.
    pub legacy_usage: BTreeMap<String, TokenUsage>,
    /// The same accounting split by the canonical model each attempt
    /// ran. Legacy usage of a model is in its row's `usage` but not its
    /// `cost`, and marks the row [`CostStatus::Estimated`].
    pub models: BTreeMap<String, ModelAccounting>,
}

/// Billable usage and saved dollar estimates of one model.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct ModelAccounting {
    /// Charged tokens the model used.
    pub usage: TokenUsage,
    /// Subtotal of saved known USD estimates, without legacy estimates.
    pub cost: f64,
    /// Quality of the subtotal and any legacy usage awaiting estimation.
    pub cost_status: CostStatus,
}

impl ModelAccounting {
    /// Adds one attempt: its `usage`, and its saved `cost`, where `None`
    /// is legacy usage without one.
    fn record(&mut self, usage: Option<TokenUsage>, cost: Option<&crate::UsageCost>) {
        match usage {
            Some(usage) => add_usage(&mut self.usage, usage),
            None => self.cost_status = CostStatus::Incomplete,
        }
        match cost.map(|cost| cost.amount) {
            Some(Some(amount)) => self.cost += amount,
            Some(None) => self.cost_status = CostStatus::Incomplete,
            None if usage.is_some() => {
                self.cost_status = self.cost_status.merge(CostStatus::Estimated);
            }
            None => {}
        }
    }
}

impl ReplayAccounting {
    fn record(&mut self, usage: Option<TokenUsage>, cost: Option<&crate::UsageCost>, model: &str) {
        let model = cost.map_or_else(
            || model.to_owned(),
            |cost| kage_core::canonical_model(&cost.model),
        );
        let mut total = ModelAccounting {
            usage: self.usage,
            cost: self.cost,
            cost_status: self.cost_status,
        };
        total.record(usage, cost);
        (self.usage, self.cost, self.cost_status) = (total.usage, total.cost, total.cost_status);
        self.models
            .entry(model.clone())
            .or_default()
            .record(usage, cost);
        if cost.is_none()
            && let Some(usage) = usage
        {
            add_usage(self.legacy_usage.entry(model).or_default(), usage);
        }
    }
}

/// Time a session spent working, rebuilt from the timestamps of its
/// messages and compactions.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ReplayTimes {
    /// Milliseconds spent waiting on models: from each message or
    /// compaction to the reply or compaction that followed it.
    pub model_ms: u64,
    /// Milliseconds the session was busy: every gap between messages
    /// and compactions except the wait for the user's next prompt.
    pub busy_ms: u64,
}

impl ReplayTimes {
    /// Counts the gap from the previous step, at `last`, to one at
    /// `at`, then moves `last` to `at`. The gap before a user's prompt
    /// is idle, and the gap before a reply or a compaction is a wait on
    /// a model.
    fn step(&mut self, last: &mut Option<DateTime<Utc>>, at: DateTime<Utc>, role: Option<Role>) {
        if let Some(previous) = last.replace(at)
            && role != Some(Role::User)
        {
            let gap = u64::try_from(at.signed_duration_since(previous).num_milliseconds())
                .unwrap_or_default();
            self.busy_ms = self.busy_ms.saturating_add(gap);
            if matches!(role, None | Some(Role::Assistant)) {
                self.model_ms = self.model_ms.saturating_add(gap);
            }
        }
    }
}

fn add_usage(total: &mut TokenUsage, usage: TokenUsage) {
    total.input = total.input.saturating_add(usage.input);
    total.output = total.output.saturating_add(usage.output);
    total.cache_read = total.cache_read.saturating_add(usage.cache_read);
    total.cache_write = total.cache_write.saturating_add(usage.cache_write);
}

/// Cumulative token totals replayed from a session file, plus the
/// most recent accepted turn's full prompt size for context-fill display.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ReplayUsage {
    /// Sum of `usage.input` across accepted and rejected assistant responses.
    pub input: u64,
    /// Sum of `usage.output` across accepted and rejected assistant responses.
    pub output: u64,
    /// Sum of `usage.cache_read` across accepted and rejected assistant responses.
    pub cache_read: u64,
    /// Sum of `usage.cache_write` across accepted and rejected assistant responses.
    pub cache_write: u64,
    /// Sum of `input + output + cache_read + cache_write` of the last
    /// accepted assistant turn that recorded usage since the most recent
    /// compaction. Compared to the model's context window for the
    /// modeline percentage on resume; `0` after a compaction and before a
    /// later turn records usage.
    pub last_context: u64,
}

impl ReplayUsage {
    fn add(&mut self, usage: TokenUsage) {
        self.input = self.input.saturating_add(usage.input);
        self.output = self.output.saturating_add(usage.output);
        self.cache_read = self.cache_read.saturating_add(usage.cache_read);
        self.cache_write = self.cache_write.saturating_add(usage.cache_write);
    }
}

/// `message` with each tool result cut to the size a live run keeps.
/// Sessions recorded before tool results were capped can hold results
/// of many megabytes. Replay applies the same cap as a live run, so an
/// oversized result is bounded however the session was written.
fn capped(mut message: Arc<Message>) -> Arc<Message> {
    let over = |block: &Content| {
        matches!(block, Content::ToolResultBlock { output, .. }
            if output.len() > kage_core::MAX_TOOL_RESULT_BYTES)
    };
    if message.content.iter().any(over) {
        for block in &mut Arc::make_mut(&mut message).content {
            if let Content::ToolResultBlock { output, .. } = block
                && output.len() > kage_core::MAX_TOOL_RESULT_BYTES
            {
                *output = kage_core::cap_tool_result(std::mem::take(output));
            }
        }
    }
    message
}

/// Record one message entry on both views: the model's `history` and
/// the user's `timeline` share the capped message, and the entry's
/// timestamps feed the tool-call durations.
fn record_message(
    entry: MessageEntry,
    call_starts: &mut HashMap<String, DateTime<Utc>>,
    tool_durations: &mut HashMap<String, u64>,
    timeline: &mut Vec<TimelineItem>,
    history: &mut Vec<Arc<Message>>,
) {
    let ts = entry.ts;
    for block in &entry.message.content {
        match block {
            Content::ToolCall { id, .. } => {
                call_starts.insert(id.to_string(), ts);
            }
            Content::ToolResultBlock { call_id, .. } => {
                if let Some(start) = call_starts.remove(&call_id.to_string()) {
                    let delta = ts.signed_duration_since(start).num_milliseconds();
                    if delta >= 0 {
                        tool_durations.insert(
                            call_id.to_string(),
                            u64::try_from(delta).unwrap_or(u64::MAX),
                        );
                    }
                }
            }
            _ => {}
        }
    }
    let message = capped(entry.message);
    timeline.push(TimelineItem::Message(Arc::clone(&message)));
    history.push(message);
}

/// Replay the active chain of a native session, returning the final history.
///
/// External sessions cannot be restored from their local presentation history
/// and return an error instead.
pub fn replay(path: &Path) -> Result<ReplayResult, SessionError> {
    replay_tree(path, SessionTree::read(path)?)
}

pub(crate) fn replay_file(path: &Path, file: std::fs::File) -> Result<ReplayResult, SessionError> {
    let reader = crate::reader::SessionReader::from_file(path.to_path_buf(), file)?;
    replay_tree(path, SessionTree::read_reader(path, reader)?)
}

/// [`replay`] of a tree already read from `path`, taking its entries
/// rather than copying them. `path` only names the file in errors.
///
/// # Errors
///
/// As [`replay`], for an external session.
#[expect(
    clippy::too_many_lines,
    reason = "one ordered pass keeps history and accounting on the same branch"
)]
pub fn replay_tree(path: &Path, tree: SessionTree) -> Result<ReplayResult, SessionError> {
    let (header, entries) = tree.into_active();
    if header.backend.is_some() {
        return Err(SessionError::Io {
            path: path.to_path_buf(),
            source: std::io::Error::new(
                std::io::ErrorKind::Unsupported,
                "native replay cannot restore an external session",
            ),
        });
    }

    let mut model = kage_core::canonical_model(&header.model);
    let mut accounting_model = model.clone();
    let mut accounting = ReplayAccounting::default();
    let mut pending_cost: Option<crate::UsageCost> = None;
    let parent = header.parent_session.map(|parent| parent.to_string());
    let mut own_marker_seen = false;
    let mut thinking_level: Option<String> = None;
    let mut title: Option<String> = None;
    let mut swarm_mode: Option<bool> = None;
    let mut plan_mode: Option<bool> = None;
    let mut history: Vec<Arc<Message>> = Vec::new();
    let mut compacted_agents: Vec<Arc<Message>> = Vec::new();
    // `call_starts` tracks the wall-clock time each ToolCall was
    // appended; on a matching ToolResult we compute the elapsed
    // duration so resumed sessions can show real `Took Xms` instead
    // of `Took 0ms` (which the renderer would otherwise compute from
    // back-to-back replay pushes).
    let mut call_starts: HashMap<String, DateTime<Utc>> = HashMap::new();
    let mut tool_durations: HashMap<String, u64> = HashMap::new();
    let mut usage_total = ReplayUsage::default();
    let mut times = ReplayTimes::default();
    let mut last_step: Option<DateTime<Utc>> = None;
    let mut timeline: Vec<TimelineItem> = Vec::new();
    // Index into `timeline` of the newest compaction card still missing
    // its `after` count. The first usage recorded after the compaction
    // is the post-compaction context fill, so the next usage-carrying
    // message fills it in.
    let mut pending_after: Option<usize> = None;
    for entry in entries {
        let cost = match &entry {
            SessionEntry::Custom(custom) => {
                let cost = if pending_cost
                    .as_ref()
                    .is_some_and(|cost| cost.entry == custom.id)
                {
                    pending_cost.take()
                } else {
                    None
                };
                if let Some(annotation) =
                    crate::UsageCost::from_custom(custom).map_err(|source| SessionError::Io {
                        path: path.to_path_buf(),
                        source: std::io::Error::new(std::io::ErrorKind::InvalidData, source),
                    })?
                {
                    pending_cost = Some(annotation);
                }
                cost
            }
            _ => pending_cost.take().filter(|cost| cost.entry == entry.id()),
        };
        match entry {
            SessionEntry::Header(_) | SessionEntry::Branch(_) | SessionEntry::Label(_) => {}
            SessionEntry::Message(m) => {
                times.step(&mut last_step, m.ts, Some(m.message.role));
                if m.message.role == Role::Assistant || m.usage.is_some() {
                    accounting.record(m.usage, cost.as_ref(), &accounting_model);
                }
                if let Some(u) = m.usage {
                    usage_total.add(u);
                    let fill = u
                        .input
                        .saturating_add(u.output)
                        .saturating_add(u.cache_read)
                        .saturating_add(u.cache_write);
                    usage_total.last_context = fill;
                    if let Some(at) = pending_after.take()
                        && let TimelineItem::Compaction(card) = &mut timeline[at]
                    {
                        card.after = Some(fill);
                    }
                }
                record_message(
                    m,
                    &mut call_starts,
                    &mut tool_durations,
                    &mut timeline,
                    &mut history,
                );
            }
            SessionEntry::Compaction(c) => {
                times.step(&mut last_step, c.ts, None);
                compacted_agents.extend(
                    apply_compaction(&mut history, &c)
                        .into_iter()
                        .filter(|message| records_agents(message)),
                );
                usage_total.last_context = 0;
                // The entry sits where the compaction ran, after every
                // turn it could see, so the card goes there too and a
                // resumed transcript reads like the live one did.
                timeline.push(TimelineItem::Compaction(CompactionRecord {
                    summarized: c.summarized,
                    kept: c.kept,
                    before: c.before,
                    after: None,
                    summary: c.summary,
                }));
                let at = timeline.len() - 1;
                pending_after = Some(at);
            }
            SessionEntry::ModelChange(mc) => {
                model = kage_core::canonical_model(&mc.model);
                accounting_model.clone_from(&model);
            }
            SessionEntry::ThinkingLevelChange(t) => thinking_level = Some(t.level),
            SessionEntry::Title(t) => title = Some(t.title),
            SessionEntry::Custom(c) => {
                if !own_marker_seen
                    && crate::list::is_agent_marker(&c)
                    && parent.is_some()
                    && c.data.get("parent").and_then(serde_json::Value::as_str) == parent.as_deref()
                {
                    accounting = ReplayAccounting::default();
                    times = ReplayTimes::default();
                    accounting_model = kage_core::canonical_model(&header.model);
                    own_marker_seen = true;
                }
                let rejected =
                    crate::RejectedUsage::from_custom(&c).map_err(|source| SessionError::Io {
                        path: path.to_path_buf(),
                        source: std::io::Error::new(std::io::ErrorKind::InvalidData, source),
                    })?;
                if let Some(rejected) = rejected {
                    usage_total.add(rejected.usage);
                    accounting.record(Some(rejected.usage), cost.as_ref(), &accounting_model);
                }
                if let Some(change) = crate::package::FieldChange::of_custom(&c) {
                    timeline.push(TimelineItem::TurnField {
                        turn: change.turn,
                        field: change.field,
                        at: change.at,
                    });
                }
                read_mode(&c, &mut swarm_mode, &mut plan_mode);
            }
        }
    }
    Ok(ReplayResult {
        header,
        history,
        compacted_agents,
        model,
        tool_durations,
        usage_total,
        accounting,
        times,
        thinking_level,
        title,
        swarm_mode,
        plan_mode,
        timeline,
    })
}

/// Read a swarm or plan mode toggle from a custom entry into the
/// latest value of that mode.
fn read_mode(c: &crate::Custom, swarm: &mut Option<bool>, plan: &mut Option<bool>) {
    let on = c.data.get("on").and_then(serde_json::Value::as_bool);
    match c.kind.as_str() {
        crate::list::SWARM_MODE_ENTRY_KIND => *swarm = on,
        crate::list::PLAN_MODE_ENTRY_KIND => *plan = on,
        _ => {}
    }
}

/// Whether `message` starts an agent or carries an agent's result.
fn records_agents(message: &Message) -> bool {
    message.content.iter().any(|block| match block {
        Content::ToolCall { name, .. } => name == "agent" || name == "swarm",
        Content::ToolResultBlock { output, .. } => kage_core::is_agent_result(output),
        _ => false,
    })
}

/// Replace the messages `compaction` summarized at the front of
/// `history` with its summary, as the loop did, and give back the
/// messages it replaced.
fn apply_compaction(history: &mut Vec<Arc<Message>>, compaction: &Compaction) -> Vec<Arc<Message>> {
    // Files from before shell output was recorded can count more
    // summarized messages than they hold, which would leave a result
    // without its call at the front.
    let mut split = compaction.summarized.min(history.len());
    while history
        .get(split)
        .is_some_and(|m| m.role == Role::ToolResult)
    {
        split += 1;
    }
    history
        .splice(
            ..split,
            std::iter::once(Arc::new(Message {
                role: Role::User,
                content: vec![Content::Text {
                    text: compaction.summary.clone(),
                }],
                id: MessageId::new(),
                parent: None,
                ts: compaction.ts,
            })),
        )
        .collect()
}

/// Find the session file in `dir` whose id starts with `prefix`. Returns
/// `Ok(None)` if no match exists; an error if the prefix is empty or
/// ambiguous.
pub fn find_by_prefix(dir: &Path, prefix: &str) -> Result<Option<PathBuf>, SessionError> {
    if prefix.is_empty() {
        return Err(SessionError::Io {
            path: dir.to_path_buf(),
            source: std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                "session id prefix is empty",
            ),
        });
    }
    // Each file is named for its session id, so the names alone answer
    // without opening a single session.
    let mut matches = session_files(dir)?
        .into_iter()
        .filter(|(id, _)| id.starts_with(prefix));
    let Some((_, first)) = matches.next() else {
        return Ok(None);
    };
    if matches.next().is_some() {
        return Err(SessionError::Io {
            path: dir.to_path_buf(),
            source: std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                format!("session id prefix '{prefix}' is ambiguous"),
            ),
        });
    }
    Ok(Some(first))
}

/// Find the most recently created session in `dir` that was recorded
/// in working directory `cwd`, skipping agent and external sessions. Candidates are
/// ranked by their header timestamp, so a copied or renamed file whose
/// name sorts high cannot win over a session that is newer by its
/// header; stems break ties, newest first.
pub fn find_last(dir: &Path, cwd: &Path) -> Result<Option<PathBuf>, SessionError> {
    let mut files = session_files(dir)?;
    files.sort_by(|a, b| b.0.cmp(&a.0));
    let mut ranked: Vec<(DateTime<Utc>, String, PathBuf)> = files
        .into_iter()
        .filter_map(|(stem, path)| user_session_header(&path, cwd).map(|ts| (ts, stem, path)))
        .collect();
    ranked.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| b.1.cmp(&a.1)));
    Ok(ranked.into_iter().next().map(|(_, _, path)| path))
}

/// The `*.jsonl` files under the sessions directory `dir`, in every place
/// the layout puts them ([`crate::layout`]), matching the extension
/// without case, so a `SESSION.JSONL` copy is a candidate too. A missing
/// directory has none.
pub(crate) fn jsonl_candidates(dir: &Path) -> Result<Vec<PathBuf>, SessionError> {
    crate::layout::session_files(dir).map_err(|err| SessionError::Io {
        path: dir.to_path_buf(),
        source: err,
    })
}

/// The candidate session files of `dir` with their file stems, which
/// are the session ids. Stems are kept lossy, so a file with a
/// non-UTF8 name still lists and only misses a prefix that is not a
/// prefix of its lossy form. A missing directory has none.
fn session_files(dir: &Path) -> Result<Vec<(String, PathBuf)>, SessionError> {
    Ok(jsonl_candidates(dir)?
        .into_iter()
        .map(|path| {
            let stem = path
                .file_stem()
                .map(|stem| stem.to_string_lossy().into_owned())
                .unwrap_or_default();
            (stem, path)
        })
        .collect())
}

/// The header timestamp when `path` starts with a header recorded in
/// `cwd` and is a native user session, through the one
/// session-identity scan the summary and `is_agent_session` share.
/// `None` when it is not a user session for `cwd`.
fn user_session_header(path: &Path, cwd: &Path) -> Option<DateTime<Utc>> {
    let file = std::fs::File::open(path).ok()?;
    let mut line = Vec::new();
    let n = crate::list::read_line_capped(&mut std::io::BufReader::new(file), &mut line).ok()?;
    if n == 0 {
        return None;
    }
    let header = serde_json::from_slice::<SessionEntry>(&line).ok();
    let ts = match header {
        Some(SessionEntry::Header(header)) if header.cwd == cwd && header.backend.is_none() => {
            header.ts
        }
        _ => return None,
    };
    (!crate::list::is_agent_session(path)).then_some(ts)
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use chrono::Utc;
    use kage_core::{Content, Message, Role, ToolCallId};
    use tempfile::tempdir;

    use super::*;
    use crate::entry::{
        Compaction, Custom, EntryId, FORMAT_VERSION, Header, MessageEntry, ModelChange,
        SessionEntry, SessionId,
    };
    use crate::writer::SessionWriter;

    fn fresh_header() -> Header {
        Header {
            version: FORMAT_VERSION,
            session: SessionId::new(),
            id: EntryId::new(),
            ts: Utc::now(),
            cwd: PathBuf::from("/work"),
            model: "anthropic:claude".into(),
            system_prompt: "be helpful".into(),
            parent_session: None,
            backend: None,
            parent_entry: None,
        }
    }

    fn message_entry(role: Role, text: &str) -> SessionEntry {
        SessionEntry::Message(MessageEntry {
            id: EntryId::new(),
            ts: Utc::now(),
            message: Arc::new(Message::new(
                role,
                vec![Content::Text {
                    text: text.to_owned(),
                }],
                None,
            )),
            usage: None,
        })
    }

    fn write(path: &Path, header: Header, entries: &[SessionEntry]) {
        let mut w = SessionWriter::create(path, header).unwrap();
        for e in entries {
            w.append(e).unwrap();
        }
    }

    #[test]
    fn rejected_usage_only_replays_totals_without_completion() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("rejected.jsonl");
        write(
            &path,
            fresh_header(),
            &[SessionEntry::Custom(Custom {
                id: EntryId::new(),
                ts: Utc::now(),
                kind: "kage:rejected_usage".into(),
                data: serde_json::json!({"input": 11, "output": 7, "cache_read": 5, "cache_write": 3}),
            })],
        );
        let result = replay(&path).unwrap();
        assert_eq!(
            result.usage_total,
            ReplayUsage {
                input: 11,
                output: 7,
                cache_read: 5,
                cache_write: 3,
                last_context: 0,
            }
        );
        assert!(result.history.is_empty());
        assert!(result.timeline.is_empty());
    }

    #[test]
    fn rejected_usage_preserves_context_history_and_pending_compaction() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("rejected.jsonl");
        let usage = TokenUsage {
            input: 11,
            output: 7,
            cache_read: 5,
            cache_write: 3,
        };
        let mut accepted = message_entry(Role::Assistant, "accepted");
        let SessionEntry::Message(ref mut message) = accepted else {
            panic!();
        };
        message.usage = Some(usage);
        write(
            &path,
            fresh_header(),
            &[
                message_entry(Role::User, "question"),
                accepted.clone(),
                SessionEntry::Compaction(Compaction {
                    id: EntryId::new(),
                    ts: Utc::now(),
                    summarized: 1,
                    kept: 1,
                    summary: "summary".into(),
                    before: Some(100),
                }),
            ],
        );
        let history = |result: &ReplayResult| {
            result
                .history
                .iter()
                .map(|message| {
                    (
                        message.role,
                        message.content.clone(),
                        message.parent,
                        message.ts,
                    )
                })
                .collect::<Vec<_>>()
        };
        let before = replay(&path).unwrap();
        let mut writer = SessionWriter::open(&path).unwrap();
        writer
            .append(&crate::RejectedUsage { usage }.into_entry(EntryId::new(), Utc::now()))
            .unwrap();
        let after = replay(&path).unwrap();
        assert_eq!(history(&after), history(&before));
        assert_eq!(after.timeline, before.timeline);
        assert_eq!(
            after.usage_total,
            ReplayUsage {
                input: 22,
                output: 14,
                cache_read: 10,
                cache_write: 6,
                last_context: 0,
            }
        );
        let SessionEntry::Message(ref mut message) = accepted else {
            panic!();
        };
        message.id = EntryId::new();
        writer.append(&accepted).unwrap();
        let before = replay(&path).unwrap();
        let card = before
            .timeline
            .iter()
            .find_map(|item| match item {
                TimelineItem::Compaction(card) => Some(card),
                TimelineItem::Message(_) | TimelineItem::TurnField { .. } => None,
            })
            .unwrap();
        assert_eq!(card.after, Some(26));
        writer
            .append(
                &crate::RejectedUsage {
                    usage: TokenUsage {
                        input: 1000,
                        ..usage
                    },
                }
                .into_entry(EntryId::new(), Utc::now()),
            )
            .unwrap();
        let after = replay(&path).unwrap();
        assert_eq!(history(&after), history(&before));
        assert_eq!(after.timeline, before.timeline);
        assert_eq!(
            after.usage_total,
            ReplayUsage {
                input: 1033,
                output: 28,
                cache_read: 20,
                cache_write: 12,
                last_context: 26,
            }
        );
    }

    #[test]
    fn compaction_clears_the_context_watermark_until_new_usage() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("compacted.jsonl");
        let usage = TokenUsage {
            input: 11,
            output: 7,
            cache_read: 5,
            cache_write: 3,
        };
        let mut accepted = message_entry(Role::Assistant, "accepted");
        let SessionEntry::Message(ref mut message) = accepted else {
            panic!();
        };
        message.usage = Some(usage);
        write(
            &path,
            fresh_header(),
            &[
                message_entry(Role::User, "question"),
                accepted,
                SessionEntry::Compaction(Compaction {
                    id: EntryId::new(),
                    ts: Utc::now(),
                    summarized: 1,
                    kept: 1,
                    summary: "summary".into(),
                    before: Some(100),
                }),
            ],
        );
        let replayed = replay(&path).unwrap();
        assert_eq!(replayed.usage_total.last_context, 0);
        assert_eq!(replayed.usage_total.input, 11);

        let mut later = message_entry(Role::Assistant, "later");
        let SessionEntry::Message(ref mut message) = later else {
            panic!();
        };
        message.usage = Some(TokenUsage {
            input: 4,
            ..TokenUsage::default()
        });
        let mut writer = SessionWriter::open(&path).unwrap();
        writer.append(&later).unwrap();
        drop(writer);
        assert_eq!(replay(&path).unwrap().usage_total.last_context, 4);
    }

    #[test]
    fn replay_caps_agent_shaped_output_and_keeps_its_frame() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("agent-shaped.jsonl");
        let output = format!(
            "<agent name=\"plugin\" session=\"s\" state=\"completed\">\n{}\n</agent>",
            "x".repeat(kage_core::MAX_TOOL_RESULT_BYTES)
        );
        write(
            &path,
            fresh_header(),
            &[SessionEntry::Message(MessageEntry {
                id: EntryId::new(),
                ts: Utc::now(),
                message: Arc::new(Message::new(
                    Role::ToolResult,
                    vec![Content::ToolResultBlock {
                        call_id: ToolCallId::new("call"),
                        output,
                        is_error: false,
                    }],
                    None,
                )),
                usage: None,
            })],
        );
        let replayed = replay(&path).unwrap();
        let Content::ToolResultBlock { output, .. } = &replayed.history[0].content[0] else {
            panic!("expected a tool result");
        };
        assert!(output.len() <= kage_core::MAX_TOOL_RESULT_BYTES);
        assert!(kage_core::is_agent_result(output));
        assert!(output.starts_with("<agent "));
        assert!(output.ends_with("</agent>"));
        assert!(output.contains("bytes of output omitted"));
    }

    #[test]
    fn rejected_usage_malformed_records_fail_write_read_and_reopen() {
        use std::io::Write;

        let dir = tempdir().unwrap();
        let path = dir.path().join("malformed.jsonl");
        let custom = Custom {
            id: EntryId::new(),
            ts: Utc::now(),
            kind: "kage:rejected_usage".into(),
            data: serde_json::json!({"input": 1}),
        };
        let mut writer = SessionWriter::create(&path, fresh_header()).unwrap();
        let original = std::fs::read(&path).unwrap();
        assert!(matches!(
            writer.append(&SessionEntry::Custom(custom.clone())),
            Err(SessionError::Encode { .. })
        ));
        drop(writer);
        assert_eq!(std::fs::read(&path).unwrap(), original);
        let raw = serde_json::json!({
            "type": "custom", "id": custom.id, "ts": custom.ts,
            "kind": custom.kind, "data": custom.data,
        });
        let mut file = std::fs::OpenOptions::new()
            .append(true)
            .open(&path)
            .unwrap();
        writeln!(file, "{raw}").unwrap();
        drop(file);
        let malformed = std::fs::read(&path).unwrap();
        assert!(matches!(
            replay(&path),
            Err(SessionError::Decode { line: 2, .. })
        ));
        assert!(matches!(
            SessionWriter::open_native_replay(&path),
            Err(SessionError::Decode { line: 2, .. })
        ));
        assert_eq!(std::fs::read(&path).unwrap(), malformed);
    }

    #[test]
    fn rejected_usage_totals_saturate_without_context_fill() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("saturated.jsonl");
        let usage = TokenUsage {
            input: u64::MAX,
            output: u64::MAX,
            cache_read: u64::MAX,
            cache_write: u64::MAX,
        };
        write(
            &path,
            fresh_header(),
            &[
                crate::RejectedUsage { usage }.into_entry(EntryId::new(), Utc::now()),
                crate::RejectedUsage { usage }.into_entry(EntryId::new(), Utc::now()),
            ],
        );
        assert_eq!(
            replay(&path).unwrap().usage_total,
            ReplayUsage {
                input: u64::MAX,
                output: u64::MAX,
                cache_read: u64::MAX,
                cache_write: u64::MAX,
                last_context: 0,
            }
        );
    }

    #[test]
    fn rejected_usage_survives_branch_fork_copy_and_locked_reopen() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("source.jsonl");
        let rejected = |input| {
            crate::RejectedUsage {
                usage: TokenUsage {
                    input,
                    output: input * 2,
                    cache_read: input * 3,
                    cache_write: input * 4,
                },
            }
            .into_entry(EntryId::new(), Utc::now())
        };
        let first = rejected(10);
        let abandoned = rejected(100);
        let head = rejected(1);
        write(
            &path,
            fresh_header(),
            &[
                message_entry(Role::User, "question"),
                first.clone(),
                abandoned.clone(),
                SessionEntry::Branch(crate::BranchEntry {
                    id: EntryId::new(),
                    ts: Utc::now(),
                    at: first.id(),
                }),
                head.clone(),
            ],
        );
        let expected = ReplayUsage {
            input: 11,
            output: 22,
            cache_read: 33,
            cache_write: 44,
            last_context: 0,
        };
        let tree = SessionTree::read(&path).unwrap();
        assert!(tree.contains(abandoned.id()));
        assert_eq!(replay_tree(&path, tree).unwrap().usage_total, expected);
        let forked = dir.path().join("forked.jsonl");
        assert!(!crate::fork(&path, &forked, SessionId::new(), head.id()).unwrap());
        let original = replay(&path).unwrap();
        let forked_result = replay(&forked).unwrap();
        assert_eq!(forked_result.usage_total, expected);
        assert_eq!(forked_result.history, original.history);
        assert_eq!(forked_result.timeline, original.timeline);
        let entries: Vec<_> = crate::SessionReader::iter(&forked)
            .unwrap()
            .collect::<Result<_, _>>()
            .unwrap();
        assert!(entries.iter().any(|entry| entry == &first));
        assert!(entries.iter().any(|entry| entry == &head));
        assert!(!entries.iter().any(|entry| entry.id() == abandoned.id()));
        let alternate = dir.path().join("alternate.jsonl");
        crate::fork(&path, &alternate, SessionId::new(), abandoned.id()).unwrap();
        assert_eq!(
            replay(&alternate).unwrap().usage_total,
            ReplayUsage {
                input: 110,
                output: 220,
                cache_read: 330,
                cache_write: 440,
                last_context: 0,
            }
        );
        let copied = dir.path().join("copy.jsonl");
        std::fs::copy(&forked, &copied).unwrap();
        let (mut writer, reopened) = SessionWriter::open_native_replay(&copied).unwrap().unwrap();
        assert_eq!(reopened.usage_total, expected);
        assert_eq!(reopened.history, original.history);
        writer.append(&rejected(1)).unwrap();
        drop(writer);
        assert_eq!(
            replay(&copied).unwrap().usage_total,
            ReplayUsage {
                input: 12,
                output: 24,
                cache_read: 36,
                cache_write: 48,
                last_context: 0,
            }
        );
        assert_eq!(replay(&forked).unwrap().usage_total, expected);
    }

    #[test]
    fn native_replay_rejects_external_sessions() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("external.jsonl");
        let mut header = fresh_header();
        header.cwd = dir.path().to_path_buf();
        header.backend = Some(crate::SessionBackend::ExternalAcp(
            crate::ExternalAcpSession {
                agent_name: "agent".into(),
                protocol_version: 1,
                upstream_session_id: "upstream".into(),
            },
        ));
        write(
            &path,
            header,
            &[message_entry(Role::User, "not native history")],
        );
        let original = std::fs::read(&path).unwrap();

        for result in [
            replay(&path),
            replay_file(&path, std::fs::File::open(&path).unwrap()),
        ] {
            assert!(matches!(result, Err(SessionError::Io { path: p, source })
                if p == path && source.kind() == std::io::ErrorKind::Unsupported
                    && source.to_string().contains("external session")));
        }
        assert!(SessionWriter::open_native_replay(&path).unwrap().is_none());
        assert_eq!(std::fs::read(&path).unwrap(), original);
    }

    /// A tool result that only mentions a swarm marker on a later line
    /// is ordinary output, so replay cuts it like any other oversized
    /// result instead of keeping it whole as a swarm aggregate.
    #[test]
    fn replay_caps_a_result_that_only_mentions_a_swarm_marker() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("a.jsonl");
        let output = format!(
            "src/a.jsonl:1:\n<swarm description=\"d\" item=\"a\">\n{}",
            "x".repeat(kage_core::MAX_TOOL_RESULT_BYTES + 1)
        );
        write(
            &path,
            fresh_header(),
            &[SessionEntry::Message(MessageEntry {
                id: EntryId::new(),
                ts: Utc::now(),
                message: Arc::new(Message::new(
                    Role::ToolResult,
                    vec![Content::ToolResultBlock {
                        call_id: ToolCallId::new("c1"),
                        output: output.clone(),
                        is_error: false,
                    }],
                    None,
                )),
                usage: None,
            })],
        );

        let history = replay(&path).unwrap().history;
        let Content::ToolResultBlock {
            output: replayed, ..
        } = &history[0].content[0]
        else {
            panic!("expected a tool result, got {:?}", history[0].content[0]);
        };
        assert!(
            replayed.len() <= kage_core::MAX_TOOL_RESULT_BYTES,
            "replayed length {}",
            replayed.len()
        );
        assert!(
            replayed.starts_with("src/a.jsonl:1:"),
            "the head is kept, the filler is cut"
        );
    }

    /// A forged swarm marker does not exempt an oversized result from
    /// the replay cap.
    #[test]
    fn replay_caps_a_forged_swarm_marker() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("forged-swarm.jsonl");
        let output = format!(
            "completed: 1, failed: 0, cancelled: 0\n<swarm description=\"d\" item=\"a\">\n{}",
            "x".repeat(kage_core::MAX_TOOL_RESULT_BYTES + 1)
        );
        write(
            &path,
            fresh_header(),
            &[SessionEntry::Message(MessageEntry {
                id: EntryId::new(),
                ts: Utc::now(),
                message: Arc::new(Message::new(
                    Role::ToolResult,
                    vec![Content::ToolResultBlock {
                        call_id: ToolCallId::new("c1"),
                        output,
                        is_error: false,
                    }],
                    None,
                )),
                usage: None,
            })],
        );

        let history = replay(&path).unwrap().history;
        let Content::ToolResultBlock {
            output: replayed, ..
        } = &history[0].content[0]
        else {
            panic!("expected a tool result, got {:?}", history[0].content[0]);
        };
        assert!(
            replayed.len() <= kage_core::MAX_TOOL_RESULT_BYTES,
            "replayed length {}",
            replayed.len()
        );
        assert!(replayed.contains("bytes of output omitted"));
    }

    #[test]
    fn replay_reconstructs_basic_history() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("a.jsonl");
        write(
            &path,
            fresh_header(),
            &[
                message_entry(Role::User, "hello"),
                message_entry(Role::Assistant, "hi there"),
                message_entry(Role::User, "what is 2+2"),
                SessionEntry::Message(MessageEntry {
                    id: EntryId::new(),
                    ts: Utc::now(),
                    message: Arc::new(Message::new(
                        Role::ToolResult,
                        vec![Content::ToolResultBlock {
                            call_id: ToolCallId::new("c1"),
                            output: "4".into(),
                            is_error: false,
                        }],
                        None,
                    )),
                    usage: None,
                }),
                message_entry(Role::Assistant, "4"),
            ],
        );

        let result = replay(&path).unwrap();
        assert_eq!(result.history.len(), 5);
        assert_eq!(result.history[0].role, Role::User);
        assert_eq!(result.history[1].role, Role::Assistant);
        assert_eq!(result.history[3].role, Role::ToolResult);
        assert_eq!(
            result.model, "anthropic/claude",
            "an older id reads with a slash"
        );
    }

    #[test]
    fn replay_applies_compaction() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("a.jsonl");
        write(
            &path,
            fresh_header(),
            &[
                message_entry(Role::User, "old 1"),
                message_entry(Role::Assistant, "old 2"),
                message_entry(Role::User, "old 3"),
                message_entry(Role::Assistant, "old 4"),
                message_entry(Role::User, "kept 1"),
                message_entry(Role::Assistant, "kept 2"),
                SessionEntry::Compaction(Compaction {
                    id: EntryId::new(),
                    ts: Utc::now(),
                    kept: 2,
                    summarized: 4,
                    summary: "[summary of 4 earlier turns]\nthey did stuff".into(),
                    before: Some(160_000),
                }),
                message_entry(Role::User, "post-compact"),
            ],
        );

        let result = replay(&path).unwrap();
        // 1 synthetic + 2 kept + 1 post-compact
        assert_eq!(result.history.len(), 4);
        assert_eq!(result.history[0].role, Role::User);
        match &result.history[0].content[0] {
            Content::Text { text } => {
                assert_eq!(text, "[summary of 4 earlier turns]\nthey did stuff");
            }
            other => panic!("expected text, got {other:?}"),
        }
        // Second-to-last kept message comes from the original "kept 1".
        match &result.history[1].content[0] {
            Content::Text { text } => assert_eq!(text, "kept 1"),
            other => panic!("expected text, got {other:?}"),
        }
    }

    /// The timeline keeps the turns a compaction summarized, and the
    /// card sits where the compaction ran: after the kept turns, which
    /// existed when it ran, so a resumed transcript matches the live
    /// one. The card carries the counts and the before tokens.
    #[test]
    fn timeline_keeps_summarized_turns_and_the_card_where_it_ran() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("a.jsonl");
        write(
            &path,
            fresh_header(),
            &[
                message_entry(Role::User, "old 1"),
                message_entry(Role::Assistant, "old 2"),
                message_entry(Role::User, "old 3"),
                message_entry(Role::Assistant, "old 4"),
                message_entry(Role::User, "kept 1"),
                message_entry(Role::Assistant, "kept 2"),
                SessionEntry::Compaction(Compaction {
                    id: EntryId::new(),
                    ts: Utc::now(),
                    kept: 2,
                    summarized: 4,
                    summary: "summary".into(),
                    before: Some(160_000),
                }),
                message_entry(Role::User, "post-compact"),
            ],
        );

        let timeline = replay(&path).unwrap().timeline;
        let texts: Vec<String> = timeline
            .iter()
            .map(|item| match item {
                TimelineItem::Message(m) => match &m.content[0] {
                    Content::Text { text } => text.clone(),
                    other => panic!("expected text, got {other:?}"),
                },
                TimelineItem::Compaction(_) => "<card>".to_owned(),
                TimelineItem::TurnField { .. } => panic!("expected no field"),
            })
            .collect();
        assert_eq!(
            texts,
            [
                "old 1",
                "old 2",
                "old 3",
                "old 4",
                "kept 1",
                "kept 2",
                "<card>",
                "post-compact"
            ],
            "nothing a compaction summarized may leave the user's view"
        );
        match &timeline[6] {
            TimelineItem::Compaction(card) => {
                assert_eq!(card.summarized, 4);
                assert_eq!(card.kept, 2);
                assert_eq!(card.before, Some(160_000));
                assert_eq!(card.summary, "summary");
            }
            other @ TimelineItem::Message(_) => panic!("expected the card, got {other:?}"),
            TimelineItem::TurnField { .. } => panic!("expected no field"),
        }
    }

    /// A keep window that spans the whole history (a manual compaction
    /// on a short session) must not pull the card to the very top, and
    /// a second compaction's card follows the first in run order.
    #[test]
    fn timeline_keeps_each_card_at_its_own_point() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("a.jsonl");
        let compaction = |summarized: usize, kept: usize| {
            SessionEntry::Compaction(Compaction {
                id: EntryId::new(),
                ts: Utc::now(),
                kept,
                summarized,
                summary: "summary".into(),
                before: None,
            })
        };
        write(
            &path,
            fresh_header(),
            &[
                message_entry(Role::User, "one"),
                message_entry(Role::Assistant, "two"),
                compaction(2, 2),
                message_entry(Role::User, "three"),
                message_entry(Role::Assistant, "four"),
                compaction(3, 2),
                message_entry(Role::User, "five"),
            ],
        );

        let timeline = replay(&path).unwrap().timeline;
        let texts: Vec<String> = timeline
            .iter()
            .map(|item| match item {
                TimelineItem::Message(m) => match &m.content[0] {
                    Content::Text { text } => text.clone(),
                    other => panic!("expected text, got {other:?}"),
                },
                TimelineItem::Compaction(_) => "<card>".to_owned(),
                TimelineItem::TurnField { .. } => panic!("expected no field"),
            })
            .collect();
        assert_eq!(
            texts,
            ["one", "two", "<card>", "three", "four", "<card>", "five"],
            "cards land in the order the compactions ran"
        );
    }

    /// The card's `after` is the fill of the first turn recorded with
    /// usage after the compaction, the same pairing the live bridge
    /// performs.
    #[test]
    fn timeline_fills_the_card_after_from_the_next_usage() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("a.jsonl");
        let used = |input: u64| {
            SessionEntry::Message(MessageEntry {
                id: EntryId::new(),
                ts: Utc::now(),
                message: Arc::new(Message::new(
                    Role::Assistant,
                    vec![Content::Text {
                        text: "reply".into(),
                    }],
                    None,
                )),
                usage: Some(kage_core::TokenUsage {
                    input,
                    output: 100,
                    ..kage_core::TokenUsage::default()
                }),
            })
        };
        write(
            &path,
            fresh_header(),
            &[
                message_entry(Role::User, "old"),
                used(1_000),
                message_entry(Role::User, "kept"),
                SessionEntry::Compaction(Compaction {
                    id: EntryId::new(),
                    ts: Utc::now(),
                    kept: 1,
                    summarized: 2,
                    summary: "summary".into(),
                    before: Some(9_000),
                }),
                message_entry(Role::User, "post-compact"),
                used(42_000),
            ],
        );

        let timeline = replay(&path).unwrap().timeline;
        let card = timeline
            .iter()
            .find_map(|item| match item {
                TimelineItem::Compaction(card) => Some(card),
                TimelineItem::Message(_) | TimelineItem::TurnField { .. } => None,
            })
            .unwrap();
        assert_eq!(card.before, Some(9_000));
        assert_eq!(card.after, Some(42_100), "the first usage after the card");
    }

    /// A compaction whose next turn never recorded usage keeps its
    /// `after` unset rather than guessing.
    #[test]
    fn timeline_leaves_the_card_after_unset_without_usage() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("a.jsonl");
        write(
            &path,
            fresh_header(),
            &[
                message_entry(Role::User, "old"),
                message_entry(Role::Assistant, "reply"),
                SessionEntry::Compaction(Compaction {
                    id: EntryId::new(),
                    ts: Utc::now(),
                    kept: 1,
                    summarized: 1,
                    summary: "summary".into(),
                    before: None,
                }),
                message_entry(Role::User, "post-compact"),
            ],
        );

        let timeline = replay(&path).unwrap().timeline;
        match timeline.iter().find_map(|item| match item {
            TimelineItem::Compaction(card) => Some(card),
            TimelineItem::Message(_) | TimelineItem::TurnField { .. } => None,
        }) {
            Some(card) => {
                assert_eq!(card.before, None);
                assert_eq!(card.after, None);
            }
            None => panic!("the compaction card is missing"),
        }
    }

    #[test]
    fn replay_drops_results_a_compaction_cut_from_their_calls() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("a.jsonl");
        let result = SessionEntry::Message(MessageEntry {
            id: EntryId::new(),
            ts: Utc::now(),
            message: Arc::new(Message::new(
                Role::ToolResult,
                vec![Content::ToolResultBlock {
                    call_id: ToolCallId::new("c1"),
                    output: "done".into(),
                    is_error: false,
                }],
                None,
            )),
            usage: None,
        });
        write(
            &path,
            fresh_header(),
            &[
                message_entry(Role::User, "old"),
                message_entry(Role::Assistant, "call"),
                result,
                message_entry(Role::Assistant, "kept"),
                SessionEntry::Compaction(Compaction {
                    id: EntryId::new(),
                    ts: Utc::now(),
                    kept: 2,
                    summarized: 2,
                    summary: "summary".into(),
                    before: None,
                }),
            ],
        );

        let roles: Vec<Role> = replay(&path)
            .unwrap()
            .history
            .iter()
            .map(|m| m.role)
            .collect();
        assert_eq!(roles, [Role::User, Role::Assistant]);
    }

    #[test]
    fn replay_keeps_the_agents_a_compaction_summarized() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("a.jsonl");
        let entry = |role, content| {
            SessionEntry::Message(MessageEntry {
                id: EntryId::new(),
                ts: Utc::now(),
                message: Arc::new(Message::new(role, vec![content], None)),
                usage: None,
            })
        };
        write(
            &path,
            fresh_header(),
            &[
                message_entry(Role::User, "look around"),
                entry(
                    Role::Assistant,
                    Content::ToolCall {
                        id: ToolCallId::new("a1"),
                        name: "agent".into(),
                        input: serde_json::json!({"description": "explore"}),
                    },
                ),
                entry(
                    Role::ToolResult,
                    Content::ToolResultBlock {
                        call_id: ToolCallId::new("a1"),
                        output: "<agent session=\"x\">found it</agent>".into(),
                        is_error: false,
                    },
                ),
                message_entry(Role::Assistant, "done"),
                message_entry(Role::User, "kept"),
                SessionEntry::Compaction(Compaction {
                    id: EntryId::new(),
                    ts: Utc::now(),
                    kept: 1,
                    summarized: 4,
                    summary: "summary".into(),
                    before: None,
                }),
            ],
        );

        let result = replay(&path).unwrap();
        assert_eq!(result.history.len(), 2, "the summary and the kept prompt");
        let roles: Vec<Role> = result.compacted_agents.iter().map(|m| m.role).collect();
        assert_eq!(
            roles,
            [Role::Assistant, Role::ToolResult],
            "the agent's call and result outlive the compaction"
        );
        assert_eq!(result.agent_messages().count(), 4);
    }

    #[test]
    fn replay_applies_model_change() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("a.jsonl");
        write(
            &path,
            fresh_header(),
            &[
                message_entry(Role::User, "go"),
                SessionEntry::ModelChange(ModelChange {
                    id: EntryId::new(),
                    ts: Utc::now(),
                    model: "openai:gpt-4o".into(),
                }),
                message_entry(Role::Assistant, "ok"),
            ],
        );
        let result = replay(&path).unwrap();
        assert_eq!(result.model, "openai/gpt-4o");
        assert_eq!(result.history.len(), 2);
    }

    #[test]
    fn replay_keeps_the_latest_title() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("a.jsonl");
        let title = |text: &str| {
            SessionEntry::Title(crate::entry::SessionTitle {
                id: EntryId::new(),
                ts: Utc::now(),
                title: text.into(),
            })
        };
        write(
            &path,
            fresh_header(),
            &[
                message_entry(Role::User, "go"),
                title("first"),
                title("second"),
            ],
        );
        assert_eq!(replay(&path).unwrap().title.as_deref(), Some("second"));
    }

    /// The file an in-place undo of everything but the first exchange
    /// produces, plus one new prompt on the new branch.
    fn branched(path: &std::path::Path) {
        let header = fresh_header();
        let kept = message_entry(Role::User, "kept");
        let reply = message_entry(Role::Assistant, "reply");
        let dropped = message_entry(Role::User, "dropped");
        let dropped_reply = message_entry(Role::Assistant, "dropped reply");
        let marker = SessionEntry::Branch(crate::entry::BranchEntry {
            id: EntryId::new(),
            ts: Utc::now(),
            at: reply.id(),
        });
        let redo = message_entry(Role::User, "redo");
        write(
            path,
            header,
            &[kept, reply, dropped, dropped_reply, marker, redo],
        );
    }

    #[test]
    fn replay_follows_the_active_branch() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("s.jsonl");
        branched(&path);
        let history = replay(&path).unwrap().history;
        let texts: Vec<&str> = history
            .iter()
            .map(|m| match &m.content[0] {
                Content::Text { text } => text.as_str(),
                other => panic!("expected text, got {other:?}"),
            })
            .collect();
        assert_eq!(texts, ["kept", "reply", "redo"]);
    }

    #[test]
    fn replay_takes_state_entries_from_the_active_chain_only() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("s.jsonl");
        let header = fresh_header();
        let kept = message_entry(Role::User, "kept");
        let title = SessionEntry::Title(crate::entry::SessionTitle {
            id: EntryId::new(),
            ts: Utc::now(),
            title: "abandoned".into(),
        });
        let change = SessionEntry::ModelChange(ModelChange {
            id: EntryId::new(),
            ts: Utc::now(),
            model: "openai:gpt-4o".into(),
        });
        // The marker rewinds to the header: the title and the model
        // change above it are abandoned, and the prompt below is the
        // only thing left on the active chain.
        let marker = SessionEntry::Branch(crate::entry::BranchEntry {
            id: EntryId::new(),
            ts: Utc::now(),
            at: header.id,
        });
        let redo = message_entry(Role::User, "redo");
        write(&path, header, &[kept, title, change, marker, redo]);

        let result = replay(&path).unwrap();
        assert_eq!(result.title, None, "the abandoned title is skipped");
        assert_eq!(
            result.model, "anthropic/claude",
            "the abandoned model change is skipped"
        );
        assert_eq!(result.history.len(), 1);
    }

    #[test]
    fn replay_reads_a_version_one_file() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("old.jsonl");
        let mut header = fresh_header();
        header.version = 1;
        write(&path, header, &[message_entry(Role::User, "hello")]);
        assert_eq!(replay(&path).unwrap().history.len(), 1);
    }

    #[test]
    fn replay_reports_a_terminated_corrupt_tail() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("torn.jsonl");
        write(&path, fresh_header(), &[message_entry(Role::User, "hello")]);
        // A corrupt last line that ends in `\n` is not a torn write:
        // replay must fail instead of returning a shortened history.
        let mut raw = std::fs::read(&path).unwrap();
        raw.extend_from_slice(b"{\"corrupt\": true}\n");
        std::fs::write(&path, raw).unwrap();
        match replay(&path) {
            Err(SessionError::Decode { line: 3, .. }) => {}
            other => panic!("expected a decode error at line 3, got {other:?}"),
        }
    }

    #[test]
    fn replay_rejects_unsupported_format_version() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("a.jsonl");
        let header = Header {
            version: FORMAT_VERSION + 1,
            ..fresh_header()
        };
        let header_line = serde_json::to_string(&SessionEntry::Header(header)).unwrap();
        std::fs::write(&path, format!("{header_line}\n")).unwrap();
        match replay(&path) {
            Err(SessionError::UnsupportedVersion { found, .. }) => {
                assert_eq!(found, FORMAT_VERSION + 1);
            }
            other => panic!("expected UnsupportedVersion, got {other:?}"),
        }
    }

    /// The structural failures used to surface as laundered serde
    /// messages (`missing field 'type' ...`); they must name the real
    /// problem instead.
    #[test]
    fn structural_failures_name_the_real_problem() {
        let dir = tempdir().unwrap();

        let empty = dir.path().join("empty.jsonl");
        std::fs::write(&empty, b"").unwrap();
        let err = replay(&empty).unwrap_err();
        assert!(matches!(err, SessionError::Empty { .. }), "{err:?}");
        assert_eq!(
            err.to_string(),
            format!("session {} is empty", empty.display())
        );

        let headerless = dir.path().join("headerless.jsonl");
        // A decodable entry first: a bad *trailing* line is treated as
        // a torn write by the reader, so it must decode to be refused
        // as headerless.
        let entry = serde_json::to_string(&message_entry(Role::User, "hi")).unwrap();
        std::fs::write(&headerless, format!("{entry}\n")).unwrap();
        let err = replay(&headerless).unwrap_err();
        assert!(matches!(err, SessionError::MissingHeader { .. }), "{err:?}");
        assert!(err.to_string().contains("first entry is not a header"));

        let path = dir.path().join("two-headers.jsonl");
        write(
            &path,
            fresh_header(),
            &[
                SessionEntry::Header(fresh_header()),
                message_entry(Role::User, "hi"),
            ],
        );
        let err = replay(&path).unwrap_err();
        assert!(matches!(err, SessionError::SecondHeader { .. }), "{err:?}");
        assert!(err.to_string().contains("second header in file"));
    }

    #[test]
    fn replay_reads_the_latest_swarm_mode_entry() {
        let dir = tempdir().unwrap();
        let custom = |on: bool| {
            SessionEntry::Custom(Custom {
                id: EntryId::new(),
                ts: Utc::now(),
                kind: crate::list::SWARM_MODE_ENTRY_KIND.to_owned(),
                data: serde_json::json!({ "on": on }),
            })
        };
        let path = dir.path().join("off.jsonl");
        write(
            &path,
            fresh_header(),
            &[
                message_entry(Role::User, "hello"),
                custom(true),
                message_entry(Role::Assistant, "hi"),
                custom(false),
            ],
        );
        assert_eq!(replay(&path).unwrap().swarm_mode, Some(false));

        let path = dir.path().join("on.jsonl");
        write(
            &path,
            fresh_header(),
            &[message_entry(Role::User, "hello"), custom(true)],
        );
        assert_eq!(replay(&path).unwrap().swarm_mode, Some(true));

        let path = dir.path().join("never.jsonl");
        write(&path, fresh_header(), &[message_entry(Role::User, "hello")]);
        assert_eq!(replay(&path).unwrap().swarm_mode, None);
    }

    #[test]
    fn replay_reads_the_latest_plan_mode_entry() {
        let dir = tempdir().unwrap();
        let custom = |kind: &str, on: bool| {
            SessionEntry::Custom(Custom {
                id: EntryId::new(),
                ts: Utc::now(),
                kind: kind.to_owned(),
                data: serde_json::json!({ "on": on }),
            })
        };
        let path = dir.path().join("plan.jsonl");
        write(
            &path,
            fresh_header(),
            &[
                custom(crate::list::PLAN_MODE_ENTRY_KIND, true),
                custom(crate::list::SWARM_MODE_ENTRY_KIND, false),
            ],
        );
        let replayed = replay(&path).unwrap();
        assert_eq!(replayed.plan_mode, Some(true));
        assert_eq!(replayed.swarm_mode, Some(false));
    }

    #[test]
    fn find_by_prefix_resolves_unique_match() {
        let dir = tempdir().unwrap();
        let path_a = dir.path().join("01AAAAAAAAAAAAAAAAAAAAAAAA.jsonl");
        let path_b = dir.path().join("01BBBBBBBBBBBBBBBBBBBBBBBB.jsonl");
        let mut header_a = fresh_header();
        let mut header_b = fresh_header();
        header_a.session =
            SessionId(ulid::Ulid::from_string("01AAAAAAAAAAAAAAAAAAAAAAAA").unwrap());
        header_b.session =
            SessionId(ulid::Ulid::from_string("01BBBBBBBBBBBBBBBBBBBBBBBB").unwrap());
        write(&path_a, header_a, &[]);
        write(&path_b, header_b, &[]);

        let found = find_by_prefix(dir.path(), "01A").unwrap().unwrap();
        assert_eq!(found, path_a);
    }

    #[test]
    fn find_by_prefix_rejects_an_empty_prefix() {
        let dir = tempdir().unwrap();
        write(
            &dir.path().join("01AAAAAAAAAAAAAAAAAAAAAAAA.jsonl"),
            fresh_header(),
            &[],
        );
        let err = find_by_prefix(dir.path(), "").unwrap_err();
        assert!(matches!(err, SessionError::Io { .. }));
        assert!(err.to_string().contains("empty"));
    }

    #[test]
    fn find_by_prefix_errors_on_ambiguity() {
        let dir = tempdir().unwrap();
        let path_a = dir.path().join("01AAAAAAAAAAAAAAAAAAAAAAAA.jsonl");
        let path_b = dir.path().join("01ABBBBBBBBBBBBBBBBBBBBBBB.jsonl");
        let mut header_a = fresh_header();
        let mut header_b = fresh_header();
        header_a.session =
            SessionId(ulid::Ulid::from_string("01AAAAAAAAAAAAAAAAAAAAAAAA").unwrap());
        header_b.session =
            SessionId(ulid::Ulid::from_string("01ABBBBBBBBBBBBBBBBBBBBBBB").unwrap());
        write(&path_a, header_a, &[]);
        write(&path_b, header_b, &[]);

        let err = find_by_prefix(dir.path(), "01A").unwrap_err();
        assert!(matches!(err, SessionError::Io { .. }));
    }

    #[test]
    fn find_last_returns_newest() {
        let dir = tempdir().unwrap();
        write(&dir.path().join("a.jsonl"), fresh_header(), &[]);
        std::thread::sleep(std::time::Duration::from_millis(5));
        let path_b = dir.path().join("b.jsonl");
        write(&path_b, fresh_header(), &[]);

        let last = find_last(dir.path(), Path::new("/work")).unwrap().unwrap();
        assert_eq!(last, path_b);
    }

    #[test]
    fn a_header_past_the_cap_is_not_a_candidate() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("huge.jsonl");
        let mut header = fresh_header();
        header.system_prompt = "x".repeat(usize::try_from(crate::MAX_ENTRY_BYTES).unwrap());
        let raw = format!(
            "{}\n",
            serde_json::to_string(&SessionEntry::Header(header)).unwrap()
        );
        std::fs::write(&path, raw).unwrap();

        assert_eq!(user_session_header(&path, Path::new("/work")), None);
    }

    #[test]
    fn find_last_skips_external_sessions() {
        let dir = tempdir().unwrap();
        let mut native = fresh_header();
        native.cwd = dir.path().to_path_buf();
        let path = dir.path().join("native.jsonl");
        write(&path, native.clone(), &[]);
        let mut external = native;
        external.ts += chrono::Duration::seconds(1);
        external.backend = Some(crate::SessionBackend::ExternalAcp(
            crate::ExternalAcpSession {
                agent_name: "fake".into(),
                protocol_version: 1,
                upstream_session_id: "up".into(),
            },
        ));
        write(&dir.path().join("external.jsonl"), external, &[]);
        assert_eq!(find_last(dir.path(), dir.path()).unwrap(), Some(path));
    }

    #[test]
    fn find_last_keeps_to_the_working_directory() {
        let dir = tempdir().unwrap();
        let here = dir.path().join("a.jsonl");
        write(&here, fresh_header(), &[]);
        std::thread::sleep(std::time::Duration::from_millis(5));
        let mut elsewhere = fresh_header();
        elsewhere.cwd = PathBuf::from("/other");
        write(&dir.path().join("b.jsonl"), elsewhere, &[]);

        assert_eq!(
            find_last(dir.path(), Path::new("/work")).unwrap(),
            Some(here)
        );
        assert_eq!(find_last(dir.path(), Path::new("/nowhere")).unwrap(), None);
    }

    #[test]
    fn find_last_skips_agent_sessions() {
        let dir = tempdir().unwrap();
        let main = dir.path().join("a.jsonl");
        let parent = SessionId::new();
        let mut agent = fresh_header();
        agent.parent_session = Some(parent);
        write(&main, fresh_header(), &[]);
        std::thread::sleep(std::time::Duration::from_millis(5));
        let marker = SessionEntry::Custom(crate::entry::Custom {
            id: EntryId::new(),
            ts: Utc::now(),
            kind: crate::list::AGENT_ENTRY_KIND.into(),
            data: serde_json::json!({ "parent": parent.to_string(), "agent": "explore" }),
        });
        write(&dir.path().join("b.jsonl"), agent, &[marker]);

        assert_eq!(
            find_last(dir.path(), Path::new("/work")).unwrap().unwrap(),
            main
        );
    }

    #[test]
    fn find_last_skips_a_fork_shaped_late_marker() {
        let dir = tempdir().unwrap();
        let main = dir.path().join("a.jsonl");
        let parent = SessionId::new();
        let mut agent = fresh_header();
        agent.parent_session = Some(parent);
        write(&main, fresh_header(), &[]);
        std::thread::sleep(std::time::Duration::from_millis(5));
        let marker = SessionEntry::Custom(crate::entry::Custom {
            id: EntryId::new(),
            ts: Utc::now(),
            kind: crate::list::AGENT_ENTRY_KIND.into(),
            data: serde_json::json!({ "parent": parent.to_string(), "agent": "explore" }),
        });
        // The shape a forked child is written in: the copied history
        // first, then the marker appended after.
        let forked = dir.path().join("b.jsonl");
        write(
            &forked,
            agent,
            &[
                message_entry(Role::User, "copied ask"),
                message_entry(Role::Assistant, "copied reply"),
                marker,
            ],
        );

        assert!(crate::list::is_agent_session(&forked));
        assert_eq!(
            find_last(dir.path(), Path::new("/work")).unwrap().unwrap(),
            main,
            "the forked child is not the last user session"
        );
    }

    #[test]
    fn find_last_ranks_by_header_timestamp_not_stem() {
        let dir = tempdir().unwrap();
        let mut older = fresh_header();
        older.ts = Utc::now() - chrono::Duration::hours(1);
        let older_path = dir.path().join("z.jsonl");
        write(&older_path, older, &[]);
        let newer_path = dir.path().join("a.jsonl");
        write(&newer_path, fresh_header(), &[]);

        let last = find_last(dir.path(), Path::new("/work")).unwrap().unwrap();
        assert_eq!(
            last, newer_path,
            "a high-sorting stem with an older header must lose"
        );
    }

    #[test]
    fn jsonl_candidates_match_the_extension_without_case() {
        let dir = tempdir().unwrap();
        write(&dir.path().join("a.jsonl"), fresh_header(), &[]);
        write(&dir.path().join("UPPER.JSONL"), fresh_header(), &[]);
        std::fs::write(dir.path().join("notes.txt"), b"nope").unwrap();

        let mut found: Vec<String> = jsonl_candidates(dir.path())
            .unwrap()
            .iter()
            .map(|path| path.file_name().unwrap().to_string_lossy().into_owned())
            .collect();
        found.sort();
        assert_eq!(found, ["UPPER.JSONL", "a.jsonl"]);
    }

    #[test]
    fn find_last_sees_an_uppercase_extension() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("ONLY.JSONL");
        write(&path, fresh_header(), &[]);

        assert_eq!(
            find_last(dir.path(), Path::new("/work")).unwrap().unwrap(),
            path
        );
    }

    // APFS and NTFS reject non-UTF-8 names, so the fixture only
    // exists on Linux.
    #[cfg(target_os = "linux")]
    #[test]
    fn find_last_and_prefix_scan_carry_a_non_utf8_stem() {
        use std::ffi::OsStr;
        use std::os::unix::ffi::OsStrExt as _;

        let dir = tempdir().unwrap();
        let path = dir.path().join(OsStr::from_bytes(b"bad\xff.jsonl"));
        write(&path, fresh_header(), &[]);

        assert_eq!(
            find_last(dir.path(), Path::new("/work")).unwrap().unwrap(),
            path,
            "a non-UTF8 stem stays a find_last candidate"
        );
        let stems: Vec<String> = session_files(dir.path())
            .unwrap()
            .into_iter()
            .map(|(stem, _)| stem)
            .collect();
        assert_eq!(stems, ["bad\u{fffd}"], "stems are kept lossy");
    }
}
