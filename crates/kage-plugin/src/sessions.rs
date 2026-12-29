//! Session state and requests plugins share with the host.
//!
//! The host keeps the session list current. A fork request and queued
//! session writes wait here until the host performs them between turns.

use std::sync::{Arc, Mutex};

/// Shared list of session entries the host keeps current.
pub type SharedSessionList = Arc<Mutex<Vec<serde_json::Value>>>;

/// Construct an empty session list.
#[must_use]
pub fn shared_session_list() -> SharedSessionList {
    Arc::new(Mutex::new(Vec::new()))
}

/// Pending fork request slot. `Some(at)` means "the plugin asked to
/// fork at entry `at`"; an empty string means "fork at the latest
/// entry".
pub type SharedForkRequest = Arc<Mutex<Option<String>>>;

/// Construct an empty fork-request slot.
#[must_use]
pub fn shared_fork_request() -> SharedForkRequest {
    Arc::new(Mutex::new(None))
}

/// A plugin-requested write to the session file that the host should
/// perform between turns. The host translates each variant into a
/// `SessionEntry` and appends it through its session writer.
#[derive(Clone, Debug, PartialEq)]
pub enum PendingSessionOp {
    /// A `SessionEntry::Custom`
    /// with a plugin-defined kind and JSON payload.
    AppendCustom {
        /// Namespaced kind tag (e.g. `"my-plugin:bookmark"`).
        kind: String,
        /// Free-form JSON payload.
        data: serde_json::Value,
    },
    /// A `SessionEntry::Label`
    /// attached to the given anchor entry id. `text` is the empty
    /// string when the caller passed `nil` (meaning "clear the
    /// label"), since the on-disk format is append-only.
    SetLabel {
        /// Entry id of the entry being labeled.
        anchor: String,
        /// Label text. An empty string clears the label.
        text: String,
    },
}

/// Shared queue of plugin-requested session writes, each with the session
/// whose work queued it. The host drains this between turns and applies
/// each entry to its session writer.
pub type SharedSessionOps = Arc<Mutex<crate::invocation::Tagged<PendingSessionOp>>>;

/// Construct an empty session-op queue.
#[must_use]
pub fn shared_session_ops() -> SharedSessionOps {
    Arc::new(Mutex::new(Vec::new()))
}
