//! Token usage and compaction requests.
//!
//! The host keeps [`SharedUsage`] current after every turn.
//! [`SharedCompactRequest`] holds a pending request the host drains
//! between turns.

use std::sync::{Arc, Mutex};

/// Shared per-turn token usage snapshot. The host overwrites the
/// inner value after every assistant turn; plugins read it via
/// `kage.context_usage()`.
pub type SharedUsage = Arc<Mutex<serde_json::Value>>;

/// Construct an empty usage snapshot. Returns
/// `serde_json::Value::Null` until the host pushes the first update.
#[must_use]
pub fn shared_usage() -> SharedUsage {
    Arc::new(Mutex::new(serde_json::Value::Null))
}

/// Pending compact request. `Some(prompt)` (with `prompt` possibly
/// empty) means "the plugin asked for a compaction"; the host drains
/// this slot between turns and dispatches its own compact run.
pub type SharedCompactRequest = Arc<Mutex<Option<String>>>;

/// Construct an empty compact-request slot.
#[must_use]
pub fn shared_compact_request() -> SharedCompactRequest {
    Arc::new(Mutex::new(None))
}
