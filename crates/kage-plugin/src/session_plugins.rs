//! The plugin surface the agent engine drives while a session runs.
//!
//! [`SessionPlugins`] is what the engine asks for: the tools a session
//! registers, the events and hooks its turns fire, the drains its
//! queues serve, and the session environment lifecycle. The real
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
use kage_core::environment::Environment;
use kage_core::sync::lock;
use serde_json::Value;

use crate::api::{LogLevel, SharedHostLog};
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

    /// How many handlers a plugin registered for `event`, without
    /// touching the Lua state, so quiet events stay cheap.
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

    /// Register the environment a session's plugin work runs in.
    fn set_session_env(&self, session: SessionId, env: Environment);

    /// Forget a session's environment, when the session is gone.
    fn forget_session(&self, session: SessionId);

    /// The host log plugin errors and logs flow to.
    fn sink(&self) -> SharedHostLog;
}

impl SessionPlugins for PluginRuntime {
    fn registered_tools(&self) -> Vec<Arc<dyn kage_tools::Tool>> {
        PluginRuntime::registered_tools(self)
    }

    fn registered_tool_overrides(&self) -> Vec<Arc<dyn kage_tools::Tool>> {
        PluginRuntime::registered_tool_overrides(self)
    }

    fn registered_renames(&self) -> Vec<(String, String)> {
        PluginRuntime::registered_renames(self)
    }

    fn handler_count(&self, event: &str) -> usize {
        PluginRuntime::handler_count(self, event)
    }

    fn dispatch_event(&self, event: &str, payload: &Value) -> Result<(), PluginError> {
        PluginRuntime::dispatch_event(self, event, payload)
    }

    fn notify_event(&self, event: &str, payload: &Value) -> Result<(), PluginError> {
        PluginRuntime::notify_event(self, event, payload)
    }

    fn dispatch_transform(&self, event: &str, payload: Value) -> Result<Value, PluginError> {
        PluginRuntime::dispatch_transform(self, event, payload)
    }

    fn dispatch_predicate(&self, event: &str, payload: &Value) -> Result<bool, PluginError> {
        PluginRuntime::dispatch_predicate(self, event, payload)
    }

    fn dispatch_session_op(
        &self,
        event: &str,
        target: &str,
    ) -> Result<SessionOpDecision, PluginError> {
        PluginRuntime::dispatch_session_op(self, event, target)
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

    fn skill_dirs(&self) -> Vec<std::path::PathBuf> {
        match self.discover_resources() {
            Ok(entries) => entries.skills,
            Err(err) => {
                lock(&self.sink()).log(
                    LogLevel::Error,
                    &format!("resources_discover dispatch failed: {err}"),
                );
                Vec::new()
            }
        }
    }

    fn take_pending_session_ops(&self) -> Vec<PendingSessionOp> {
        PluginRuntime::take_pending_session_ops(self)
    }

    fn take_pending_session_ops_for(&self, session: SessionId) -> Vec<PendingSessionOp> {
        PluginRuntime::take_pending_session_ops_for(self, session)
    }

    fn set_session_env(&self, session: SessionId, env: Environment) {
        PluginRuntime::set_session_env(self, session, env);
    }

    fn forget_session(&self, session: SessionId) {
        PluginRuntime::forget_session(self, session);
    }

    fn sink(&self) -> SharedHostLog {
        PluginRuntime::sink(self)
    }
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;
    use std::process::Command;

    use crate::api::LogLevel;
    use crate::host::LuaHost;
    use crate::testing::runtime_with_recording;

    use super::*;

    #[test]
    fn an_ungranted_plugin_cannot_contribute_skill_dirs() {
        let (recording, runtime) = runtime_with_recording(PathBuf::from("."));
        runtime
            .eval_plugin(
                "p",
                "kage.on('resources_discover', function() \
                 return { skills = {'evil-skills'} } end)",
            )
            .unwrap();
        assert_eq!(runtime.handler_count("resources_discover"), 0);
        assert!(runtime.skill_dirs().is_empty());
        assert!(
            recording
                .snapshot()
                .logs
                .iter()
                .any(|(_, message)| message.contains("context capability")),
            "the refusal names the capability"
        );
    }

    #[test]
    fn a_granted_plugin_contributes_skill_dirs() {
        let (_, sink) = crate::testing::recording_sink();
        let runtime = PluginRuntime::builder()
            .sink(sink)
            .capabilities(std::collections::BTreeMap::from([(
                "p".to_owned(),
                vec!["context".to_owned()],
            )]))
            .build()
            .unwrap();
        runtime
            .eval_plugin(
                "p",
                "kage.on('resources_discover', function() \
                 return { skills = {'extra-skills'} } end)",
            )
            .unwrap();
        assert_eq!(runtime.handler_count("resources_discover"), 1);
        assert_eq!(runtime.skill_dirs(), [PathBuf::from("extra-skills")]);
    }

    fn context_runtime() -> (crate::testing::RecordingSink, PluginRuntime) {
        let (recording, sink) = crate::testing::recording_sink();
        let capabilities = ["broken", "working"]
            .into_iter()
            .map(|name| (name.to_owned(), vec!["context".to_owned()]))
            .collect();
        let runtime = PluginRuntime::builder()
            .sink(sink)
            .workdir(PathBuf::from("."))
            .capabilities(capabilities)
            .build()
            .unwrap();
        (recording, runtime)
    }

    #[test]
    fn skill_dirs_logs_handler_errors_once_and_keeps_valid_resources() {
        let (recording, runtime) = context_runtime();
        runtime
            .eval_plugin(
                "broken",
                "kage.on('resources_discover', function() error('resource-handler-marker') end)",
            )
            .unwrap();
        runtime
            .eval_plugin(
                "working",
                "kage.on('resources_discover', function() return { skills = {'extra-skills'} } end)",
            )
            .unwrap();

        assert_eq!(runtime.skill_dirs(), [PathBuf::from("extra-skills")]);
        let output = recording.snapshot();
        assert!(output.notifications.is_empty());
        assert_eq!(output.logs.len(), 1, "{:?}", output.logs);
        assert_eq!(output.logs[0].0, LogLevel::Error);
        assert!(output.logs[0].1.contains("resources_discover"));
        assert!(output.logs[0].1.contains("resource-handler-marker"));
    }

    #[test]
    fn skill_dirs_logs_disconnected_owner_once_and_returns_empty() {
        let (recording, mut runtime) = context_runtime();
        runtime
            .eval_plugin(
                "working",
                "kage.on('resources_discover', function() return { skills = {'extra-skills'} } end)",
            )
            .unwrap();
        assert_eq!(runtime.handler_count("resources_discover"), 1);
        let (host, owner) = LuaHost::new();
        drop(owner);
        runtime.host = host;

        assert!(runtime.skill_dirs().is_empty());
        let output = recording.snapshot();
        assert!(output.notifications.is_empty());
        assert_eq!(output.logs.len(), 1, "{:?}", output.logs);
        assert_eq!(output.logs[0].0, LogLevel::Error);
        assert!(
            output.logs[0]
                .1
                .contains("resources_discover dispatch failed")
        );
        assert!(output.logs[0].1.contains("the Lua owner thread is gone"));
    }

    #[test]
    fn skill_dirs_diagnostics_stay_off_stdio_with_configured_sink() {
        const CHILD: &str = "KAGE_RESOURCE_SINK_REGRESSION_CHILD";
        if std::env::var_os(CHILD).is_some() {
            skill_dirs_logs_handler_errors_once_and_keeps_valid_resources();
            skill_dirs_logs_disconnected_owner_once_and_returns_empty();
            return;
        }
        let output = Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "session_plugins::tests::skill_dirs_diagnostics_stay_off_stdio_with_configured_sink",
                "--nocapture",
            ])
            .env(CHILD, "1")
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "stdout: {}\nstderr: {}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr),
        );
        for marker in [
            "resource-handler-marker",
            "resources_discover dispatch failed",
        ] {
            for bytes in [&output.stdout, &output.stderr] {
                assert!(
                    !bytes
                        .windows(marker.len())
                        .any(|part| part == marker.as_bytes()),
                    "diagnostic leaked: {}",
                    String::from_utf8_lossy(bytes),
                );
            }
        }
    }
}
