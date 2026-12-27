//! The Lua leg: the case fixture through a real plugin runtime with the
//! injected clock and entropy, loaded from its fixture directory into
//! isolated in-process state paths, invoked at its entry command, and
//! held against the surfaces the manifest asks the leg to capture.

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use kage_core::SessionId;
use kage_core::keymap::{Lookup, Mapping, Mode, Rhs, display_keys, parse_keys};
use kage_core::options::{OptionSource, OptionValue};
use kage_core::sync::lock;
use kage_plugin::{
    ChromeLine, DiscoveryEntries, HostLog, Invocation, LogLevel, PluginRuntime, SharedHostLog,
};
use serde::{Deserialize, Serialize};

use crate::clock;
use crate::manifest::{self, Case};

/// The session context the harness hands every entry command. The fixed
/// working directory keeps the recorded outcomes deterministic.
fn session_context() -> serde_json::Value {
    serde_json::json!({ "cwd": "/parity/session" })
}

/// The outcome the Lua leg observed for one case.
#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
pub struct LuaOutcome {
    /// Plain text the entry command returned.
    pub text: String,
    /// Structured payload the entry command returned, null when it
    /// returned none.
    pub structured: serde_json::Value,
    /// Whether the entry command reported failure.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub is_error: bool,
    /// Notifications the fixture emitted, in order.
    pub notifies: Vec<String>,
    /// Log lines the fixture emitted, as level and message.
    pub logs: Vec<(String, String)>,
    /// Messages the fixture queued for the host.
    pub messages: Vec<String>,
    /// Session operations the fixture queued, as host payloads.
    pub session_ops: Vec<serde_json::Value>,
    /// The session effects the choreography performed through the
    /// harness's host model, one row per effect, in order. The rows
    /// mirror the Stav leg's recorded session host.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub session: Vec<serde_json::Value>,
    /// Captured command registrations, when the case asks for them.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub commands: Vec<serde_json::Value>,
    /// Captured keymap mappings of the probed keys, when the case
    /// names keys, or every entry for `keymap-all`.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub keymap: Vec<serde_json::Value>,
    /// Captured terminal-input hook verdicts, when the case names
    /// events or asks for the hook capture.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub hooks: Vec<serde_json::Value>,
    /// Observed outcome of every hook fire, when the case names hook
    /// fires.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub fires: Vec<serde_json::Value>,
    /// The rendering of every block probe, when the case names
    /// projection probes. Skips the revoked probe: the Lua renderer
    /// cannot revoke a grant in place.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub renderings: Vec<serde_json::Value>,
    /// The host-visible order the timer choreography produced: one
    /// entry per queued job label and per timer callback note, in the
    /// order the owner loop performed them.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub traces: Vec<String>,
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
    let plugins = manifest::lua_plugins_dir(case);
    let user = manifest::lua_user_dir(case);
    let bindings = manifest::fixture_dir(case).join("keybindings.json");
    let runtime = build_runtime(case, dir.path(), &user, &bindings, sink)?;
    clock::install_overrides(&runtime, &case.inputs)?;
    load_fixture(case, &runtime, &plugins)?;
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
    let input = if case.args.is_empty() {
        manifest::hook_input(case)
    } else {
        case.args.clone()
    };
    let queue_gate = !case.queued.is_empty();
    if queue_gate {
        hold_queue_gate(case_name, &runtime)?;
    }
    let output = command
        .invoke(&input, &session_context())
        .map_err(|e| format!("case {case_name}: lua command invoke: {e}"))?;
    let mut traces = Vec::new();
    if !case.timer.is_empty() && !case.timer.starts_with("session-") {
        traces = run_timer_case(case, &runtime, &recording)?;
    }
    let session = if case.timer.starts_with("session-") {
        run_session_case(case, &runtime, &recording)?
    } else {
        Vec::new()
    };
    settle_plugin(case, &runtime)?;
    let mut structured = output.structured.clone().unwrap_or(serde_json::Value::Null);
    if case.capture.iter().any(|token| token == "actions") {
        // The read-only surface lives on the shared `kage` table; a
        // plugin handler sees a private writable copy.
        let readonly = kage_plugin::api::lua_to_json(
            runtime
                .eval("return not pcall(function() kage.action.Bogus = 1 end)")
                .map_err(|e| format!("case {case_name}: shared surface probe: {e}"))?,
        )
        .map_err(|e| format!("case {case_name}: shared surface probe: {e}"))?;
        structured["readonly"] = readonly;
    }
    if case.lua_reload {
        runtime
            .reload_dir(&lua_fixture_dir(case))
            .map_err(|e| format!("case {case_name}: lua fixture reload: {e}"))?;
    }
    let feeds = capture_feeds(case, &runtime, &recording)?;
    // Freeze the recording after the events feed so warnings the hooks
    // raise during it land in the frozen logs.
    let inner = Clone::clone(&*recording.0.lock().expect("lua recording"));
    Ok(LuaOutcome {
        text: output.text,
        structured,
        is_error: output.is_error,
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
        session,
        commands: feeds.commands,
        keymap: feeds.keymap,
        hooks: feeds.hooks,
        fires: feeds.fires,
        renderings: feeds.renderings,
        traces,
    })
}

/// The captured feeds of `case`, each populated when the case asks
/// for it.
struct Feeds {
    commands: Vec<serde_json::Value>,
    keymap: Vec<serde_json::Value>,
    hooks: Vec<serde_json::Value>,
    fires: Vec<serde_json::Value>,
    renderings: Vec<serde_json::Value>,
}

/// Collect the feeds of `case` after the entry work: the registered
/// commands, the keymap rows, the terminal-hook verdicts, the hook
/// fires (hooks, message deltas, queued notifications) and the
/// projection renderings.
fn capture_feeds(
    case: &Case,
    runtime: &PluginRuntime,
    recording: &Recording,
) -> Result<Feeds, String> {
    let mut commands = Vec::new();
    if case.capture.iter().any(|token| token == "commands") {
        commands = capture_commands(runtime);
    }
    let mut keymap = Vec::new();
    if case.capture.iter().any(|token| token == "keymap-all") {
        keymap = capture_keymap_all(runtime);
    } else if !case.keys.is_empty() {
        keymap = capture_probes(case, runtime);
    }
    let mut hooks = Vec::new();
    if !case.events.is_empty() {
        hooks = feed_events(case, runtime);
    }
    if case.capture.iter().any(|token| token == "hooks") {
        hooks.push(serde_json::json!({
            "remaining": runtime.registered_terminal_hooks().len(),
        }));
    }
    let mut fires = Vec::new();
    if !case.hook_fires.is_empty() {
        fires = run_hook_fires(case, runtime, recording)?;
    }
    if !case.message_deltas.is_empty() {
        fires.extend(run_message_deltas(case, runtime, recording)?);
    }
    if !case.queued.is_empty() {
        fires.extend(run_queued(case, runtime, recording)?);
    }
    let renderings = run_projection_probes(case, runtime)?;
    Ok(Feeds {
        commands,
        keymap,
        hooks,
        fires,
        renderings,
    })
}

/// Run the timer choreography of `case` through the runtime: the
/// fixture arms its timer at the entry command, the leg queues the
/// host jobs the manifest's shape pins, and the pumps plus the
/// notification waits below track the owner loop as it interleaves
/// the queued jobs with the timer passes.
fn run_timer_case(
    case: &Case,
    runtime: &PluginRuntime,
    recording: &Recording,
) -> Result<Vec<String>, String> {
    let case_name = case.name.as_str();
    let queue = |label: &str| -> Result<(), String> {
        let payload = serde_json::json!({ "label": label });
        Invocation::default()
            .scope(|| runtime.notify_event("turn_end", &payload))
            .map_err(|e| format!("case {case_name}: queue {label}: {e}"))
    };
    let pump = || -> Result<(), String> {
        runtime
            .eval("return 1")
            .map(|_| ())
            .map_err(|e| format!("case {case_name}: pump: {e}"))
    };
    match case.timer.as_str() {
        "nested-schedule" => {
            // The tick is a one-shot 50 ms out. The first job is
            // pumped through long before it, the leg waits for the
            // nested one-shot the tick schedules, and only then
            // queues the job that runs last.
            queue("job1")?;
            pump()?;
            wait_notify(case_name, recording, 2)?;
            queue("job2")?;
            pump()?;
        }
        "self-reschedule" => {
            // Each job is pumped through its own turn relative to the
            // ticks: the leg queues job1, waits for the first tick,
            // then queues job2 and job3 with no tick between them,
            // waits out the second tick and only then queues job4, so
            // the frozen trace pins each tick landing strictly between
            // queued jobs. `stop` cancels the timer before a third
            // tick can fire.
            queue("job1")?;
            pump()?;
            wait_notify(case_name, recording, 2)?;
            queue("job2")?;
            pump()?;
            queue("job3")?;
            pump()?;
            wait_notify(case_name, recording, 5)?;
            queue("job4")?;
            pump()?;
            runtime
                .eval_plugin("main", "return stop()")
                .map_err(|e| format!("case {case_name}: stop: {e}"))?;
        }
        other => {
            return Err(format!("case {case_name}: unknown timer case {other}"));
        }
    }
    Ok(recording.0.lock().expect("lua recording").notifies.clone())
}

/// The session-effect choreographies. The fixture schedules one
/// callback per session request and notifies when it lands; the
/// harness waits each notification out, drains the single-slot
/// request the callback queued, consults the same guards the engine's
/// switch and fork paths consult, and freezes one row per effect. The
/// rows mirror the Stav leg's recorded session host.
fn run_session_case(
    case: &Case,
    runtime: &PluginRuntime,
    recording: &Recording,
) -> Result<Vec<serde_json::Value>, String> {
    match case.timer.as_str() {
        "session-fork-vs-fork-to" => session_fork_vs_fork_to_rows(case, runtime, recording),
        "session-automatic-writes" => session_automatic_write_rows(case, runtime, recording),
        "session-guard-redirect" => session_guard_redirect_rows(case, runtime, recording),
        other => Err(format!("case {}: unknown session case {other}", case.name)),
    }
}

/// The fork-versus-fork_to choreography: one callback forks and one
/// queues a `PendingFork`, the frozen rows confirm the fork and the
/// queued `fork_to` request.
fn session_fork_vs_fork_to_rows(
    case: &Case,
    runtime: &PluginRuntime,
    recording: &Recording,
) -> Result<Vec<serde_json::Value>, String> {
    let case_name = case.name.as_str();
    pump_runtime(case_name, runtime)?;
    wait_notify(case_name, recording, 1)?;
    let at = runtime
        .take_fork_request()
        .ok_or_else(|| format!("case {case_name}: the fixture queued no fork"))?;
    let mut rows = vec![serde_json::json!({ "action": "fork", "at": at, "outcome": "ok" })];
    wait_notify(case_name, recording, 2)?;
    match runtime.take_switch_request() {
        Some(kage_plugin::SwitchTarget::PendingFork(at)) => rows.push(serde_json::json!({
            "action": "fork_to",
            "at": at,
            "outcome": "ok",
            "note": "reseat",
        })),
        // The ungranted package has no `fork_to` at all: its call
        // raised and queued nothing, which is the frozen refusal.
        None => rows.push(serde_json::json!({
            "action": "fork_to",
            "outcome": "refused",
            "note": "needs the session_write capability",
        })),
        other => {
            return Err(format!(
                "case {case_name}: the fixture queued {other:?} where fork_to should be",
            ));
        }
    }
    Ok(rows)
}

/// Keep the owner loop schedulable while the leg drains it.
fn pump_runtime(case_name: &str, runtime: &PluginRuntime) -> Result<(), String> {
    runtime
        .eval("return 1")
        .map(|_| ())
        .map_err(|e| format!("case {case_name}: pump: {e}"))
}

/// The engine's veto pass bound: one pass over the original target
/// plus fresh passes over patched targets.
const VETO_PASSES: usize = 4;

/// What one guard consult ended with, run the way the engine's veto
/// pass loop runs it: a cancel wins at once, a patch re-consults the
/// fresh target as a fresh pass, and a veto that keeps patching past
/// [`VETO_PASSES`] refuses with the engine's wording.
struct GuardVerdict {
    /// The target the guards settled on.
    target: String,
    /// The first patch the loop saw, for the row note.
    patch: Option<String>,
    /// The refusal note when the consult refused.
    refused: Option<String>,
}

impl GuardVerdict {
    /// Whether the consult ended in a proceed.
    fn proceeded(&self) -> bool {
        self.refused.is_none()
    }
}

/// Consult `event`'s guards over `target` through `runtime`.
fn vetted_guard(
    case_name: &str,
    runtime: &PluginRuntime,
    event: &str,
    target: &str,
) -> Result<GuardVerdict, String> {
    use kage_plugin::events::SessionOpDecision as Decision;

    let mut current = target.to_owned();
    let mut patch = None;
    let mut last_patcher = None;
    for _ in 0..VETO_PASSES {
        match runtime.dispatch_session_op(event, &current) {
            Ok(Decision::Proceed) => {
                return Ok(GuardVerdict {
                    target: current,
                    patch,
                    refused: None,
                });
            }
            Ok(Decision::Cancel { reason, owner }) => {
                let note = match owner {
                    Some(owner) => format!("refused by {owner}: {reason}"),
                    None => format!("refused: {reason}"),
                };
                return Ok(GuardVerdict {
                    target: current,
                    patch,
                    refused: Some(note),
                });
            }
            Ok(Decision::Patch {
                target: next,
                owner,
            }) => {
                if patch.is_none() {
                    patch = Some(next.clone());
                }
                current = next;
                last_patcher = owner;
            }
            Err(err) => return Err(format!("case {case_name}: guard dispatch: {err}")),
        }
    }
    Ok(GuardVerdict {
        target: current,
        patch,
        refused: Some(match last_patcher {
            Some(owner) => {
                format!("refused by {owner}: the veto kept patching across {VETO_PASSES} passes")
            }
            None => format!("refused: the veto kept patching across {VETO_PASSES} passes"),
        }),
    })
}

/// The automatic-writes drain: the arm armed one deferred callback
/// and the callback, invoked with no command, queued everything, so
/// after the pump and its notification the rows are the drained ops
/// and messages in order.
fn session_automatic_write_rows(
    case: &Case,
    runtime: &PluginRuntime,
    recording: &Recording,
) -> Result<Vec<serde_json::Value>, String> {
    let case_name = case.name.as_str();
    pump_runtime(case_name, runtime)?;
    wait_notify(case_name, recording, 1)?;
    let mut rows = Vec::new();
    for op in runtime.take_pending_session_ops() {
        match op {
            kage_plugin::PendingSessionOp::AppendCustom { kind, data } => {
                rows.push(serde_json::json!({
                    "action": "append",
                    "kind": kind,
                    "data": data,
                    "outcome": "ok",
                }));
            }
            kage_plugin::PendingSessionOp::SetLabel { anchor, text } => {
                rows.push(serde_json::json!({
                    "action": "label",
                    "at": anchor,
                    "text": text,
                    "outcome": "ok",
                }));
            }
        }
    }
    for message in runtime.take_pending_messages() {
        rows.push(serde_json::json!({
            "action": "send",
            "text": message.text,
            "outcome": "ok",
        }));
    }
    Ok(rows)
}

/// The guard-and-redirect choreography: each callback queues one
/// switch or `fork_to` request, the leg consults the same guard point
/// the engine consults, looping patches the way the engine's veto
/// pass loop does and running a `fork_to` reseat through the switch
/// guards like the engine's reseat, and the frozen row carries the
/// decision.
fn session_guard_redirect_rows(
    case: &Case,
    runtime: &PluginRuntime,
    recording: &Recording,
) -> Result<Vec<serde_json::Value>, String> {
    let case_name = case.name.as_str();
    pump_runtime(case_name, runtime)?;
    let mut rows = Vec::new();
    for step in 1..=3usize {
        wait_notify(case_name, recording, step)?;
        let request = runtime
            .take_switch_request()
            .ok_or_else(|| format!("case {case_name}: step {step} queued no session request"))?;
        let (action, event, target, reseat) = match request {
            kage_plugin::SwitchTarget::Session(target) => {
                ("switch", "session_before_switch", target, false)
            }
            kage_plugin::SwitchTarget::PendingFork(at) => {
                ("fork_to", "session_before_fork", at, true)
            }
        };
        let verdict = vetted_guard(case_name, runtime, event, &target)?;
        if let Some(note) = &verdict.refused {
            rows.push(serde_json::json!({
                "action": action,
                "at": target,
                "outcome": "refused",
                "note": note,
            }));
            continue;
        }
        // A `fork_to`'s reseat is a second consult through the switch
        // guards, the way the engine's reseat runs. The model consults
        // the fork point the fork landed at, where the live engine
        // consults the child record's path. A refused reseat still
        // leaves the fork performed, so the row only loses the reseat
        // note.
        let reseat = reseat
            && vetted_guard(case_name, runtime, "session_before_switch", &verdict.target)?
                .proceeded();
        let mut parts = Vec::new();
        if let Some(to) = &verdict.patch {
            parts.push(format!("patched to {to}"));
        }
        if reseat {
            parts.push("reseat".to_owned());
        }
        let mut row = serde_json::json!({
            "action": action,
            "at": target,
            "outcome": "ok",
        });
        if !parts.is_empty() {
            row["note"] = parts.join(" ").into();
        }
        rows.push(row);
    }
    Ok(rows)
}

/// Block until the recording holds `count` notifications: the timer
/// passes the leg waits for are visible as notifications, so the
/// choreography tracks the owner loop instead of guessing deadlines.
fn wait_notify(case_name: &str, recording: &Recording, count: usize) -> Result<(), String> {
    let deadline = std::time::Instant::now() + Duration::from_secs(5);
    loop {
        let landed = recording.0.lock().expect("lua recording").notifies.len();
        if landed >= count {
            return Ok(());
        }
        if std::time::Instant::now() >= deadline {
            return Err(format!(
                "case {case_name}: only {landed} of {count} notifications landed"
            ));
        }
        std::thread::sleep(Duration::from_millis(2));
    }
}

/// The rendering of every block probe of `case`: the retained lines of
/// the first render and the immediate repaint, whether the host
/// failure marker is due (a settled render with no lines), and whether
/// the renderer was unregistered between the renders. The Lua renderer
/// cannot revoke a grant in place, so the revoked probe is stav-only
/// evidence.
fn run_projection_probes(
    case: &Case,
    runtime: &PluginRuntime,
) -> Result<Vec<serde_json::Value>, String> {
    let mut rows = Vec::new();
    for probe in case.projections.iter().filter(|p| !p.revoke) {
        let find = |runtime: &PluginRuntime| {
            runtime
                .registered_block_renderers()
                .into_iter()
                .find(|renderer| renderer.kind() == probe.kind)
        };
        let Some(renderer) = find(runtime) else {
            return Err(format!(
                "case {}: probe {}: no lua renderer registered",
                case.name, probe.kind
            ));
        };
        let mut payload = probe.payload.clone();
        if let Some(object) = payload.as_object_mut() {
            object.insert("width".into(), serde_json::json!(probe.width));
        }
        let lines = renderer.render(&payload).unwrap_or_default();
        let marker = lines.is_empty();
        if probe.unregister {
            runtime
                .eval(&format!(
                    "kage.register_block_renderer({}, nil)",
                    lua_str(&probe.kind)
                ))
                .map_err(|e| {
                    format!(
                        "case {}: probe {}: unregister eval: {e}",
                        case.name, probe.kind
                    )
                })?;
        }
        let next = find(runtime);
        let stopped = next.is_none();
        let again = next
            .map(|renderer| renderer.render(&payload).unwrap_or_default())
            .unwrap_or_default();
        rows.push(serde_json::json!({
            "kind": probe.kind,
            "lines": chrome_texts(&lines),
            "again": chrome_texts(&again),
            "marker": marker,
            "stopped": stopped,
        }));
    }
    Ok(rows)
}

/// The plain text of every rendered line: the spans joined in order.
fn chrome_texts(lines: &[ChromeLine]) -> Vec<String> {
    lines
        .iter()
        .map(|line| {
            line.spans
                .iter()
                .map(|span| span.text.as_str())
                .collect::<String>()
        })
        .collect()
}

/// A Lua string literal.
fn lua_str(value: &str) -> String {
    format!("\"{}\"", value.replace('\\', "\\\\").replace('"', "\\\""))
}

/// The shape of every registered command, in registration order.
fn capture_commands(runtime: &PluginRuntime) -> Vec<serde_json::Value> {
    runtime
        .registered_commands()
        .into_iter()
        .map(|command| {
            serde_json::json!({
                "name": command.name(),
                "description": command.description(),
                "aliases": command.aliases(),
                "args": command.args().iter().map(arg_shape).collect::<Vec<_>>(),
            })
        })
        .collect()
}

/// The declaration shape of one argument schema entry.
fn arg_shape(spec: &kage_plugin::commands::PluginArgSpec) -> serde_json::Value {
    use kage_plugin::commands::PluginArgSpec as Arg;
    match spec {
        Arg::Text {
            name,
            optional,
            hint,
        } => serde_json::json!({
            "name": name, "kind": "text", "values": [], "optional": optional, "hint": hint,
        }),
        Arg::Choice {
            name,
            values,
            optional,
        } => serde_json::json!({
            "name": name, "kind": "choice", "values": values, "optional": optional,
        }),
        Arg::Path { name, optional } => serde_json::json!({
            "name": name, "kind": "path", "values": [], "optional": optional,
        }),
        Arg::Session { name, optional } => serde_json::json!({
            "name": name, "kind": "session", "values": [], "optional": optional,
        }),
        Arg::Flag { name } => serde_json::json!({
            "name": name, "kind": "flag", "values": [], "optional": false,
        }),
    }
}

/// Every keymap entry, in keymap order, as the defaults layer records
/// it.
fn capture_keymap_all(runtime: &PluginRuntime) -> Vec<serde_json::Value> {
    let keymap = runtime.keymap();
    let guard = lock(&keymap);
    guard
        .entries()
        .iter()
        .map(|entry| mapping_shape(entry.mode, &display_keys(entry.lhs), entry.mapping))
        .collect()
}

/// The keymap answer for every probed key of `case`, in manifest order.
fn capture_probes(case: &Case, runtime: &PluginRuntime) -> Vec<serde_json::Value> {
    let keymap = runtime.keymap();
    let guard = lock(&keymap);
    case.keys
        .iter()
        .map(|probe| {
            let Some(mode) = Mode::parse(&probe.mode) else {
                return serde_json::json!({ "mode": probe.mode, "lhs": probe.lhs, "found": false });
            };
            let Ok(keys) = parse_keys(&probe.lhs, "\\") else {
                return serde_json::json!({ "mode": probe.mode, "lhs": probe.lhs, "found": false });
            };
            let modes = [mode, Mode::Global];
            match guard.lookup(&modes, &keys) {
                Lookup::Exact(mapping)
                | Lookup::Prefix {
                    exact: Some(mapping),
                } => {
                    let mut shape = mapping_shape(mode, &probe.lhs, mapping);
                    shape["found"] = serde_json::Value::Bool(true);
                    if let Rhs::Lua(id) = &mapping.rhs {
                        shape["rhs"]["return"] = lua_handler_return(runtime, *id);
                    }
                    shape
                }
                _ => serde_json::json!({ "mode": probe.mode, "lhs": probe.lhs, "found": false }),
            }
        })
        .collect()
}

/// One keymap mapping as the golden records it.
fn mapping_shape(mode: Mode, lhs: &str, mapping: &Mapping) -> serde_json::Value {
    let mut shape = serde_json::json!({
        "mode": mode.as_str(),
        "lhs": lhs,
        "owner": mapping.owner,
    });
    match &mapping.rhs {
        Rhs::Action { name, arg } => {
            shape["rhs"] = serde_json::json!({
                "kind": "action", "name": name, "count": arg,
            });
        }
        Rhs::Command(line) => {
            shape["rhs"] = serde_json::json!({ "kind": "command", "command": line });
        }
        Rhs::Extension { id, .. } => {
            shape["rhs"] = serde_json::json!({ "kind": "extension", "id": id });
        }
        Rhs::Lua(_) => {
            shape["rhs"] = serde_json::json!({ "kind": "lua", "return": serde_json::Value::Null });
        }
        Rhs::Nop => {
            shape["rhs"] = serde_json::json!({ "kind": "nop" });
        }
    }
    if let Some(desc) = &mapping.desc {
        shape["desc"] = serde_json::json!(desc);
    }
    if let Some(group) = &mapping.group {
        shape["group"] = serde_json::json!(group);
    }
    shape
}

/// What the Lua handler behind `id` returns when the bridge runs it,
/// or null when the call fails or the handler is stale. The handler
/// runs under the plugin that registered it, the same servicing path
/// the host uses for a key mapping.
fn lua_handler_return(runtime: &PluginRuntime, id: u64) -> serde_json::Value {
    let Ok(handler) = runtime.keymap_handler(id) else {
        return serde_json::Value::Null;
    };
    let owner = runtime.keymap_owner(id).ok().flatten();
    match runtime.bridge_call_for(owner.as_deref(), &handler, &[]) {
        Ok(kage_plugin::BridgeStep::Done(value)) => value,
        _ => serde_json::Value::Null,
    }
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

/// Build the isolated runtime for `case`: the recording sink, the
/// workdir and state dir, the user init directory when the fixture
/// carries one, and the composed keybindings when the fixture ships a
/// `keybindings.json`.
fn build_runtime(
    case: &Case,
    workdir: &Path,
    user: &Path,
    bindings: &Path,
    sink: SharedHostLog,
) -> Result<PluginRuntime, String> {
    let case_name = case.name.as_str();
    let mut builder = PluginRuntime::builder()
        .sink(sink)
        .workdir(workdir.to_path_buf())
        .state_dir(Some(workdir.join("state").join("plugin-state")));
    if user.is_dir() {
        builder = builder.user_dir(Some(user.to_path_buf()));
    }
    if bindings.is_file() {
        let text = fs::read_to_string(bindings)
            .map_err(|e| format!("case {case_name}: keybindings.json: {e}"))?;
        let config: kage_core::config::KeybindingsConfig = serde_json::from_str(&text)
            .map_err(|e| format!("case {case_name}: keybindings.json: {e}"))?;
        builder = builder.keybindings(config);
    }
    let capabilities = manifest::capabilities_path(case);
    if capabilities.is_file() {
        let text = fs::read_to_string(&capabilities)
            .map_err(|e| format!("case {case_name}: capabilities.json: {e}"))?;
        let grants: BTreeMap<String, Vec<String>> = serde_json::from_str(&text)
            .map_err(|e| format!("case {case_name}: capabilities.json: {e}"))?;
        builder = builder.capabilities(grants);
    }
    if !case.plugin_config.is_empty() {
        builder = builder.plugin_config(case.plugin_config.clone());
    }
    if !case.options.is_empty() {
        builder = builder.themes(crate::options::themes());
    }
    if !case.options_seed.is_empty() {
        builder = builder.options(crate::options::seeded_store(case));
    }
    builder
        .build()
        .map_err(|e| format!("case {case_name}: plugin runtime: {e}"))
}

/// Load the Lua fixtures of `case`: the case entry first, then the
/// plugin and user layers, so every later full load keeps earlier
/// registrations and the later layers win over the re-applied
/// defaults.
fn load_fixture(case: &Case, runtime: &PluginRuntime, plugins: &Path) -> Result<(), String> {
    let case_name = case.name.as_str();
    if !plugins.is_dir() {
        return kage_plugin::load_dir(&lua_fixture_dir(case), runtime)
            .map_err(|e| format!("case {case_name}: lua fixture load: {e}"))
            .map(|_| ());
    }
    if !case.leader.is_empty() {
        lock(&runtime.options())
            .set(
                "leader",
                OptionValue::Str(case.leader.clone()),
                OptionSource::Toml,
            )
            .map_err(|e| format!("case {case_name}: leader option: {e}"))?;
    }
    kage_plugin::load_dir(&lua_fixture_dir(case), runtime)
        .map_err(|e| format!("case {case_name}: lua fixture load: {e}"))?;
    kage_plugin::loader::load_all(Some(plugins), runtime)
        .map_err(|e| format!("case {case_name}: lua fixture load: {e}"))
        .map(|_| ())
}

/// Deliver every non-stav-only event of `case` to the registered
/// terminal-input hooks, in registration order, and record the
/// verdicts per event.
fn feed_events(case: &Case, runtime: &PluginRuntime) -> Vec<serde_json::Value> {
    let mut rows = Vec::new();
    for event in &case.events {
        if event.stav_only {
            continue;
        }
        let hooks = runtime.registered_terminal_hooks();
        let verdicts: Vec<bool> = hooks
            .iter()
            .map(|hook| hook.handle(&event.descriptor, Duration::from_millis(event.deadline_ms)))
            .collect();
        rows.push(serde_json::json!({
            "key": event.key,
            "verdicts": verdicts,
        }));
    }
    rows
}

/// Give the deferred and timer callbacks of `case` their job: every
/// runtime call is one owner-thread job, and the owner thread runs the
/// due callbacks after it. Polls the fixture's `done` flag until it
/// clears or the wait times out.
fn settle_plugin(case: &Case, runtime: &PluginRuntime) -> Result<(), String> {
    if case.settle_plugin.is_empty() {
        return Ok(());
    }
    let done = "return done == true";
    let deadline = std::time::Instant::now() + Duration::from_secs(5);
    while std::time::Instant::now() < deadline {
        let settled = runtime
            .eval_plugin(&case.settle_plugin, done)
            .map_err(|e| format!("case {}: settle: {e}", case.name))?
            .as_boolean()
            .unwrap_or(false);
        if settled {
            return Ok(());
        }
        std::thread::sleep(Duration::from_millis(10));
        runtime
            .eval("return 1")
            .map_err(|e| format!("case {}: settle pump: {e}", case.name))?;
    }
    Err(format!(
        "case {}: the fixture flag done never cleared",
        case.name
    ))
}

/// The hook-point dispatch kind of `event`, from the shared catalog.
#[must_use]
fn event_kind(event: &str) -> Option<&'static str> {
    kage_plugin::events::KNOWN_EVENTS
        .iter()
        .find(|(name, _, _)| *name == event)
        .map(|(_, kind, _)| *kind)
}

/// Dispatch every hook fire of `case` through the runtime dispatch
/// that matches the point's mode, and record what ran: the notified
/// handler names in run order, the subscriber counts around the fire,
/// and the mode's outcome.
fn run_hook_fires(
    case: &Case,
    runtime: &PluginRuntime,
    recording: &Recording,
) -> Result<Vec<serde_json::Value>, String> {
    let case_name = case.name.as_str();
    let notified =
        |recording: &Recording| recording.0.lock().expect("lua recording").notifies.len();
    let mut rows = Vec::new();
    for (index, fire) in case.hook_fires.iter().enumerate() {
        let kind = event_kind(&fire.event)
            .ok_or_else(|| format!("case {case_name}: fire on unknown event {}", fire.event))?;
        if case.lua_reload_mid && index == 1 {
            runtime
                .reload_dir(&lua_fixture_dir(case))
                .map_err(|e| format!("case {case_name}: mid fixture reload: {e}"))?;
        }
        let before = runtime.handler_count(&fire.event);
        let slice = notified(recording);
        let mut row = serde_json::json!({ "event": fire.event, "before": before });
        if fire.event == "resources_discover" {
            let entries = runtime
                .discover_resources()
                .map_err(|e| format!("case {case_name}: fire {}: {e}", fire.event))?;
            let mut payload = fire.payload.clone();
            merge_discovery(&mut payload, &entries);
            row["payload"] = payload;
        } else {
            match (kind, fire.payload.clone()) {
                ("transform", payload) => {
                    let final_payload = runtime
                        .dispatch_transform(&fire.event, payload.clone())
                        .map_err(|e| format!("case {case_name}: fire {}: {e}", fire.event))?;
                    row["payload"] = final_payload;
                }
                ("predicate", payload) => {
                    let stopped = runtime
                        .dispatch_predicate(&fire.event, &payload)
                        .map_err(|e| format!("case {case_name}: fire {}: {e}", fire.event))?;
                    row["stopped"] = serde_json::Value::Bool(stopped);
                }
                ("veto", serde_json::Value::String(target)) => {
                    let decision = runtime
                        .dispatch_session_op(&fire.event, &target)
                        .map_err(|e| format!("case {case_name}: fire {}: {e}", fire.event))?;
                    row["op"] = serde_json::json!(match decision {
                        kage_plugin::events::SessionOpDecision::Proceed => "proceed",
                        kage_plugin::events::SessionOpDecision::Cancel { .. } => "cancel",
                        kage_plugin::events::SessionOpDecision::Patch { .. } => "patch",
                    });
                    if let kage_plugin::events::SessionOpDecision::Cancel { reason, .. } = &decision
                    {
                        row["reason"] = serde_json::json!(reason);
                    }
                    if let kage_plugin::events::SessionOpDecision::Patch { target: next, .. } =
                        &decision
                    {
                        row["target"] = serde_json::json!(next);
                    }
                }
                (_, payload) => {
                    runtime
                        .dispatch_event(&fire.event, &payload)
                        .map_err(|e| format!("case {case_name}: fire {}: {e}", fire.event))?;
                }
            }
        }
        row["notifies"] = serde_json::json!(
            recording.0.lock().expect("lua recording").notifies[slice..].to_vec()
        );
        row["remaining"] = serde_json::json!(runtime.handler_count(&fire.event));
        rows.push(row);
    }
    Ok(rows)
}

/// Append the discovered directories onto the manifest payload base:
/// the payload carries the host's own directories first, and the
/// discovery result follows in handler order.
fn merge_discovery(payload: &mut serde_json::Value, entries: &DiscoveryEntries) {
    let object = payload
        .as_object_mut()
        .expect("a resources_discover payload is an object");
    for (key, dirs) in [
        ("skills", &entries.skills),
        ("templates", &entries.templates),
        ("themes", &entries.themes),
    ] {
        let list = object
            .entry(key.to_owned())
            .or_insert_with(|| serde_json::Value::Array(Vec::new()));
        let array = list
            .as_array_mut()
            .expect("a resource directory list is an array");
        for dir in dirs {
            array.push(serde_json::json!(dir.display().to_string()));
        }
    }
}

/// Push every delta batch of `case` through the runtime dispatch one
/// delta at a time, one row per batch: the coalescing happens on the
/// typed legs, so this leg records the exact deltas each batch
/// carried and what the handler saw for it.
fn run_message_deltas(
    case: &Case,
    runtime: &PluginRuntime,
    recording: &Recording,
) -> Result<Vec<serde_json::Value>, String> {
    let case_name = case.name.as_str();
    let notified =
        |recording: &Recording| recording.0.lock().expect("lua recording").notifies.len();
    let mut rows = Vec::new();
    for batch_row in &case.message_deltas {
        for batch in &batch_row.batches {
            let before = runtime.handler_count("message_update");
            let slice = notified(recording);
            let mut row = serde_json::json!({
                "event": "message_update",
                "id": batch_row.id,
                "before": before,
            });
            for delta in batch {
                runtime
                    .dispatch_event(
                        "message_update",
                        &serde_json::json!({ "id": batch_row.id, "delta": delta }),
                    )
                    .map_err(|e| format!("case {case_name}: delta {}: {e}", batch_row.id))?;
            }
            row["delta"] = serde_json::json!(batch.join(""));
            row["notifies"] = serde_json::json!(
                recording.0.lock().expect("lua recording").notifies[slice..].to_vec()
            );
            row["remaining"] = serde_json::json!(runtime.handler_count("message_update"));
            rows.push(row);
        }
    }
    Ok(rows)
}

/// Hold the Lua owner thread while the queued notifications are
/// queueing: the fixture defers a spinner that turns while the
/// `mouse` option is false, and the owner thread runs its job queue
/// in submission order, so every queued repeat replaces its payload
/// before any dispatch job runs.
fn hold_queue_gate(case_name: &str, runtime: &PluginRuntime) -> Result<(), String> {
    lock(&runtime.options())
        .set("mouse", OptionValue::Bool(false), OptionSource::Toml)
        .map_err(|e| format!("case {case_name}: queue gate: {e}"))
        .map(|_| ())
}

/// Release the queue gate: restore the `mouse` option, which ends the
/// fixture's spinner and lets the queued dispatch jobs run.
fn release_queue_gate(case_name: &str, runtime: &PluginRuntime) -> Result<(), String> {
    lock(&runtime.options())
        .set("mouse", OptionValue::Bool(true), OptionSource::Toml)
        .map_err(|e| format!("case {case_name}: queue gate: {e}"))
        .map(|_| ())
}

/// Queue every notification of `case` under its invocation: a repeat
/// of one key replaces the queued payload, so the owner thread runs
/// one dispatch per distinct key with the newest payload. One pump
/// drains the queue in submission order, which is the order the keys
/// were first queued; the row records what the handler saw.
fn run_queued(
    case: &Case,
    runtime: &PluginRuntime,
    recording: &Recording,
) -> Result<Vec<serde_json::Value>, String> {
    let case_name = case.name.as_str();
    let notified =
        |recording: &Recording| recording.0.lock().expect("lua recording").notifies.len();
    // Wait for the fixture's spinner to hold the owner thread, so
    // every queued notification piles up behind it and the repeats
    // coalesce instead of dispatching one by one.
    let deadline = std::time::Instant::now() + Duration::from_secs(5);
    loop {
        let held = recording
            .0
            .lock()
            .expect("lua recording")
            .logs
            .iter()
            .any(|(_, message)| message.contains("parity gate held"));
        if held {
            break;
        }
        if std::time::Instant::now() >= deadline {
            return Err(format!("case {case_name}: the queue gate never held"));
        }
        std::thread::sleep(Duration::from_millis(5));
    }
    let mut sessions: BTreeMap<String, SessionId> = BTreeMap::new();
    let slice = notified(recording);
    for entry in &case.queued {
        let session = if entry.session.is_empty() {
            None
        } else {
            Some(*sessions.entry(entry.session.clone()).or_default())
        };
        let invocation = Invocation {
            session,
            client: entry.client,
        };
        invocation
            .scope(|| runtime.notify_event(&entry.event, &entry.payload))
            .map_err(|e| format!("case {case_name}: queue {}: {e}", entry.event))?;
    }
    release_queue_gate(case_name, runtime)?;
    runtime
        .eval("return 1")
        .map_err(|e| format!("case {case_name}: queue pump: {e}"))?;
    let delivered: Vec<String> =
        recording.0.lock().expect("lua recording").notifies[slice..].to_vec();
    let event = case
        .queued
        .first()
        .map(|entry| entry.event.as_str())
        .unwrap_or_default();
    Ok(vec![serde_json::json!({
        "event": event,
        "before": runtime.handler_count(event),
        "remaining": runtime.handler_count(event),
        "queued": case.queued.len(),
        "delivered": delivered,
    })])
}
