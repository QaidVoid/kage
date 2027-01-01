//! What a package may do to a session: read it, label it, append to it,
//! message it, compact it, fork it or switch away from it.
//!
//! The host performs these through a [`SessionPerformer`], which reaches
//! the engine's own fork, switch and recording paths. Forks and switches
//! therefore pass the same guards as the user's commands.

use kage_core::environment::Environment;
use kage_core::protocol::TurnField;
use kage_core::{MessageId, SessionId};

use crate::messages::{PendingMessage, PendingRole};
use crate::sessions::PendingSessionOp;

/// The longest text a field of a turn shows.
const FIELD_CHARS: usize = 120;

/// One session effect, with the field names of the package interface.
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
    /// Give the session a user message. Gated.
    Send {
        /// The message text.
        text: String,
        /// Whether an idle session starts a turn for it. Otherwise the
        /// message waits for the next turn.
        trigger_turn: bool,
    },
    /// Ask for a compaction. Grant-free.
    Compact,
    /// Answer with the open sessions as `{id,value}` JSON. Grant-free.
    ReadSessions,
    /// Answer with the `{id,kind,role?,ts}` entries of the session's
    /// ancestry as JSON. Gated.
    ReadEntries,
    /// Answer with a [`SessionUsage`](crate::numbers::SessionUsage) as JSON.
    /// Grant-free.
    ReadUsage,
    /// Show a field on the line that closes a turn and save it with the
    /// session. Gated as something the package shows.
    TurnField {
        /// The prompt that started the turn, or `None` for the latest turn.
        prompt: Option<MessageId>,
        /// The field, whose empty text removes it.
        field: TurnField,
    },
    /// Keep a value with the session, or drop it with `None`. Grant-free.
    Keep {
        /// The package it belongs to.
        package: String,
        /// The name of the value.
        name: String,
        /// The value.
        value: Option<String>,
    },
    /// Answer with the values `package` keeps with the session, as a JSON
    /// object. Grant-free.
    ReadKept {
        /// The package they belong to.
        package: String,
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
            Self::Compact => "compact",
            Self::ReadSessions => "read_sessions",
            Self::ReadEntries => "read_entries",
            Self::ReadUsage => "read_usage",
            Self::TurnField { .. } => "turn_field",
            Self::Keep { value: Some(_), .. } => "session_store",
            Self::Keep { value: None, .. } => "session_forget",
            Self::ReadKept { .. } => "read_session_store",
        }
    }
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
            | SessionAction::ReadEntries
    )
}

/// The refusals that need no session to decide. The others live at the
/// call sites: an unknown anchor or target stays the callee's answer.
///
/// # Errors
///
/// Returns what is missing, naming the effect.
pub fn validate(action: &SessionAction) -> Result<(), String> {
    match action {
        SessionAction::Label { anchor, .. } if anchor.is_empty() => {
            Err("label: anchor must be a non-empty entry id".to_owned())
        }
        SessionAction::Switch { target } if target.is_empty() => {
            Err("switch: target must be non-empty".to_owned())
        }
        SessionAction::Append { kind, .. } if kind.is_empty() => {
            Err("append: kind must be a non-empty namespaced string".to_owned())
        }
        SessionAction::Append { kind, .. } if kind.starts_with("kage:") => {
            Err("append: kinds that start with `kage:` belong to kage".to_owned())
        }
        SessionAction::TurnField { field, .. } if field.name.is_empty() => {
            Err("turn_field: `name` must not be empty".to_owned())
        }
        SessionAction::TurnField { field, .. } if field.text.chars().count() > FIELD_CHARS => Err(
            format!("turn_field: `text` takes at most {FIELD_CHARS} characters"),
        ),
        _ => Ok(()),
    }
}

/// Convert one action into the pending session op the engine's queue
/// serves. `None` for actions that are not queued ops; invalid `data`
/// JSON is an error naming the effect.
///
/// # Errors
///
/// Returns an error when `data` is not JSON.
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

/// Performs session effects against the live sessions of the host.
pub trait SessionPerformer: Send {
    /// Perform `action` on `session`. A read returns its result as JSON
    /// text, and every other action returns empty text.
    ///
    /// # Errors
    ///
    /// Returns why the action was refused or failed.
    fn perform(&self, session: SessionId, action: &SessionAction) -> Result<String, String>;

    /// The environment `session` starts programs with.
    fn environment(&self, session: SessionId) -> Environment;
}
