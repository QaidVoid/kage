//! Steering messages plugins queue for a session.
//!
//! The host drains the queue between turns and delivers each entry as a
//! user message the loop reads on its next pass.

use std::sync::{Arc, Mutex};

/// Role under which a queued plugin message should be delivered. Today
/// only [`PendingRole::User`] is wired through to the loop; the other
/// variants exist so the type can grow without breaking callers.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum PendingRole {
    /// Inject as a synthetic user message the loop picks up via the
    /// steering buffer.
    User,
    /// Append as a synthetic assistant message. No package can queue one.
    Assistant,
    /// Append as a system note. No package can queue one.
    System,
}

/// One queued message. The host drains the queue between turns and
/// decides how to deliver each entry.
#[derive(Clone, Debug, PartialEq)]
pub struct PendingMessage {
    /// Raw text the plugin asked the host to deliver.
    pub text: String,
    /// `true` when the plugin wants the host to immediately wake the
    /// loop (TUI: re-submit). When the loop is already running, this
    /// is informational.
    pub trigger_turn: bool,
    /// Target conversation role.
    pub deliver_as: PendingRole,
}

/// Shared queue of plugin-supplied messages, drained by the host.
pub type SharedPendingMessages = Arc<Mutex<crate::invocation::Tagged<PendingMessage>>>;

/// Construct an empty queue.
#[must_use]
pub fn shared_pending_messages() -> SharedPendingMessages {
    Arc::new(Mutex::new(Vec::new()))
}
