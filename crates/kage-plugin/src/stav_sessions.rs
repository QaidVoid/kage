//! Dormant Stav session effects: the typed successor of the Lua
//! `kage.session.*` calls, `kage.context_usage`, `kage.compact` and
//! `kage.send_message` ([`crate::sessions`], [`crate::session_write`],
//! [`crate::messages`]).
//!
//! A handler proposes one of the ten session effects of the command,
//! hook and timer effect unions through its return. The host decodes
//! them ([`decode_effect_variant`]), checks the [`Capability::SessionWrite`]
//! grant the gated ones need, and performs them against the live session
//! through a [`SessionPerformer`]. Grant-free effects (fork, label,
//! compact, the two cheap reads) need no grant. `switch`, `fork_to`,
//! `append`, `send` and `read_entries` are refused, naming the grant,
//! when the proposing package does not hold it.
//!
//! `switch`, `fork`, and `fork_to` (its fork and its reseat) pass
//! through the same vetted guards an explicit command passes, because
//! the performer reaches the engine's own fork and switch paths.
//! `fork_to` is the one difference from the Lua surface: it forks and
//! reseats onto the child as one effect, where Lua needs a fork call
//! and then a switch call.
//!
//! A read names the timers entry `key` of its own package that receives
//! the result JSON on a later zero-delay delivery, exactly like a
//! scheduled payload: a later request under the same key (schedule,
//! defer, repeat or another read) replaces a pending read result, and
//! a read replaces a pending one. `read_entries` delivers `[]` when
//! the session has no record; a record that cannot be read faults the
//! read. `read_sessions` and `read_usage` answer the live host state
//! and fault naming the rule when no live session is attached.
//!
//! The whole module stays dormant by design: no shipped engine path
//! constructs a [`SessionPerformer`] or [`StavSessionPlugins`] yet.

use std::sync::Arc;
use std::sync::Mutex;
use std::time::Instant;

use kage_core::SessionId;
use kage_core::sync::lock;
use stav::Value;

use crate::api::{LogLevel, SharedHostLog};
use crate::error::PluginError;
use crate::events::SessionOpDecision;
use crate::hooks::{CallOutput, EFFECT_BYTES, Fault, GuardVerdict, HookMode, PAYLOAD_BYTES};
use crate::messages::{PendingMessage, PendingRole};
use crate::session_plugins::SessionPlugins;
use crate::sessions::PendingSessionOp;
use crate::typed_input::extension::{CancelToken, Prepared};

/// The two guard points session effects pass through.
const SESSION_GUARD_EVENTS: [&str; 2] = ["session_before_switch", "session_before_fork"];

/// One typed session effect a Stav handler proposed. The field names
/// and defaults are the interface's; the host validates every text
/// against the effect and payload windows at decode time.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SessionAction {
    /// Fork the session at the entry `at` prefixes, or at the latest
    /// entry when `at` is empty. Grant-free.
    Fork {
        /// Entry id prefix to fork at.
        at: String,
    },
    /// Fork at `at` and reseat onto the forked child through the
    /// switch guards, as one effect. Gated.
    ForkTo {
        /// Entry id prefix to fork at.
        at: String,
    },
    /// Move the session onto an existing one through the switch
    /// guards. Gated.
    Switch {
        /// Path of the session record to move onto.
        target: String,
    },
    /// Label the entry `anchor` names; an empty `text` clears the
    /// label. Grant-free.
    Label {
        /// Entry id of the entry being labeled.
        anchor: String,
        /// Label text, empty to clear.
        text: String,
    },
    /// Append a custom entry of `kind` whose payload is the `data`
    /// JSON text. Gated.
    Append {
        /// Namespaced kind tag (e.g. `"my-plugin:bookmark"`).
        kind: String,
        /// JSON text of the payload, `{}` by default.
        data: String,
    },
    /// Queue a user steering message the next loop pass consumes.
    /// Gated.
    Send {
        /// The message text.
        text: String,
        /// Advisory wish to wake an idle host; the loop consumes the
        /// queue on its next pass either way, so the host ignores the
        /// flag today.
        trigger_turn: bool,
    },
    /// Ask for a compaction; the prompt is advisory. Grant-free.
    Compact {
        /// The advisory compaction prompt.
        prompt: String,
    },
    /// Deliver the `{id,value}` session list JSON to the timers entry
    /// `key`. Grant-free.
    ReadSessions {
        /// The timers entry that receives the result.
        key: String,
    },
    /// Deliver the `{id,kind,role?,ts}` entry list of the session's
    /// ancestry to the timers entry `key`. Gated.
    ReadEntries {
        /// The timers entry that receives the result.
        key: String,
    },
    /// Deliver the usage object JSON to the timers entry `key`.
    /// Grant-free.
    ReadUsage {
        /// The timers entry that receives the result.
        key: String,
    },
}

impl SessionAction {
    /// The effect name the interface spells, used in refusals and
    /// faults.
    #[must_use]
    pub fn kind(&self) -> &'static str {
        match self {
            Self::Fork { .. } => "fork",
            Self::ForkTo { .. } => "fork_to",
            Self::Switch { .. } => "switch",
            Self::Label { .. } => "label",
            Self::Append { .. } => "append",
            Self::Send { .. } => "send",
            Self::Compact { .. } => "compact",
            Self::ReadSessions { .. } => "read_sessions",
            Self::ReadEntries { .. } => "read_entries",
            Self::ReadUsage { .. } => "read_usage",
        }
    }
}

/// One session action with the package that proposed it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct OwnedSessionAction {
    /// The package that proposed the action.
    pub owner: String,
    /// The action it proposed.
    pub action: SessionAction,
}

/// One non-note effect a handler returned: a session action or an
/// emitted event.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum EffectAction {
    /// A session effect.
    Session(SessionAction),
    /// An emitted event.
    Emit(crate::emit::EmitAction),
}

/// Decode one variant of the interface's effect unions into a session
/// action or an emit. The unions the effects appear in are accepted by
/// `ty`; an effect outside them, or an unknown variant, is
/// [`Ok(None)`] so the caller's own decode falls through. A known
/// effect with a field outside its shape, over its cap or carrying a
/// control character is the generic fault of its effect kind.
pub(crate) fn decode_effect_variant(
    ty: &str,
    name: &str,
    fields: &[(String, Value)],
) -> Result<Option<EffectAction>, Fault> {
    if !matches!(ty, "CommandEffect" | "ObserveEffect" | "TimerEffect") {
        return Ok(None);
    }
    if let Some(action) = crate::emit::decode_emit_variant(ty, name, fields)? {
        return Ok(Some(EffectAction::Emit(action)));
    }
    let action = match name {
        "fork" => SessionAction::Fork {
            at: optional_text(fields, "at", EFFECT_BYTES)?,
        },
        "fork_to" => SessionAction::ForkTo {
            at: optional_text(fields, "at", EFFECT_BYTES)?,
        },
        "switch" => SessionAction::Switch {
            target: text(fields, "target", EFFECT_BYTES)?,
        },
        "label" => SessionAction::Label {
            anchor: text(fields, "anchor", EFFECT_BYTES)?,
            text: optional_text(fields, "text", EFFECT_BYTES)?,
        },
        "append" => SessionAction::Append {
            kind: text(fields, "kind", EFFECT_BYTES)?,
            data: optional_text_default(fields, "data", "{}", PAYLOAD_BYTES)?,
        },
        "send" => SessionAction::Send {
            text: text(fields, "text", PAYLOAD_BYTES)?,
            trigger_turn: optional_bool(fields, "trigger_turn", true)?,
        },
        "compact" => SessionAction::Compact {
            prompt: optional_text(fields, "prompt", EFFECT_BYTES)?,
        },
        "read_sessions" => SessionAction::ReadSessions {
            key: text(fields, "key", EFFECT_BYTES)?,
        },
        "read_entries" => SessionAction::ReadEntries {
            key: text(fields, "key", EFFECT_BYTES)?,
        },
        "read_usage" => SessionAction::ReadUsage {
            key: text(fields, "key", EFFECT_BYTES)?,
        },
        _ => return Ok(None),
    };
    Ok(Some(EffectAction::Session(action)))
}

/// Whether delivering `action` needs the `session_write` capability.
#[must_use]
pub fn requires_session_write(action: &SessionAction) -> bool {
    matches!(
        action,
        SessionAction::ForkTo { .. }
            | SessionAction::Switch { .. }
            | SessionAction::Append { .. }
            | SessionAction::Send { .. }
            | SessionAction::ReadEntries { .. }
    )
}

/// The refusal a delivery of a gated effect without the grant carries.
#[must_use]
pub fn session_write_refusal(action: &SessionAction) -> String {
    format!(
        "session effect '{}' needs the session_write capability",
        action.kind()
    )
}

/// The semantic refusals the performer repeats from the Lua surface,
/// in the Lua wording. The rest of the wording lives at the call
/// sites: an unknown anchor or target stays the callee's answer.
pub fn validate(action: &SessionAction) -> Result<(), String> {
    match action {
        SessionAction::Label { anchor, .. } if anchor.is_empty() => {
            Err("kage.session.set_label: anchor must be a non-empty entry id".to_owned())
        }
        SessionAction::Switch { target } if target.is_empty() => {
            Err("kage.session.switch: target must be non-empty".to_owned())
        }
        SessionAction::Append { kind, .. } if kind.is_empty() => {
            Err("kage.session.append_entry: kind must be a non-empty namespaced string".to_owned())
        }
        _ => Ok(()),
    }
}

/// Convert one action into the pending session op the engine's queue
/// serves. `None` for actions that are not queued ops; invalid `data`
/// JSON is an error naming the effect.
pub fn to_pending_op(action: &SessionAction) -> Result<Option<PendingSessionOp>, String> {
    match action {
        SessionAction::Label { anchor, text } => Ok(Some(PendingSessionOp::SetLabel {
            anchor: anchor.clone(),
            text: text.clone(),
        })),
        SessionAction::Append { kind, data } => {
            let value: serde_json::Value = serde_json::from_str(data)
                .map_err(|err| format!("append: data is not valid JSON: {err}"))?;
            Ok(Some(PendingSessionOp::AppendCustom {
                kind: kind.clone(),
                data: value,
            }))
        }
        _ => Ok(None),
    }
}

/// Convert one action into the pending message the engine's queue
/// serves, delivered as a synthetic user message. `None` for actions
/// that are not messages.
#[must_use]
pub fn to_message(action: &SessionAction) -> Option<PendingMessage> {
    match action {
        SessionAction::Send { text, trigger_turn } => Some(PendingMessage {
            text: text.clone(),
            trigger_turn: *trigger_turn,
            deliver_as: PendingRole::User,
        }),
        _ => None,
    }
}

/// What performing one session action produced.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SessionOutcome {
    /// The action was performed.
    Ok,
    /// The action was refused for a reason the package can see, in
    /// the Lua wording where one exists.
    Refused(String),
    /// The action failed inside the host.
    Fault(String),
}

/// The host side a session effect performer serves: the writes go
/// against the live session, the reads answer with the result JSON
/// the delivery schedules.
pub trait SessionPerformer: Send {
    /// Perform one write action against `session` (the live session
    /// when named). Semantic refusals are [`SessionOutcome::Refused`],
    /// host failures [`SessionOutcome::Fault`].
    fn perform(
        &mut self,
        session: Option<SessionId>,
        package: &str,
        action: &SessionAction,
    ) -> SessionOutcome;

    /// Read the result JSON one read action delivers. An error names
    /// the rule, in the Lua wording where one exists.
    fn read(
        &mut self,
        session: Option<SessionId>,
        package: &str,
        action: &SessionAction,
    ) -> Result<String, String>;
}

/// The shared queue of steering messages a Stav `send` queued and the
/// host drains. One adapter instance serves one session, so the queue
/// carries no session tags; a host that shares one queue across
/// sessions must give each its own adapter.
pub type SharedStavMessages = Arc<Mutex<Vec<PendingMessage>>>;

/// Construct an empty message queue.
#[must_use]
pub fn shared_stav_messages() -> SharedStavMessages {
    Arc::new(Mutex::new(Vec::new()))
}

/// Read one required text field under `cap`. Every field stays
/// control-free, mirroring the timer decode's rule.
fn text(fields: &[(String, Value)], name: &str, cap: usize) -> Result<String, Fault> {
    let Some((_, value)) = fields.iter().find(|(key, _)| key == name) else {
        return Err(malformed_field());
    };
    text_value(value, cap)
}

/// Read one optional text field: an absent field is an empty one, a
/// present one must still fit the cap.
fn optional_text(fields: &[(String, Value)], name: &str, cap: usize) -> Result<String, Fault> {
    match fields.iter().find(|(key, _)| key == name) {
        None => Ok(String::new()),
        Some((_, value)) => text_value(value, cap),
    }
}

/// Read one optional text field with a non-empty default, the way the
/// interface spells the field's default.
fn optional_text_default(
    fields: &[(String, Value)],
    name: &str,
    default: &str,
    cap: usize,
) -> Result<String, Fault> {
    match fields.iter().find(|(key, _)| key == name) {
        None => Ok(default.to_owned()),
        Some((_, value)) => text_value(value, cap),
    }
}

/// Read one optional boolean field: an absent field is `default`.
fn optional_bool(fields: &[(String, Value)], name: &str, default: bool) -> Result<bool, Fault> {
    match fields.iter().find(|(key, _)| key == name) {
        None => Ok(default),
        Some((_, Value::Bool(value))) => Ok(*value),
        Some(_) => Err(malformed_field()),
    }
}

/// Validate one text value under `cap`. Every field stays control-free.
fn text_value(value: &Value, cap: usize) -> Result<String, Fault> {
    let Value::Str(text) = value else {
        return Err(malformed_field());
    };
    if text.len() > cap
        || text.contains(|c: char| c.is_control() || matches!(c, '\u{2028}' | '\u{2029}'))
    {
        return Err(malformed_field());
    }
    Ok(text.clone())
}

/// The shared "session effect" fault for any malformed field.
fn malformed_field() -> Fault {
    Fault::Raised("session effect".to_owned())
}

/// The shared [`SessionPlugins`] implementation over checked Stav
/// packages. It serves the session-op guards (`session_before_switch`,
/// `session_before_fork`) by calling each package's checked handler in
/// install order, and drains the steering queue a performer's `send`
/// filled. Everything else stays inert: Stav packages register no
/// tools, serve no automatic events and queue no session ops of their
/// own.
pub struct StavSessionPlugins {
    packages: Vec<Arc<Prepared>>,
    messages: SharedStavMessages,
    sink: SharedHostLog,
}

impl StavSessionPlugins {
    /// Build one adapter over `packages` in install order, the
    /// message queue a performer shares, and the host log.
    #[must_use]
    pub fn new(
        packages: Vec<Arc<Prepared>>,
        messages: SharedStavMessages,
        sink: SharedHostLog,
    ) -> Self {
        Self {
            packages,
            messages,
            sink,
        }
    }
}

impl SessionPlugins for StavSessionPlugins {
    fn registered_tools(&self) -> Vec<Arc<dyn kage_tools::Tool>> {
        Vec::new()
    }

    fn registered_tool_overrides(&self) -> Vec<Arc<dyn kage_tools::Tool>> {
        Vec::new()
    }

    fn registered_renames(&self) -> Vec<(String, String)> {
        Vec::new()
    }

    fn handler_count(&self, event: &str) -> usize {
        self.packages
            .iter()
            .map(|package| {
                package
                    .registration()
                    .hooks
                    .hooks
                    .iter()
                    .filter(|decl| decl.event == event && decl.handler.is_some())
                    .count()
            })
            .sum()
    }

    fn dispatch_event(
        &self,
        _event: &str,
        _payload: &serde_json::Value,
    ) -> Result<(), PluginError> {
        Ok(())
    }

    fn notify_event(&self, _event: &str, _payload: &serde_json::Value) -> Result<(), PluginError> {
        Ok(())
    }

    fn dispatch_transform(
        &self,
        _event: &str,
        payload: serde_json::Value,
    ) -> Result<serde_json::Value, PluginError> {
        Ok(payload)
    }

    fn dispatch_predicate(
        &self,
        _event: &str,
        _payload: &serde_json::Value,
    ) -> Result<bool, PluginError> {
        Ok(false)
    }

    /// Consult the session-op guards over `target`: each package's
    /// checked handler runs in install order and the first deny or
    /// tighten wins, like the Lua chain. A handler error is logged
    /// and read as a pass. Only the two session guard points carry
    /// handlers here; every other event proceeds.
    fn dispatch_session_op(
        &self,
        event: &str,
        target: &str,
    ) -> Result<SessionOpDecision, PluginError> {
        if !SESSION_GUARD_EVENTS.contains(&event) {
            return Ok(SessionOpDecision::Proceed);
        }
        for package in &self.packages {
            for decl in &package.registration().hooks.hooks {
                if decl.event != event || !crate::hooks::pattern_accepts(&decl.pattern, None) {
                    continue;
                }
                let Some(handler) = decl.handler.as_deref() else {
                    continue;
                };
                let cancel = CancelToken::new();
                let verdict = package.call_hook(
                    handler,
                    HookMode::Guard,
                    target,
                    Instant::now() + crate::hooks::dispatch_budget(),
                    &cancel,
                );
                match verdict {
                    Ok(CallOutput::Verdict(Some(GuardVerdict::Deny { reason }))) => {
                        return Ok(SessionOpDecision::Cancel {
                            reason,
                            owner: Some(package.registration().owner.clone()),
                        });
                    }
                    Ok(CallOutput::Verdict(Some(GuardVerdict::Tighten { target: next }))) => {
                        return Ok(SessionOpDecision::Patch {
                            target: next,
                            owner: Some(package.registration().owner.clone()),
                        });
                    }
                    Ok(_) => {}
                    Err(fault) => {
                        lock(&self.sink).log(
                            LogLevel::Error,
                            &format!(
                                "{event} handler from '{}': {fault}",
                                package.registration().owner
                            ),
                        );
                    }
                }
            }
        }
        Ok(SessionOpDecision::Proceed)
    }

    fn take_mcp_restarts(&self) -> Vec<String> {
        Vec::new()
    }

    fn take_pending_messages(&self) -> Vec<PendingMessage> {
        lock(&self.messages).drain(..).collect()
    }

    fn queue_message(&self, message: PendingMessage) {
        lock(&self.messages).push(message);
    }

    fn take_pending_session_ops(&self) -> Vec<PendingSessionOp> {
        Vec::new()
    }

    fn take_pending_session_ops_for(&self, _session: SessionId) -> Vec<PendingSessionOp> {
        Vec::new()
    }

    fn set_session_env(&self, _session: SessionId, _env: kage_core::environment::Environment) {}

    fn forget_session(&self, _session: SessionId) {}

    fn sink(&self) -> SharedHostLog {
        Arc::clone(&self.sink)
    }
}

#[cfg(test)]
mod tests;
