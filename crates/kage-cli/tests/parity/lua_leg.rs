//! The Lua leg: the case fixture through a real plugin runtime with the
//! injected clock and entropy, loaded from its fixture directory into
//! isolated in-process state paths, invoked at its entry command.

use std::path::PathBuf;
use std::sync::{Arc, Mutex};

use kage_plugin::{HostLog, LogLevel, PluginRuntime, SharedHostLog};
use serde::{Deserialize, Serialize};

use crate::clock;
use crate::manifest::{self, Case};

/// The outcome the Lua leg observed for one case.
#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
pub struct LuaOutcome {
    /// Plain text the entry command returned.
    pub text: String,
    /// Structured payload the entry command returned, null when it
    /// returned none.
    pub structured: serde_json::Value,
    /// Notifications the fixture emitted, in order.
    pub notifies: Vec<String>,
    /// Log lines the fixture emitted, as level and message.
    pub logs: Vec<(String, String)>,
    /// Messages the fixture queued for the host.
    pub messages: Vec<String>,
    /// Session operations the fixture queued, as host payloads.
    pub session_ops: Vec<serde_json::Value>,
}

/// What the recording sink collected.
#[derive(Clone, Default)]
struct Recording(Arc<Mutex<RecordingInner>>);

#[derive(Clone, Default)]
struct RecordingInner {
    notifies: Vec<String>,
    logs: Vec<(String, String)>,
}

impl HostLog for Recording {
    fn notify(&mut self, message: &str) {
        self.0
            .lock()
            .expect("lua recording")
            .notifies
            .push(message.to_owned());
    }

    fn log(&mut self, level: LogLevel, message: &str) {
        self.0
            .lock()
            .expect("lua recording")
            .logs
            .push((format!("{level:?}"), message.to_owned()));
    }
}

/// Build the recording sink pair: the readable handle and the sink for
/// the runtime builder.
fn shared_sink() -> (Recording, SharedHostLog) {
    let recording = Recording::default();
    let sink: SharedHostLog = Arc::new(Mutex::new(Box::new(recording.clone())));
    (recording, sink)
}

/// Run the Lua leg of `case` in a fresh isolated runtime and return the
/// observed outcome.
///
/// # Errors
///
/// Returns a case-named error for any isolation, load or invocation
/// failure.
pub fn run_case(case: &Case) -> Result<LuaOutcome, String> {
    let case_name = case.name.as_str();
    let dir = tempfile::tempdir().map_err(|e| format!("case {case_name}: tempdir: {e}"))?;
    let (recording, sink) = shared_sink();
    let runtime = PluginRuntime::builder()
        .sink(sink)
        .workdir(dir.path().to_path_buf())
        .state_dir(Some(dir.path().join("state").join("plugin-state")))
        .build()
        .map_err(|e| format!("case {case_name}: plugin runtime: {e}"))?;
    clock::install_overrides(&runtime, &case.inputs)?;
    kage_plugin::load_dir(&lua_fixture_dir(case), &runtime)
        .map_err(|e| format!("case {case_name}: lua fixture load: {e}"))?;
    let command = runtime
        .registered_commands()
        .into_iter()
        .find(|command| command.name() == case.lua_command)
        .ok_or_else(|| {
            format!(
                "case {case_name}: the lua fixture registers no command {}",
                case.lua_command
            )
        })?;
    let output = command
        .invoke(&manifest::hook_input(case), &serde_json::json!(null))
        .map_err(|e| format!("case {case_name}: lua command invoke: {e}"))?;
    let inner = Clone::clone(&*recording.0.lock().expect("lua recording"));
    Ok(LuaOutcome {
        text: output.text,
        structured: output.structured.unwrap_or(serde_json::Value::Null),
        notifies: inner.notifies,
        logs: inner.logs,
        messages: runtime
            .take_pending_messages()
            .into_iter()
            .map(|message| message.text)
            .collect(),
        session_ops: runtime
            .take_pending_session_ops()
            .into_iter()
            .map(session_op_payload)
            .collect(),
    })
}

/// The host payload of one queued session operation.
fn session_op_payload(op: kage_plugin::PendingSessionOp) -> serde_json::Value {
    match op {
        kage_plugin::PendingSessionOp::AppendCustom { kind, data } => serde_json::json!({
            "append_custom": { "kind": kind, "data": data },
        }),
        kage_plugin::PendingSessionOp::SetLabel { anchor, text } => serde_json::json!({
            "set_label": { "anchor": anchor, "text": text },
        }),
    }
}

/// The fixture directory the Lua leg loads for `case`.
#[must_use]
fn lua_fixture_dir(case: &Case) -> PathBuf {
    manifest::fixture_dir(case).join("lua")
}
