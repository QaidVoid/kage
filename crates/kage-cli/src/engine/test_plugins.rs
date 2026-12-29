//! A scripted [`SessionPlugins`] for tests of what the engine and the
//! host do with a session's plugins.

use std::sync::{Arc, Mutex};

use kage_core::SessionId;
use kage_core::sync::lock;
use kage_plugin::session_plugins::SessionPlugins;
use kage_plugin::{
    PendingMessage, PendingSessionOp, PluginError, PluginRuntime, SessionOpDecision, SharedHostLog,
};
use kage_tools::{Tool, ToolContext, ToolError};
use serde_json::Value;

/// Decides a session operation from its event and target.
type SessionOpHook = Box<dyn Fn(&str, &str) -> SessionOpDecision + Send + Sync>;

/// Plugins that answer with what a test put in the fields.
#[derive(Default)]
pub(crate) struct TestPlugins {
    /// Tools the plugins register.
    pub(crate) tools: Vec<Arc<dyn Tool>>,
    /// Tools the plugins register as overrides.
    pub(crate) overrides: Vec<Arc<dyn Tool>>,
    /// Renames as `(from, to)` pairs.
    pub(crate) renames: Vec<(String, String)>,
    /// The session operation handler, set late when a test only knows its
    /// targets once the session ran.
    pub(crate) session_op: Mutex<Option<SessionOpHook>>,
    /// An entry kind to append whenever the event fires.
    pub(crate) append_on: Option<(&'static str, &'static str)>,
    /// Every event fired, in order.
    pub(crate) events: Mutex<Vec<(String, Value)>>,
    /// Holds the queues and the log.
    pub(crate) runtime: PluginRuntime,
}

impl TestPlugins {
    /// Plugins whose session operations `hook` decides.
    pub(crate) fn deciding(
        hook: impl Fn(&str, &str) -> SessionOpDecision + Send + Sync + 'static,
    ) -> Arc<Self> {
        let plugins = Self::default();
        plugins.decide(hook);
        Arc::new(plugins)
    }

    /// Replaces the session operation handler.
    pub(crate) fn decide(
        &self,
        hook: impl Fn(&str, &str) -> SessionOpDecision + Send + Sync + 'static,
    ) {
        *lock(&self.session_op) = Some(Box::new(hook));
    }

    /// Queues a session operation the way work outside any session does.
    pub(crate) fn queue_op(&self, op: PendingSessionOp) {
        lock(&self.runtime.shared_session_ops()).push((None, op));
    }

    fn fire(&self, event: &str, payload: &Value) {
        lock(&self.events).push((event.to_owned(), payload.clone()));
        if let Some((on, kind)) = self.append_on
            && on == event
        {
            let session = kage_plugin::Invocation::current().session;
            lock(&self.runtime.shared_session_ops()).push((
                session,
                PendingSessionOp::AppendCustom {
                    kind: kind.to_owned(),
                    data: Value::Null,
                },
            ));
        }
    }
}

impl SessionPlugins for TestPlugins {
    fn registered_tools(&self) -> Vec<Arc<dyn Tool>> {
        self.tools.clone()
    }

    fn registered_tool_overrides(&self) -> Vec<Arc<dyn Tool>> {
        self.overrides.clone()
    }

    fn registered_renames(&self) -> Vec<(String, String)> {
        self.renames.clone()
    }

    fn handler_count(&self, event: &str) -> usize {
        usize::from(self.append_on.is_some_and(|(on, _)| on == event))
    }

    fn dispatch_event(&self, event: &str, payload: &Value) -> Result<(), PluginError> {
        self.fire(event, payload);
        Ok(())
    }

    fn notify_event(&self, event: &str, payload: &Value) -> Result<(), PluginError> {
        self.fire(event, payload);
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
        event: &str,
        target: &str,
    ) -> Result<SessionOpDecision, PluginError> {
        Ok(lock(&self.session_op)
            .as_ref()
            .map_or(SessionOpDecision::Proceed, |hook| hook(event, target)))
    }

    fn take_mcp_restarts(&self) -> Vec<String> {
        SessionPlugins::take_mcp_restarts(&self.runtime)
    }

    fn take_pending_messages(&self) -> Vec<PendingMessage> {
        SessionPlugins::take_pending_messages(&self.runtime)
    }

    fn queue_message(&self, session: SessionId, message: PendingMessage) {
        SessionPlugins::queue_message(&self.runtime, session, message);
    }

    fn take_pending_session_ops(&self) -> Vec<PendingSessionOp> {
        self.runtime.take_pending_session_ops()
    }

    fn take_pending_session_ops_for(&self, session: SessionId) -> Vec<PendingSessionOp> {
        self.runtime.take_pending_session_ops_for(session)
    }

    fn sink(&self) -> SharedHostLog {
        self.runtime.sink()
    }
}

/// A plugin tool that answers `x` under any name.
#[derive(Debug)]
pub(crate) struct PluginTool(pub(crate) &'static str);

impl PluginTool {
    /// The tool called `name`.
    pub(crate) fn named(name: &'static str) -> Arc<dyn Tool> {
        Arc::new(Self(name))
    }
}

impl Tool for PluginTool {
    fn name(&self) -> &str {
        self.0
    }

    fn description(&self) -> &'static str {
        "plugin"
    }

    fn schema(&self) -> Value {
        serde_json::json!({ "type": "object" })
    }

    fn risk(&self) -> kage_core::Risk {
        kage_core::Risk::Read
    }

    fn execute(
        &self,
        _input: Value,
        _cx: &ToolContext<'_>,
    ) -> Result<kage_core::ToolOutput, ToolError> {
        Ok(kage_core::ToolOutput {
            text: "x".to_owned(),
            ..kage_core::ToolOutput::default()
        })
    }
}
