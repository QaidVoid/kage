//! The engine half of what packages do to sessions.
//!
//! A package's effects reach the engine through [`EngineSessions`]. They
//! run on the engine thread through the paths the user's own commands
//! take, so a fork or switch passes the same guards and is recorded and
//! announced the same way.

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use chrono::{DateTime, Utc};

use kage_plugin::session_effects::{
    SessionAction, SessionPerformer, to_message, to_pending_op, validate,
};
use kage_plugin::sessions::PendingSessionOp;
use kage_session::SessionTree;
use kage_session::entry::SessionEntry;
use kage_session::package::{
    FieldChange, PackageValue, PackageValues, package_values, run_stopped_entry, turn_fields,
};

use super::sessions::{fork_session, short_id};
use super::{Commander, Dispatcher, Input, SessionId};
use kage_core::environment::Environment;
use kage_core::protocol::{
    Command, CommandKind, Delivery, HostEvent, RunOutcome, RunStopped, TurnEnd, TurnField,
};
use kage_core::sync::lock;
use kage_core::{Content, LoopError, Message, MessageId, Role};

/// How long a package waits for the engine. A fork of a long session
/// writes a whole record first.
const REPLY_BUDGET: Duration = Duration::from_secs(20);

/// The most a package may keep with one session, in bytes. Each change is
/// written to the session's file.
const KEPT_BYTES: usize = 64 * 1024;

/// What packages set on the turns of a session and keep with it. A turn
/// is known by the prompt that started it, and its fields are saved under
/// its last message, which only its end tells.
#[derive(Default)]
pub(super) struct PackageState {
    /// The prompt of the run in flight, or of the last one.
    pub(super) prompt: Option<MessageId>,
    /// Fields set during the run in flight, until it ends.
    fields: Vec<TurnField>,
    /// The turns that ended since the session opened, and the one before
    /// once a package sets a field on it.
    ended: Vec<Turn>,
    /// The values packages keep with the session, read from its file the
    /// first time one is asked for.
    kept: Option<PackageValues>,
}

/// A turn that ended.
struct Turn {
    /// The prompt that started it, if it is known.
    prompt: Option<MessageId>,
    /// Its last message.
    last: MessageId,
    /// When it ended.
    at: DateTime<Utc>,
    /// What packages tell about it.
    fields: Vec<TurnField>,
}

impl PackageState {
    /// The turn that a run of `took` left at the end of `history`, or
    /// `None` when it added no message to it.
    pub(super) fn end_of(&self, history: &[Arc<Message>], took: Duration) -> Option<TurnEnd> {
        let id = history.last()?.id;
        let known = self.ended.last().is_some_and(|turn| turn.last == id);
        (self.prompt.is_some() && !known).then(|| TurnEnd {
            id,
            at: Utc::now(),
            took_ms: u64::try_from(took.as_millis()).unwrap_or(u64::MAX),
        })
    }
}

/// What the file of `session` holds, or `None` before it has one.
fn recorded_tree(session: &super::Session) -> Result<Option<SessionTree>, String> {
    let recorded = session.path.as_ref().filter(|path| path.exists());
    recorded
        .map(|path| SessionTree::read(path).map_err(|err| err.to_string()))
        .transpose()
}

/// Performs session effects on the engine a commander reaches. Never
/// call it from the engine thread, which would wait for itself.
pub(crate) struct EngineSessions(pub(crate) Commander);

impl SessionPerformer for EngineSessions {
    fn perform(&self, session: SessionId, action: &SessionAction) -> Result<String, String> {
        let (reply, answer) = crossbeam_channel::bounded(1);
        let input = Input::SessionEffect {
            session,
            action: action.clone(),
            reply,
        };
        let stopped = || format!("{}: the engine stopped", action.kind());
        self.0.0.send(input).map_err(|_| stopped())?;
        answer.recv_timeout(REPLY_BUDGET).map_err(|_| stopped())?
    }

    fn environment(&self, session: SessionId) -> Environment {
        let (reply, answer) = crossbeam_channel::bounded(1);
        let _ = self.0.0.send(Input::SessionEnvironment { session, reply });
        answer.recv_timeout(REPLY_BUDGET).unwrap_or_default()
    }
}

impl Dispatcher {
    /// Perform one package effect on session `id`.
    pub(super) fn session_effect(
        &mut self,
        id: SessionId,
        action: &SessionAction,
    ) -> Result<String, String> {
        validate(action)?;
        if !self.sessions.contains_key(&id) {
            return Err(format!("{}: the session is closed", action.kind()));
        }
        match action {
            SessionAction::Fork { at } => self.perform_session_fork(id, at, false),
            SessionAction::ForkTo { at } => self.perform_session_fork(id, at, true),
            SessionAction::Switch { target } => self.perform_session_switch(id, target),
            SessionAction::Compact => {
                self.command(Command::to(id, CommandKind::Compact));
                Ok(String::new())
            }
            SessionAction::Send { text, trigger_turn } => {
                self.perform_session_send(id, action, text, *trigger_turn);
                Ok(String::new())
            }
            SessionAction::Label { .. } | SessionAction::Append { .. } => {
                match to_pending_op(action)? {
                    Some(op) => self.perform_session_op(id, op),
                    None => Ok(String::new()),
                }
            }
            SessionAction::TurnField { prompt, field } => {
                self.set_turn_field(id, *prompt, field.clone())?;
                Ok(String::new())
            }
            SessionAction::Keep {
                package,
                name,
                value,
            } => {
                self.keep(
                    id,
                    &PackageValue {
                        package: package.clone(),
                        name: name.clone(),
                        value: value.clone(),
                    },
                )?;
                Ok(String::new())
            }
            SessionAction::ReadKept { package } => {
                let kept = self.kept(id)?.get(package);
                serde_json::to_string(kept.unwrap_or(&BTreeMap::new()))
                    .map_err(|err| format!("read_session_store: {err}"))
            }
            SessionAction::ReadSessions | SessionAction::ReadEntries | SessionAction::ReadUsage => {
                self.read_session_action(id, action)
            }
        }
    }

    /// Fork `id`'s record through the interactive guard path. With
    /// `reseat` the live session moves onto the child, which is what
    /// makes `fork_to` differ from a plain fork.
    fn perform_session_fork(
        &mut self,
        id: SessionId,
        at: &str,
        reseat: bool,
    ) -> Result<String, String> {
        if self.refuse_for_agent(id, "fork") {
            return Err("fork: not available in an agent session".to_owned());
        }
        if !self.sessions.contains_key(&id) {
            return Err("no live session is attached".to_owned());
        }
        let src = self.recorded_file(id, "forked")?;
        let at = (!at.is_empty()).then(|| at.to_owned());
        let point = match self.vetted_fork_point(id, &src, at.as_deref()) {
            Ok(point) => point,
            Err(text) => {
                self.error(id, text.clone());
                return Err(text);
            }
        };
        match fork_session(&src, point.as_deref()) {
            Ok((dst, child)) => {
                if reseat {
                    // The child is already written, so a refused reseat
                    // still reports Ok: the effect landed, the view did
                    // not follow it.
                    let _ = self.load_session(id, &dst);
                } else {
                    self.info(id, format!("Forked into session {}", short_id(child)));
                }
                Ok(String::new())
            }
            Err(err) => Err(format!("Could not fork: {err}")),
        }
    }

    /// Switch the live session onto `target` through the interactive
    /// guard path. Switching to the session's own record is a no-op and
    /// skips the veto, like the interactive command.
    fn perform_session_switch(&mut self, id: SessionId, target: &str) -> Result<String, String> {
        let path = PathBuf::from(target);
        if self
            .sessions
            .get(&id)
            .is_some_and(|s| s.path == Some(path.clone()))
        {
            return Ok(String::new());
        }
        match self.load_session(id, &path) {
            Ok(()) => Ok(String::new()),
            Err(reason) => Err(reason),
        }
    }

    /// Record a package's label or custom entry, now or after the run
    /// that holds the recorder.
    fn perform_session_op(
        &mut self,
        id: SessionId,
        op: PendingSessionOp,
    ) -> Result<String, String> {
        let Some(live) = self.sessions.get_mut(&id) else {
            return Err("no live session is attached".to_owned());
        };
        let sink = live
            .plugins
            .as_ref()
            .map_or_else(kage_plugin::default_host_log, |plugins| plugins.sink());
        let anchor = match &op {
            PendingSessionOp::SetLabel { anchor, .. } => Some(anchor.clone()),
            PendingSessionOp::AppendCustom { .. } => None,
        };
        let Some(entry) = super::recorder::plugin_op_entry(op, &sink) else {
            let anchor = anchor.expect("plugin_op_entry drops only a label");
            return Err(format!("set_label: invalid entry id '{anchor}', dropping"));
        };
        self.record_entry(id, entry)?;
        Ok(String::new())
    }

    /// Write `entry` to the file of session `id`, now or after the run
    /// that holds the recorder.
    fn record_entry(&mut self, id: SessionId, entry: SessionEntry) -> Result<(), String> {
        let Some(live) = self.sessions.get_mut(&id) else {
            return Err("no live session is attached".to_owned());
        };
        if let Some(recorder) = live.idle.as_mut().and_then(|idle| idle.recorder.as_mut()) {
            let written = recorder.append(&entry);
            let failed = written.as_ref().err().map(ToString::to_string);
            super::report_write(&self.bus, id, written);
            if let Some(err) = failed {
                return Err(format!("session write failed: {err}"));
            }
        } else {
            live.pending_entries.push(entry);
        }
        Ok(())
    }

    /// Keep what ended the run of `id` with its session, unless the model
    /// was done.
    pub(super) fn record_stop(&mut self, id: SessionId, outcome: &RunOutcome) {
        let error = match outcome {
            RunOutcome::Completed => return,
            RunOutcome::Cancelled => LoopError::Cancelled,
            RunOutcome::Failed { error } => error.clone(),
        };
        let at = chrono::Utc::now();
        let entry = run_stopped_entry(&RunStopped { error, at });
        let _ = self.record_entry(id, entry);
    }

    /// Set `field` on the turn `prompt` started, or on the latest turn. One
    /// of the run in flight waits for its end, which names the turn.
    fn set_turn_field(
        &mut self,
        id: SessionId,
        prompt: Option<MessageId>,
        field: TurnField,
    ) -> Result<(), String> {
        let live = self.sessions.get_mut(&id).ok_or("the session is closed")?;
        if live.idle.is_none() && (prompt.is_none() || prompt == live.packages.prompt) {
            field.put(&mut live.packages.fields);
            return Ok(());
        }
        if prompt.is_none() && live.packages.ended.is_empty() {
            let history = live.idle.iter().flat_map(|idle| idle.cx.history.iter());
            let last = history.rev().find(|message| message.role != Role::User);
            let last = last.map(|message| (message.id, message.ts));
            if let Some((last, at)) = last {
                let fields = match recorded_tree(live)? {
                    Some(tree) => turn_fields(&tree, last),
                    None => Vec::new(),
                };
                live.packages.ended.push(Turn {
                    prompt: None,
                    last,
                    at,
                    fields,
                });
            }
        }
        let ended = live.packages.ended.iter();
        let at = ended
            .clone()
            .rposition(|turn| prompt.is_none() || turn.prompt == prompt)
            .ok_or("turn_field: the session has no such turn")?;
        self.change_turn_field(id, at, field)
    }

    /// Set `field` on the turn at `at` among the ones that ended, unless it
    /// says so already.
    fn change_turn_field(
        &mut self,
        id: SessionId,
        at: usize,
        field: TurnField,
    ) -> Result<(), String> {
        let live = self.sessions.get_mut(&id).ok_or("the session is closed")?;
        let turn = &mut live.packages.ended[at];
        let before = turn.fields.clone();
        field.clone().put(&mut turn.fields);
        if turn.fields == before {
            return Ok(());
        }
        let (turn, at) = (turn.last, turn.at);
        live.pending_entries.retain(|entry| {
            FieldChange::of(entry).is_none_or(|old| {
                old.turn != turn
                    || old.field.package != field.package
                    || old.field.name != field.name
            })
        });
        let change = FieldChange {
            turn,
            at,
            field: field.clone(),
        };
        let written = self.record_entry(id, change.entry());
        self.bus.publish(id, HostEvent::TurnField { turn, field });
        written
    }

    /// Put the fields set during the run that just ended on its turn,
    /// which made the turn `end`. A run that made none leaves them to the
    /// turn before.
    pub(super) fn settle_turn(&mut self, id: SessionId, end: Option<TurnEnd>) {
        let Some(live) = self.sessions.get_mut(&id) else {
            return;
        };
        let fields = std::mem::take(&mut live.packages.fields);
        if let Some(end) = end {
            live.packages.ended.push(Turn {
                prompt: live.packages.prompt,
                last: end.id,
                at: end.at,
                fields: Vec::new(),
            });
        }
        let Some(at) = live.packages.ended.len().checked_sub(1) else {
            return;
        };
        for field in fields {
            let _ = self.change_turn_field(id, at, field);
        }
    }

    /// The values packages keep with session `id`.
    fn kept(&mut self, id: SessionId) -> Result<&mut PackageValues, String> {
        let live = self.sessions.get_mut(&id).ok_or("the session is closed")?;
        if live.packages.kept.is_none() {
            let recorded = recorded_tree(live)?;
            live.packages.kept = Some(recorded.as_ref().map(package_values).unwrap_or_default());
        }
        Ok(live.packages.kept.as_mut().expect("read above"))
    }

    /// Make the change `value` to what its package keeps with session `id`.
    fn keep(&mut self, id: SessionId, value: &PackageValue) -> Result<(), String> {
        let kept = self.kept(id)?;
        let none = BTreeMap::new();
        let of_package = kept.get(&value.package).unwrap_or(&none);
        if of_package.get(&value.name) == value.value.as_ref() {
            return Ok(());
        }
        let others = of_package.iter().filter(|(name, _)| **name != value.name);
        let used: usize = others.map(|(name, text)| name.len() + text.len()).sum();
        if let Some(text) = &value.value
            && used + value.name.len() + text.len() > KEPT_BYTES
        {
            return Err(format!(
                "session_store: a package keeps at most {} KiB with a session",
                KEPT_BYTES / 1024
            ));
        }
        value.clone().apply(kept);
        if let Some(live) = self.sessions.get_mut(&id) {
            live.pending_entries.retain(|entry| {
                PackageValue::of(entry)
                    .is_none_or(|old| old.package != value.package || old.name != value.name)
            });
        }
        self.record_entry(id, value.entry())
    }

    /// Hand the text to the running turn, or start one.
    fn perform_session_send(
        &mut self,
        id: SessionId,
        action: &SessionAction,
        text: &str,
        trigger_turn: bool,
    ) {
        let idle = self.sessions.get(&id).is_some_and(|s| s.idle.is_some());
        if idle && trigger_turn {
            let prompt = CommandKind::Prompt {
                prompt: vec![Content::Text {
                    text: text.to_owned(),
                }]
                .into(),
                delivery: Delivery::Queue,
            };
            self.command(Command::to(id, prompt));
            return;
        }
        let plugins = self.sessions.get(&id).and_then(|s| s.plugins.clone());
        if let (Some(plugins), Some(message)) = (plugins, to_message(action)) {
            plugins.queue_message(id, message);
        }
    }

    fn read_session_action(
        &mut self,
        id: SessionId,
        action: &SessionAction,
    ) -> Result<String, String> {
        match action {
            SessionAction::ReadUsage => {
                let session = self
                    .sessions
                    .get(&id)
                    .ok_or_else(|| "no live session is attached".to_owned())?;
                let numbers = lock(&session.numbers);
                let mut usage = if session.idle.is_some() {
                    session.usage
                } else {
                    numbers.usage
                };
                let model = &session.state.model;
                if let Some(window) = crate::runtime_env::context_window_for(&self.registry, model)
                {
                    usage.context_window = window;
                }
                let answer = numbers.answer(&usage, &session.state);
                serde_json::to_string(&answer).map_err(|err| format!("read_usage: {err}"))
            }
            SessionAction::ReadSessions => {
                let sessions: Vec<serde_json::Value> = self
                    .sessions
                    .iter()
                    .map(|(id, s)| {
                        let value = s
                            .path
                            .as_ref()
                            .map(|p| p.display().to_string())
                            .unwrap_or_default();
                        // The id a plugin can feed back into a switch is
                        // the session file's stem; a session without a
                        // record falls back to the short id.
                        let name = s
                            .path
                            .as_ref()
                            .and_then(|p| p.file_stem())
                            .and_then(|stem| stem.to_str())
                            .map_or_else(|| short_id(*id), str::to_owned);
                        serde_json::json!({ "id": name, "value": value })
                    })
                    .collect();
                serde_json::to_string(&sessions).map_err(|err| format!("read_sessions: {err}"))
            }
            SessionAction::ReadEntries => {
                let path = self.sessions.get(&id).and_then(|s| s.path.clone());
                let Some(path) = path else {
                    return Ok("[]".to_owned());
                };
                let tree = kage_session::SessionTree::read(&path)
                    .map_err(|err| format!("read_entries: {err}"))?;
                let entries: Vec<serde_json::Value> = tree
                    .ancestry(tree.head())
                    .iter()
                    .map(|entry| session_entry_json(entry))
                    .collect();
                serde_json::to_string(&entries).map_err(|err| format!("read_entries: {err}"))
            }
            _ => Ok(String::new()),
        }
    }
}

/// The JSON one recorded entry reports to `read_entries`: its id, kind
/// and time, plus the role for conversation messages.
fn session_entry_json(entry: &SessionEntry) -> serde_json::Value {
    let mut value = serde_json::json!({
        "id": entry.id().to_string(),
        "kind": entry_kind(entry),
        "ts": entry.ts().to_rfc3339(),
    });
    if let SessionEntry::Message(message) = entry {
        value["role"] = serde_json::json!(message.message.role);
    }
    value
}

/// The stable kind name an entry reports, matching its on-disk tag.
fn entry_kind(entry: &SessionEntry) -> &'static str {
    match entry {
        SessionEntry::Header(_) => "header",
        SessionEntry::Message(_) => "message",
        SessionEntry::ThinkingLevelChange(_) => "thinking_level_change",
        SessionEntry::ModelChange(_) => "model_change",
        SessionEntry::Compaction(_) => "compaction",
        SessionEntry::Label(_) => "label",
        SessionEntry::Title(_) => "title",
        SessionEntry::Branch(_) => "branch",
        SessionEntry::Custom(_) => "custom",
    }
}
