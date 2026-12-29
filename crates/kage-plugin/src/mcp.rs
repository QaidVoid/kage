//! The MCP server restarts packages ask for. The host applies them,
//! because the plugin layer does not own the processes.

use std::sync::{Arc, Mutex};

/// FIFO of server names a plugin asked to restart, drained by the
/// host between turns and applied against the live MCP manager.
pub type SharedMcpRestart = Arc<Mutex<crate::invocation::Tagged<String>>>;

/// Construct an empty restart queue.
#[must_use]
pub fn shared_mcp_restart() -> SharedMcpRestart {
    Arc::new(Mutex::new(Vec::new()))
}
