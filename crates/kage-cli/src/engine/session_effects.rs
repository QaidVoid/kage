//! The engine half of what packages do to sessions.
//!
//! A package's effects reach the engine through [`EngineSessions`]. They
//! run on the engine thread through the paths the user's own commands
//! take, so a fork or switch passes the same guards and is recorded and
//! announced the same way.

use std::path::PathBuf;
use std::time::Duration;

use kage_plugin::session_effects::{
    SessionAction, SessionPerformer, to_message, to_pending_op, validate,
};
use kage_plugin::sessions::PendingSessionOp;
use kage_session::entry::SessionEntry;

use super::sessions::{fork_session, short_id};
use super::{Commander, Dispatcher, Input, SessionId};
use kage_core::Content;
use kage_core::environment::Environment;
use kage_core::protocol::{Command, CommandKind, Delivery};

/// How long a package waits for the engine. A fork of a long session
/// writes a whole record first.
const REPLY_BUDGET: Duration = Duration::from_secs(20);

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
        Ok(String::new())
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
                content: vec![Content::Text {
                    text: text.to_owned(),
                }],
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
                let usage = self
                    .sessions
                    .get(&id)
                    .map(|s| s.usage)
                    .ok_or_else(|| "no live session is attached".to_owned())?;
                serde_json::to_string(&usage).map_err(|err| format!("read_usage: {err}"))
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
