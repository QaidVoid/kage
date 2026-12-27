//! The dormant engine half of the Stav session effects.
//!
//! The live hosts (TUI, client) never wire these paths: Stav session
//! effects reach them only through the timer schedule, and that
//! schedule itself only runs in tests today. The dispatcher methods
//! here give the timers scheduler a [`SessionPerformer`] that runs
//! each write effect through the same guards and recording paths the
//! interactive commands use, and answers the read effects from live
//! session state.
//!
//! The write path reuses [`super::Dispatcher::vetted_fork_point`] and
//! [`super::Dispatcher::load_session`], so a guard veto or redirect on
//! `session_before_fork` or `session_before_switch` behaves exactly as
//! it does for the interactive fork and switch commands. One
//! divergence from the Lua surface while a run is in flight: a label
//! on a busy session faults (`the session is busy; a label needs an
//! idle recorder`), where the Lua runtime queues the op for the turn
//! end.

use std::path::PathBuf;

use kage_plugin::messages::PendingMessage;
use kage_plugin::sessions::PendingSessionOp;
use kage_plugin::stav_sessions::{
    SessionAction, SessionOutcome, to_message, to_pending_op, validate,
};
use kage_session::entry::SessionEntry;

use super::sessions::{fork_session, short_id};
use super::{Dispatcher, Input, SessionId};
use kage_core::protocol::{Command, CommandKind};

/// The adapter the scheduler uses to reach the engine: it posts one
/// batch per effect and waits for the engine's reply, so guards,
/// recording and reseating all happen on the engine thread. The
/// scheduler's binding session is a placeholder, so effects land on
/// the session the host named when it attached the performer.
pub(super) struct EngineSessionPerformer {
    commander: super::Commander,
    session: SessionId,
}

impl EngineSessionPerformer {
    pub(super) fn new(engine: &super::Engine, session: SessionId) -> Self {
        Self {
            commander: engine.commander(),
            session,
        }
    }

    fn perform(&mut self, package: &str, action: &SessionAction) -> SessionOutcome {
        let (reply, rx) = crossbeam_channel::bounded(1);
        let _ = self.commander.0.send(super::Input::PerformSessionEffects {
            session: Some(self.session),
            package: package.to_owned(),
            actions: vec![action.clone()],
            reply,
        });
        rx.recv_timeout(super::STAV_EFFECT_REPLY_BUDGET)
            .into_iter()
            .next()
            .and_then(|outcomes| outcomes.into_iter().next())
            .unwrap_or(SessionOutcome::Fault(
                "the engine dropped the session effect reply".to_owned(),
            ))
    }

    fn read(&mut self, package: &str, action: &SessionAction) -> Result<String, String> {
        let (reply, rx) = crossbeam_channel::bounded(1);
        let _ = self.commander.0.send(super::Input::ReadSessionEffects {
            session: Some(self.session),
            package: package.to_owned(),
            actions: vec![action.clone()],
            reply,
        });
        rx.recv_timeout(super::STAV_EFFECT_REPLY_BUDGET)
            .into_iter()
            .next()
            .and_then(|results| results.into_iter().next())
            .unwrap_or(Err("the engine dropped the session read reply".to_owned()))
    }
}

impl kage_plugin::stav_sessions::SessionPerformer for EngineSessionPerformer {
    fn perform(
        &mut self,
        _session: Option<SessionId>,
        package: &str,
        action: &SessionAction,
    ) -> SessionOutcome {
        Self::perform(self, package, action)
    }

    fn read(
        &mut self,
        _session: Option<SessionId>,
        package: &str,
        action: &SessionAction,
    ) -> Result<String, String> {
        Self::read(self, package, action)
    }
}

impl Dispatcher {
    /// Test-only: answer one Stav session-effect input on the engine
    /// thread, one reply per batch.
    #[cfg(test)]
    pub(super) fn answer_session_effects(&mut self, input: &Input) {
        if let Input::PerformSessionEffects {
            session,
            package,
            actions,
            reply,
        } = input
        {
            let _ = reply.send(self.perform_session_effects(*session, package, actions));
        }
        if let Input::ReadSessionEffects {
            session,
            package,
            actions,
            reply,
        } = input
        {
            let _ = reply.send(self.read_session_effects(*session, package, actions));
        }
    }

    /// Run one batch of Stav session write effects against a live
    /// session, one outcome per action, in order. Validation failures
    /// refuse with the Lua wording so a plugin sees the same text it
    /// would from a live host.
    pub(super) fn perform_session_effects(
        &mut self,
        session: Option<SessionId>,
        package: &str,
        actions: &[SessionAction],
    ) -> Vec<SessionOutcome> {
        let _ = package;
        actions
            .iter()
            .map(|action| self.perform_session_action(session, action))
            .collect()
    }

    fn perform_session_action(
        &mut self,
        session: Option<SessionId>,
        action: &SessionAction,
    ) -> SessionOutcome {
        if let Err(text) = validate(action) {
            return SessionOutcome::Refused(text);
        }
        match action {
            SessionAction::Fork { at } => self.perform_session_fork(session, at, false),
            SessionAction::ForkTo { at } => self.perform_session_fork(session, at, true),
            SessionAction::Switch { target } => self.perform_session_switch(session, target),
            SessionAction::ReadSessions { .. }
            | SessionAction::ReadEntries { .. }
            | SessionAction::ReadUsage { .. } => SessionOutcome::Fault(
                "read effects deliver through the timers schedule, not the write path".to_owned(),
            ),
            _ => match to_message(action) {
                Some(message) => self.perform_session_send(session, message),
                None => match to_pending_op(action) {
                    Ok(Some(op)) => self.perform_session_op(session, op),
                    Ok(None) => self.perform_session_compact(session),
                    Err(text) => SessionOutcome::Fault(text),
                },
            },
        }
    }

    /// Fork `id`'s record through the interactive guard path. With
    /// `reseat` the live session moves onto the child, which is what
    /// makes `fork_to` differ from a plain fork.
    fn perform_session_fork(
        &mut self,
        session: Option<SessionId>,
        at: &str,
        reseat: bool,
    ) -> SessionOutcome {
        let Some(id) = session else {
            return SessionOutcome::Fault("no live session is attached".to_owned());
        };
        if self.refuse_for_agent(id, "fork") {
            return SessionOutcome::Fault("fork: not available in an agent session".to_owned());
        }
        let Some(src) = self.sessions.get(&id).and_then(|s| s.path.clone()) else {
            if self.sessions.contains_key(&id) {
                return SessionOutcome::Fault("fork: the session is not recorded".to_owned());
            }
            return SessionOutcome::Fault("no live session is attached".to_owned());
        };
        let at = (!at.is_empty()).then(|| at.to_owned());
        let point = match self.vetted_fork_point(id, &src, at.as_deref()) {
            Ok(point) => point,
            Err(text) => {
                self.error(id, text.clone());
                return SessionOutcome::Refused(text);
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
                    self.info(id, format!("forked session: {}", short_id(child)));
                }
                SessionOutcome::Ok
            }
            Err(err) => SessionOutcome::Fault(format!("fork: {err}")),
        }
    }

    /// Switch the live session onto `target` through the interactive
    /// guard path. Switching to the session's own record is a no-op and
    /// skips the veto, like the interactive command.
    fn perform_session_switch(
        &mut self,
        session: Option<SessionId>,
        target: &str,
    ) -> SessionOutcome {
        let Some(id) = session else {
            return SessionOutcome::Fault("no live session is attached".to_owned());
        };
        let path = PathBuf::from(target);
        if self
            .sessions
            .get(&id)
            .is_some_and(|s| s.path == Some(path.clone()))
        {
            return SessionOutcome::Ok;
        }
        match self.load_session(id, &path) {
            Ok(()) => SessionOutcome::Ok,
            Err(reason) => SessionOutcome::Refused(reason),
        }
    }

    /// Append a plugin-supplied entry: labels land on their anchor,
    /// custom records carry the JSON payload. While the session runs,
    /// custom records queue and labels are refused, matching the
    /// interactive flush rules.
    fn perform_session_op(
        &mut self,
        session: Option<SessionId>,
        op: PendingSessionOp,
    ) -> SessionOutcome {
        let Some(id) = session else {
            return SessionOutcome::Fault("no live session is attached".to_owned());
        };
        let Some(live) = self.sessions.get_mut(&id) else {
            return SessionOutcome::Fault("no live session is attached".to_owned());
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
            return SessionOutcome::Refused(format!(
                "set_label: invalid entry id '{anchor}', dropping"
            ));
        };
        if let Some(recorder) = live.idle.as_mut().and_then(|idle| idle.recorder.as_mut()) {
            if let Err(err) = recorder.append(&entry) {
                return SessionOutcome::Fault(format!("session write failed: {err}"));
            }
        } else {
            let SessionEntry::Custom(custom) = entry else {
                return SessionOutcome::Fault(
                    "the session is busy; a label needs an idle recorder".to_owned(),
                );
            };
            live.pending_entries.push(custom);
        }
        SessionOutcome::Ok
    }

    /// Queue a steering message the loop consumes on its next pass.
    fn perform_session_send(
        &mut self,
        session: Option<SessionId>,
        message: PendingMessage,
    ) -> SessionOutcome {
        let Some(id) = session else {
            return SessionOutcome::Fault("no live session is attached".to_owned());
        };
        let Some(plugins) = self.sessions.get(&id).and_then(|s| s.plugins.clone()) else {
            return SessionOutcome::Fault("no session host is attached".to_owned());
        };
        plugins.queue_message(message);
        SessionOutcome::Ok
    }

    /// Start a compaction through the command path, like the user's
    /// `/compact`. The prompt is advisory; the command carries none.
    fn perform_session_compact(&mut self, session: Option<SessionId>) -> SessionOutcome {
        let Some(id) = session else {
            return SessionOutcome::Fault("no live session is attached".to_owned());
        };
        self.command(Command::to(id, CommandKind::Compact));
        SessionOutcome::Ok
    }

    /// Run one batch of Stav session read effects against a live
    /// session, one JSON document per action, in order.
    pub(super) fn read_session_effects(
        &mut self,
        session: Option<SessionId>,
        package: &str,
        actions: &[SessionAction],
    ) -> Vec<Result<String, String>> {
        let _ = package;
        actions
            .iter()
            .map(|action| self.read_session_action(session, action))
            .collect()
    }

    fn read_session_action(
        &mut self,
        session: Option<SessionId>,
        action: &SessionAction,
    ) -> Result<String, String> {
        let Some(id) = session else {
            return Err("no live session is attached".to_owned());
        };
        match action {
            SessionAction::ReadUsage { .. } => {
                let usage = self
                    .sessions
                    .get(&id)
                    .map(|s| s.usage)
                    .ok_or_else(|| "no live session is attached".to_owned())?;
                serde_json::to_string(&usage).map_err(|err| format!("read_usage: {err}"))
            }
            SessionAction::ReadSessions { .. } => {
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
            SessionAction::ReadEntries { .. } => {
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
            _ => Err(
                "read effects deliver through the timers schedule, not the write path".to_owned(),
            ),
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
