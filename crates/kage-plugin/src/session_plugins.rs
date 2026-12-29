//! The plugin surface the agent engine drives while a session runs.
//!
//! [`SessionPlugins`] is what the engine asks for: the tools a session
//! registers, the events and hooks its turns fire, and the drains its
//! queues serve. The real
//! implementation is the in-process [`PluginRuntime`]; the trait is the
//! seam that lets another implementation stand in for it, so a host
//! whose plugins live in the client can serve the same surface over
//! the wire.
//!
//! The drains mirror the engine's discipline today:
//! [`crate::Invocation::current`] names the session the run thread
//! drives,
//! `take_mcp_restarts` and `take_pending_messages` serve that session,
//! `take_pending_session_ops_for` serves the session it names plus the
//! owner-less ops, and `take_pending_session_ops` drains everything,
//! which the engine only calls when no session is in scope. An
//! implementation must keep that split, except that one serving a
//! single session over a shared connection (the client-hosted proxy)
//! drains that session's ops and the owner-less ones for it, so two
//! sessions on one connection never take each other's ops.

use std::sync::Arc;

use kage_core::SessionId;
use kage_core::sync::lock;
use serde_json::Value;

use crate::api::SharedHostLog;
use crate::error::PluginError;
use crate::events::SessionOpDecision;
use crate::messages::PendingMessage;
use crate::runtime::PluginRuntime;
use crate::sessions::PendingSessionOp;

/// What the engine needs from a session's plugins.
pub trait SessionPlugins: Send + Sync {
    /// The tools plugins register, snapshotted for the session's tool
    /// registry.
    fn registered_tools(&self) -> Vec<Arc<dyn kage_tools::Tool>>;

    /// The tools plugins register as overrides of engine tools.
    fn registered_tool_overrides(&self) -> Vec<Arc<dyn kage_tools::Tool>>;

    /// The in-place renames plugins apply to engine tools.
    fn registered_renames(&self) -> Vec<(String, String)>;

    /// How many handlers a plugin registered for `event`.
    fn handler_count(&self, event: &str) -> usize;

    /// Fire `event` at every handler registered for it.
    fn dispatch_event(&self, event: &str, payload: &Value) -> Result<(), PluginError>;

    /// Queue `event` for handlers, coalescing repeats per invocation.
    fn notify_event(&self, event: &str, payload: &Value) -> Result<(), PluginError>;

    /// Run `event`'s transform handler, if any, and return what it
    /// produced.
    fn dispatch_transform(&self, event: &str, payload: Value) -> Result<Value, PluginError>;

    /// Run `event`'s predicate handler, if any, and return what it
    /// decided.
    fn dispatch_predicate(&self, event: &str, payload: &Value) -> Result<bool, PluginError>;

    /// Consult `event`'s session-op handlers (`session_before_switch`,
    /// `session_before_fork`) over `target` and return what they
    /// decided: the first cancel or patch in registration order wins.
    fn dispatch_session_op(
        &self,
        event: &str,
        target: &str,
    ) -> Result<SessionOpDecision, PluginError>;

    /// Drain the MCP restarts plugins asked for in this invocation.
    fn take_mcp_restarts(&self) -> Vec<String>;

    /// Directories of skills the plugins' `resources_discover` handlers
    /// report, for the session's system prompt. None by default.
    fn skill_dirs(&self) -> Vec<std::path::PathBuf> {
        Vec::new()
    }

    /// Drain the steering and follow-up messages plugins queued in
    /// this invocation.
    fn take_pending_messages(&self) -> Vec<PendingMessage>;

    /// Queue one steering message the host delivers on the next loop
    /// pass, the way a plugin's `send_message` does. The host's own
    /// session effects reach the same queue through this.
    fn queue_message(&self, message: PendingMessage);

    /// Drain every queued session operation, whatever session it
    /// names, and the owner-less ones. The engine only calls this when
    /// no session is in scope. An implementation bound to one session
    /// drains that session's ops and the owner-less ones.
    fn take_pending_session_ops(&self) -> Vec<PendingSessionOp>;

    /// Drain the session operations queued for `session`, plus the
    /// owner-less ones.
    fn take_pending_session_ops_for(&self, session: SessionId) -> Vec<PendingSessionOp>;

    /// The host log plugin errors and logs flow to.
    fn sink(&self) -> SharedHostLog;
}

impl SessionPlugins for PluginRuntime {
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
        PluginRuntime::handler_count(self, event)
    }

    fn dispatch_event(&self, _event: &str, _payload: &Value) -> Result<(), PluginError> {
        Ok(())
    }

    fn notify_event(&self, _event: &str, _payload: &Value) -> Result<(), PluginError> {
        Ok(())
    }

    fn dispatch_transform(&self, _event: &str, payload: Value) -> Result<Value, PluginError> {
        Ok(payload)
    }

    fn dispatch_predicate(&self, _event: &str, _payload: &Value) -> Result<bool, PluginError> {
        Ok(false)
    }

    fn dispatch_session_op(
        &self,
        _event: &str,
        _target: &str,
    ) -> Result<SessionOpDecision, PluginError> {
        Ok(SessionOpDecision::Proceed)
    }

    fn take_mcp_restarts(&self) -> Vec<String> {
        PluginRuntime::take_mcp_restarts(self)
    }

    fn take_pending_messages(&self) -> Vec<PendingMessage> {
        PluginRuntime::take_pending_messages(self)
    }

    fn queue_message(&self, message: PendingMessage) {
        lock(&self.shared_pending_messages()).push((None, message));
    }

    fn take_pending_session_ops(&self) -> Vec<PendingSessionOp> {
        PluginRuntime::take_pending_session_ops(self)
    }

    fn take_pending_session_ops_for(&self, session: SessionId) -> Vec<PendingSessionOp> {
        PluginRuntime::take_pending_session_ops_for(self, session)
    }

    fn sink(&self) -> SharedHostLog {
        PluginRuntime::sink(self)
    }
}
