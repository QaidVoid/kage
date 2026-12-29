//! The plugin surface the agent engine drives while a session runs.
//!
//! [`SessionPlugins`] is what the engine asks for: the tools a session
//! registers, the events and hooks its turns fire, and the drains its
//! queues serve. [`PluginRuntime`] implements it over the packages of a
//! project.
//!
//! [`crate::Invocation::current`] names the session the calling thread
//! drives. `take_mcp_restarts` and `take_pending_messages` serve that
//! session, `take_pending_session_ops_for` the session it names plus the
//! operations without one, and `take_pending_session_ops` everything,
//! which the engine only calls when no session is in scope.

use std::path::PathBuf;
use std::sync::Arc;

use kage_core::SessionId;
use kage_core::sync::lock;
use serde_json::Value;

use crate::api::SharedHostLog;
use crate::error::PluginError;
use crate::events::SessionOpDecision;
use crate::host::PackageHost;
use crate::invocation::Invocation;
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
    fn skill_dirs(&self) -> Vec<PathBuf> {
        Vec::new()
    }

    /// Drain the steering and follow-up messages plugins queued in
    /// this invocation.
    fn take_pending_messages(&self) -> Vec<PendingMessage>;

    /// Queue a steering message for the next loop pass of `session`.
    fn queue_message(&self, session: SessionId, message: PendingMessage);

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
        self.packages()
            .map(|host| host.tools(false))
            .unwrap_or_default()
    }

    fn registered_tool_overrides(&self) -> Vec<Arc<dyn kage_tools::Tool>> {
        self.packages()
            .map(|host| host.tools(true))
            .unwrap_or_default()
    }

    fn registered_renames(&self) -> Vec<(String, String)> {
        Vec::new()
    }

    fn handler_count(&self, event: &str) -> usize {
        self.packages()
            .map_or(0, |packages| packages.handler_count(event))
    }

    fn dispatch_event(&self, event: &str, payload: &Value) -> Result<(), PluginError> {
        self.notify_event(event, payload)
    }

    fn notify_event(&self, event: &str, payload: &Value) -> Result<(), PluginError> {
        if let Some(packages) = self.packages() {
            packages.notify(event, payload, Invocation::current().session);
        }
        Ok(())
    }

    fn dispatch_transform(&self, event: &str, payload: Value) -> Result<Value, PluginError> {
        Ok(match self.packages() {
            Some(packages) => packages.transform(event, payload),
            None => payload,
        })
    }

    fn dispatch_predicate(&self, event: &str, payload: &Value) -> Result<bool, PluginError> {
        Ok(self.packages().is_some_and(|packages| {
            let decision = packages.decide(event, &payload.to_string());
            matches!(decision, SessionOpDecision::Cancel { .. })
        }))
    }

    fn dispatch_session_op(
        &self,
        event: &str,
        target: &str,
    ) -> Result<SessionOpDecision, PluginError> {
        Ok(match self.packages() {
            Some(packages) => packages.decide(event, target),
            None => SessionOpDecision::Proceed,
        })
    }

    fn skill_dirs(&self) -> Vec<PathBuf> {
        self.packages()
            .map(PackageHost::skill_dirs)
            .unwrap_or_default()
    }

    fn take_mcp_restarts(&self) -> Vec<String> {
        PluginRuntime::take_mcp_restarts(self)
    }

    fn take_pending_messages(&self) -> Vec<PendingMessage> {
        PluginRuntime::take_pending_messages(self)
    }

    fn queue_message(&self, session: SessionId, message: PendingMessage) {
        lock(&self.shared_pending_messages()).push((Some(session), message));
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
