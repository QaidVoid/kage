//! The session entries plugins may read and the switch they may ask for.
//!
//! The plugin layer does not own the session file, so a switch is only a
//! request: the host drains it between turns and reseats the session.
//! Forking and moving to the new branch is one step for the host.

use std::sync::{Arc, Mutex};

/// Host-maintained snapshot of the current session's entries, each a
/// JSON object the host defines (at least `{ id, kind, ts }`, plus
/// `role` for messages).
pub type SharedSessionEntries = Arc<Mutex<Vec<serde_json::Value>>>;

/// Construct an empty session-entries snapshot.
#[must_use]
pub(crate) fn shared_session_entries() -> SharedSessionEntries {
    Arc::new(Mutex::new(Vec::new()))
}

/// What a pending `session_write` reseat should land on.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SwitchTarget {
    /// Reseat onto an existing session id or path from
    /// the session list.
    Session(String),
    /// Fork the live session at this entry-id prefix (empty == latest
    /// entry), then reseat onto the new branch. The host forks
    /// and lands in one atomic step.
    PendingFork(String),
}

/// Pending reseat request. Drained by the host between turns; `None`
/// means nothing requested.
pub type SharedSwitchRequest = Arc<Mutex<Option<SwitchTarget>>>;

/// Construct an empty switch-request slot.
#[must_use]
pub(crate) fn shared_switch_request() -> SharedSwitchRequest {
    Arc::new(Mutex::new(None))
}
