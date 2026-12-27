//! Golden files: the observed outcomes of a case frozen as committed
//! data together with the commit that produced them. The golden is the
//! Lua oracle; the comparison logic only ever reads frozen expectations
//! and live outcomes, never a fixture source.

use std::collections::BTreeMap;
use std::fs;
use std::path::PathBuf;

use serde::{Deserialize, Serialize};

use kage_plugin::coalesce::coalesce_by_key;

use crate::lua_leg::LuaOutcome;
use crate::manifest::{self, Case, ProjectionProbe};
use crate::stav_leg::StavOutcome;

/// The key one queued notification coalesces by: the event, the
/// session and the invoking client.
type QueuedKey = (String, String, Option<u64>);

/// One frozen golden file.
#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
pub struct Golden {
    /// Case name the golden belongs to.
    pub case: String,
    /// Expectation kind the case carries.
    pub expectation: String,
    /// Echo of the fixed clock and entropy the recording run injected.
    pub inputs: crate::manifest::Inputs,
    /// Echo of the deltas the recording run handed both legs.
    pub deltas: Vec<i64>,
    /// Commit stamp of the build that recorded the golden. Provenance
    /// only: no check may assert it against the current commit.
    pub commit: Option<String>,
    /// The frozen Lua outcome.
    pub lua: LuaOutcome,
    /// The frozen Stav outcome.
    pub stav: StavOutcome,
}

/// The commit stamp of this build, when the build script knew one.
#[must_use]
pub fn commit_stamp() -> Option<String> {
    option_env!("KAGE_COMMIT").map(str::to_owned)
}

/// The absolute path of the golden of `case`.
#[must_use]
pub fn golden_path(case: &Case) -> PathBuf {
    manifest::fixture_dir(case).join(&case.golden)
}

/// Load the golden of `case`.
///
/// # Errors
///
/// Returns a case-named error on read or parse failure.
pub fn load(case: &Case) -> Result<Golden, String> {
    let path = golden_path(case);
    let text =
        fs::read_to_string(&path).map_err(|e| format!("case {}: golden read: {e}", case.name))?;
    serde_json::from_str(&text).map_err(|e| format!("case {}: golden parse: {e}", case.name))
}

/// Write the golden of `case` from the outcomes both legs observed.
/// Recording mode only: the caller reaches this through the test-only
/// environment variable.
///
/// # Errors
///
/// Returns a case-named error on render or write failure.
pub fn record(case: &Case, lua: &LuaOutcome, stav: &StavOutcome) -> Result<(), String> {
    let golden = Golden {
        case: case.name.clone(),
        expectation: case.expectation.clone(),
        inputs: case.inputs.clone(),
        deltas: case.deltas.clone(),
        commit: commit_stamp(),
        lua: lua.clone(),
        stav: stav.clone(),
    };
    let mut text = serde_json::to_string_pretty(&golden)
        .map_err(|e| format!("case {}: golden render: {e}", case.name))?;
    text.push('\n');
    fs::write(golden_path(case), text).map_err(|e| format!("case {}: golden write: {e}", case.name))
}

/// The failures of the input echo: the golden must repeat the clock,
/// entropy and deltas the manifest carries for the case.
#[must_use]
pub fn echo_failures(case: &Case, golden: &Golden) -> Vec<String> {
    let mut out = Vec::new();
    if golden.inputs != case.inputs {
        out.push(format!(
            "case {}: the golden inputs do not echo the manifest inputs",
            case.name
        ));
    }
    if golden.case != case.name {
        out.push(format!(
            "case {}: the golden names case {:?}, not this case",
            case.name, golden.case
        ));
    }
    if golden.expectation != case.expectation {
        out.push(format!(
            "case {}: the golden expectation {:?} does not echo the manifest",
            case.name, golden.expectation
        ));
    }
    if golden.deltas != case.deltas {
        out.push(format!(
            "case {}: the golden deltas do not echo the manifest deltas",
            case.name
        ));
    }
    out
}

/// The failures of the Lua oracle: every captured channel of the live
/// outcome must match the frozen expectation, naming the case.
#[must_use]
pub fn lua_failures(case_name: &str, live: &LuaOutcome, frozen: &LuaOutcome) -> Vec<String> {
    let mut out = Vec::new();
    if live.text != frozen.text {
        out.push(format!(
            "case {case_name}: lua text is {:?} but the golden froze {:?}",
            live.text, frozen.text
        ));
    }
    if live.structured != frozen.structured {
        out.push(format!(
            "case {case_name}: lua structured payload is {} but the golden froze {}",
            live.structured, frozen.structured
        ));
    }
    if live.is_error != frozen.is_error {
        out.push(format!(
            "case {case_name}: lua is_error is {} but the golden froze {}",
            live.is_error, frozen.is_error
        ));
    }
    if live.notifies != frozen.notifies {
        out.push(format!(
            "case {case_name}: lua notifies are {:?} but the golden froze {:?}",
            live.notifies, frozen.notifies
        ));
    }
    if live.logs != frozen.logs {
        out.push(format!(
            "case {case_name}: lua logs are {:?} but the golden froze {:?}",
            live.logs, frozen.logs
        ));
    }
    if live.messages != frozen.messages {
        out.push(format!(
            "case {case_name}: lua messages are {:?} but the golden froze {:?}",
            live.messages, frozen.messages
        ));
    }
    if live.session_ops != frozen.session_ops {
        out.push(format!(
            "case {case_name}: lua session operations are {:?} but the golden froze {:?}",
            live.session_ops, frozen.session_ops
        ));
    }
    if live.commands != frozen.commands {
        out.push(format!(
            "case {case_name}: lua command registrations drifted from the golden"
        ));
    }
    if live.keymap != frozen.keymap {
        out.push(format!(
            "case {case_name}: lua keymap captures drifted from the golden"
        ));
    }
    if live.hooks != frozen.hooks {
        out.push(format!(
            "case {case_name}: lua hook verdicts drifted from the golden"
        ));
    }
    if !frozen.renderings.is_empty() && live.renderings != frozen.renderings {
        out.push(format!(
            "case {case_name}: the lua leg holds {} rendering rows but the golden froze {}",
            live.renderings.len(),
            frozen.renderings.len()
        ));
    }
    if live.fires != frozen.fires {
        out.push(format!(
            "case {case_name}: lua hook fires drifted from the golden"
        ));
    }
    if !frozen.traces.is_empty() && live.traces != frozen.traces {
        out.push(format!(
            "case {case_name}: lua traces are {:?} but the golden froze {:?}",
            live.traces, frozen.traces
        ));
    }
    out
}

/// The failures of the Stav side: the live proposals and every captured
/// surface must match the frozen expectation, naming the case.
#[must_use]
pub fn stav_failures(case_name: &str, live: &StavOutcome, frozen: &StavOutcome) -> Vec<String> {
    let mut out = Vec::new();
    if live.proposals != frozen.proposals {
        out.push(format!(
            "case {case_name}: stav proposals are {:?} but the golden froze {:?}",
            live.proposals, frozen.proposals
        ));
    }
    if !frozen.routes.is_empty() && live.routes != frozen.routes {
        out.push(format!(
            "case {case_name}: stav key routes drifted from the golden"
        ));
    }
    if !frozen.observations.is_empty() && live.observations != frozen.observations {
        out.push(format!(
            "case {case_name}: stav observations drifted from the golden"
        ));
    }
    if !frozen.resolved.is_empty() && live.resolved != frozen.resolved {
        out.push(format!(
            "case {case_name}: stav resolution drifted from the golden"
        ));
    }
    if live.refusals != frozen.refusals {
        out.push(format!(
            "case {case_name}: stav refusals are {:?} but the golden froze {:?}",
            live.refusals, frozen.refusals
        ));
    }
    if !frozen.view.is_empty() && live.view != frozen.view {
        out.push(format!(
            "case {case_name}: stav slash view drifted from the golden"
        ));
    }
    if !frozen.actions.is_empty() && live.actions != frozen.actions {
        out.push(format!(
            "case {case_name}: stav action view drifted from the golden"
        ));
    }
    if !frozen.bindings.is_empty() && live.bindings != frozen.bindings {
        out.push(format!(
            "case {case_name}: stav binding view drifted from the golden"
        ));
    }
    if !frozen.fires.is_empty() && live.fires != frozen.fires {
        out.push(format!(
            "case {case_name}: stav hook fires drifted from the golden"
        ));
    }
    if !frozen.options.is_empty() && live.options != frozen.options {
        out.push(format!(
            "case {case_name}: stav option audits drifted from the golden"
        ));
    }
    if !frozen.generations.is_empty() && live.generations != frozen.generations {
        out.push(format!(
            "case {case_name}: stav composition generations drifted from the golden"
        ));
    }
    if !frozen.renderings.is_empty() && live.renderings != frozen.renderings {
        out.push(format!(
            "case {case_name}: the stav leg holds {} rendering rows but the golden froze {}",
            live.renderings.len(),
            frozen.renderings.len()
        ));
    }
    if !frozen.traces.is_empty() && live.traces != frozen.traces {
        out.push(format!(
            "case {case_name}: stav traces are {:?} but the golden froze {:?}",
            live.traces, frozen.traces
        ));
    }
    if live.timer_errors != frozen.timer_errors {
        out.push(format!(
            "case {case_name}: stav timer errors are {:?} but the golden froze {:?}",
            live.timer_errors, frozen.timer_errors
        ));
    }
    out
}

/// The paired relation over the two frozen expectations alone: the
/// coalesced Stav text carries the piece count in front and its body
/// equals the concatenation of the frozen Lua pieces, so the count is
/// preserved and no piece was lost or reordered.
#[must_use]
pub fn relation_failures(golden: &Golden) -> Vec<String> {
    let case = golden.case.as_str();
    let mut out = Vec::new();
    let Some(pieces) = golden
        .lua
        .structured
        .get("pieces")
        .and_then(serde_json::Value::as_array)
    else {
        out.push(format!(
            "case {case}: the frozen lua expectation carries no pieces list"
        ));
        return out;
    };
    if pieces.is_empty() {
        out.push(format!(
            "case {case}: the frozen lua expectation carries no pieces"
        ));
    }
    let mut concat = String::new();
    for piece in pieces {
        match piece.as_str() {
            Some(text) => concat.push_str(text),
            None => out.push(format!("case {case}: a frozen piece is not a string")),
        }
    }
    if golden.stav.proposals.is_empty() {
        out.push(format!(
            "case {case}: the frozen stav expectation carries no proposals"
        ));
    }
    for proposal in &golden.stav.proposals {
        let Some((count, body)) = proposal.split_once('|') else {
            out.push(format!(
                "case {case}: the coalesced text {proposal:?} carries no piece count"
            ));
            continue;
        };
        let Ok(stated) = count.parse::<usize>() else {
            out.push(format!(
                "case {case}: the coalesced text {proposal:?} carries a count that is not a number"
            ));
            continue;
        };
        if stated != pieces.len() {
            out.push(format!(
                "case {case}: the coalesced count {stated} does not preserve the frozen piece count",
            ));
        }
        if body != concat {
            out.push(format!(
                "case {case}: the coalesced text does not equal the concatenation of the frozen pieces",
            ));
        }
    }
    out
}

/// The shared expectation: every Stav proposal the live leg delivered
/// must equal the value the golden froze from the Lua leg.
#[must_use]
pub fn shared_failures(golden: &Golden, stav_live: &StavOutcome) -> Vec<String> {
    let case = golden.case.as_str();
    let Some(value) = golden
        .lua
        .structured
        .get("value")
        .and_then(serde_json::Value::as_str)
    else {
        return vec![format!(
            "case {case}: the frozen lua expectation carries no shared value"
        )];
    };
    if stav_live.proposals.is_empty() {
        return vec![format!("case {case}: the stav leg delivered no proposals")];
    }
    stav_live
        .proposals
        .iter()
        .filter(|proposal| proposal.as_str() != value)
        .map(|proposal| {
            format!(
                "case {case}: the stav proposal {proposal:?} does not equal the frozen lua value {value:?}"
            )
        })
        .collect()
}

/// The named relation a case pins, evaluated over the frozen
/// expectations and the manifest probes alone. Returns one message per
/// violated clause, each naming the case.
#[must_use]
pub fn relation_check(case: &Case, golden: &Golden) -> Vec<String> {
    match case.relation.as_str() {
        "" => Vec::new(),
        "commands-match-view" => commands_match_view(golden),
        "routes-match-keymap" => key_link_failures(case, golden),
        "hatch-keys-reach-zero-observers" => hatch_keys_reach_zero_observers(golden),
        "choice-refused-before-the-handler" => choice_refused_before_the_handler(golden),
        "alias-resolves-to-the-handler" => alias_resolves_to_the_handler(golden),
        "handler-failure-refused-both" => handler_failure_refused_both(golden),
        "verdicts-stop-at-the-first-consume" => verdicts_stop_at_the_first_consume(golden),
        "off-removes-exactly-its-own" => off_removes_exactly_its_own(case, golden),
        "a-late-or-slow-verdict-passes-through" => a_late_or_slow_verdict_passes_through(golden),
        "removal-refused-the-second-time" => removal_refused_the_second_time(golden),
        "replace-refused-in-layer" => replace_refused_in_layer(case, golden),
        "the-action-surface-is-pinned" => the_action_surface_is_pinned(golden),
        "the-default-layers-match" => the_default_layers_match(golden),
        "hook-dispatch-counts-match" => hook_dispatch_counts_match(golden),
        "hook-priority-promotes" => hook_priority_promotes(golden),
        "hook-load-order-user-layer" => hook_load_order_user_layer(golden),
        "hook-transform-chains-in-load-order" => hook_transform_chains_in_load_order(case, golden),
        "hook-guard-matrix" => hook_guard_matrix(case, golden),
        "hook-granted-runs" => hook_granted_runs(golden),
        "hook-context-gate" => hook_context_gate(golden),
        "hook-check-refuses" => hook_check_refuses(case, golden),
        "hook-no-handler-installed" => hook_no_handler_installed(golden),
        "hook-removal-refuses-nothing" => hook_removal_refuses_nothing(case, golden),
        "hook-plain-data" => hook_plain_data(case, golden),
        "hook-attributes-its-fault" => hook_attributes_its_fault(case, golden),
        "hook-per-dispatch-count" => hook_per_dispatch_count(golden),
        "hook-reload-sweeps" => hook_reload_sweeps(golden),
        "hook-delta-coalesce" => hook_delta_coalesce(case, golden),
        "hook-notify-coalesce" => hook_notify_coalesce(case, golden),
        "hook-resources-declared" => hook_resources_declared(case, golden),
        "the-option-audits-agree" => the_option_audits_agree(case, golden),
        "the-package-settings-are-isolated" => the_package_settings_are_isolated(case, golden),
        "a-mode-switch-serves-its-own-generation" => {
            a_mode_switch_serves_its_own_generation(case, golden)
        }
        "the-composition-refusals-match" => the_composition_refusals_match(case, golden),
        "projection-renderers" => projection_renderers_match(case, golden),
        "timer-nested-schedule-order" => timer_nested_schedule_order(golden),
        "timer-self-reschedule-jobs-run" => timer_self_reschedule_jobs_run(golden),
        "session-fork-vs-fork-to" => session_effect_traces(
            golden,
            &[
                "fork e2 ok",
                "fork_to refused needs the session_write capability",
            ],
        ),
        "session-automatic-writes" => session_effect_traces(
            golden,
            &[
                "append probe:tps ok {\"v\":1}",
                "label e1 ok",
                "send steer now ok",
            ],
        ),
        "session-guard-redirect" => session_effect_traces(
            golden,
            &[
                "switch locked refused refused by sesfx: locked by probe",
                "switch from ok patched to to",
                "fork_to e1 ok patched to e2 reseat",
            ],
        ),
        other => vec![format!(
            "case {}: the manifest names the unknown relation {other}",
            case.name
        )],
    }
}

/// The labels the self-reschedule choreography queues, in order.
const TIMER_JOB_LABELS: [&str; 4] = ["job1", "job2", "job3", "job4"];

/// The nested-schedule relation: both legs froze exactly the
/// acceptance trace, where the callback a timer scheduled ran after
/// the next queued host job and before the one after it.
fn timer_nested_schedule_order(golden: &Golden) -> Vec<String> {
    let case = golden.case.as_str();
    let expected = ["job1", "nested", "job2"];
    let mut out = Vec::new();
    for (leg, trace) in [("lua", &golden.lua.traces), ("stav", &golden.stav.traces)] {
        let labels: Vec<&str> = trace.iter().map(String::as_str).collect();
        if labels != expected {
            out.push(format!(
                "case {case}: the {leg} trace is {labels:?}, not {expected:?}"
            ));
        }
    }
    out
}

/// The session-effect relations: both legs froze the same row per
/// performed effect, `<action> <target> <outcome> <note...>` in the
/// order the schedule or choreography delivered them. An append row
/// also carries its payload, normalized so the two legs' encodings
/// compare equal and only payload drift fails.
fn session_effect_traces(golden: &Golden, expected: &[&str]) -> Vec<String> {
    let case = golden.case.as_str();
    let mut out = Vec::new();
    for (leg, rows) in [("lua", &golden.lua.session), ("stav", &golden.stav.session)] {
        let got: Vec<String> = rows
            .iter()
            .map(|row| {
                let mut parts = vec![
                    row["action"].as_str().unwrap_or_default().to_owned(),
                    row["at"]
                        .as_str()
                        .or(row["kind"].as_str())
                        .or(row["text"].as_str())
                        .unwrap_or_default()
                        .to_owned(),
                    row["outcome"].as_str().unwrap_or_default().to_owned(),
                ];
                if let Some(note) = row["note"].as_str().filter(|note| !note.is_empty()) {
                    parts.push(note.to_owned());
                }
                if row["action"].as_str() == Some("append")
                    && let Some(data) = row.get("data")
                {
                    let normalized = match data {
                        serde_json::Value::String(text) => {
                            serde_json::from_str::<serde_json::Value>(text)
                                .unwrap_or(serde_json::Value::Null)
                        }
                        other => other.clone(),
                    };
                    parts.push(normalized.to_string());
                }
                parts.retain(|part| !part.is_empty());
                parts.join(" ")
            })
            .collect();
        if got != expected {
            out.push(format!(
                "case {case}: the {leg} session trace is {got:?}, not {expected:?}"
            ));
        }
    }
    out
}

/// The self-reschedule relation: every queued host job ran, in order,
/// on both legs while the callback kept rescheduling itself.
fn timer_self_reschedule_jobs_run(golden: &Golden) -> Vec<String> {
    let case = golden.case.as_str();
    let mut out = Vec::new();
    for (leg, trace) in [("lua", &golden.lua.traces), ("stav", &golden.stav.traces)] {
        let mut queued = trace
            .iter()
            .filter(|entry| TIMER_JOB_LABELS.contains(&entry.as_str()));
        for expected in TIMER_JOB_LABELS {
            match queued.next() {
                Some(got) if got == expected => {}
                other => out.push(format!(
                    "case {case}: the {leg} trace runs {:?} where {expected} should run",
                    other.map(String::as_str)
                )),
            }
        }
    }
    out
}

/// One probe's extracted golden rows: the stav frame and evaluation
/// counts, and the Lua lines, repaint, marker and unregister state.
struct ProbeRows {
    frame: serde_json::Value,
    evals: Vec<serde_json::Value>,
    lines: Vec<serde_json::Value>,
    again: Vec<serde_json::Value>,
    marker: bool,
    stopped: bool,
}

/// Extract one probe's rows, pairing the legs by position: the stav
/// leg skips lua-only probes and the Lua leg skips revoked probes.
fn probe_rows(stav_row: &serde_json::Value, lua_row: Option<&serde_json::Value>) -> ProbeRows {
    let array = |name: &str| {
        lua_row
            .and_then(|row| row.get(name))
            .and_then(serde_json::Value::as_array)
            .cloned()
            .unwrap_or_default()
    };
    ProbeRows {
        frame: stav_row
            .get("frame")
            .cloned()
            .unwrap_or(serde_json::Value::Null),
        evals: stav_row
            .get("evals")
            .and_then(serde_json::Value::as_array)
            .cloned()
            .unwrap_or_default(),
        lines: array("lines"),
        again: array("again"),
        marker: lua_row
            .and_then(|row| row.get("marker"))
            .and_then(serde_json::Value::as_bool)
            .unwrap_or(false),
        stopped: lua_row
            .and_then(|row| row.get("stopped"))
            .and_then(serde_json::Value::as_bool)
            .unwrap_or(false),
    }
}

/// The failures one revoked probe must show: the stav leg holds the
/// pending placeholder while the grant is withdrawn.
fn revoked_probe_failures(
    case_name: &str,
    probe: &ProjectionProbe,
    rows: &ProbeRows,
) -> Vec<String> {
    if rows.frame == serde_json::json!("pending") {
        return Vec::new();
    }
    vec![format!(
        "case {case_name}: probe {} revoked grant held {}",
        probe.kind, rows.frame
    )]
}

/// The failures one unregistered probe must show: the stav frame is
/// the removal and the Lua repaint is empty.
fn unregistered_probe_failures(
    case_name: &str,
    probe: &ProjectionProbe,
    rows: &ProbeRows,
) -> Vec<String> {
    let mut out = Vec::new();
    if rows.frame != serde_json::json!("removed") {
        out.push(format!(
            "case {case_name}: probe {} unregistered held {}",
            probe.kind, rows.frame
        ));
    }
    if !rows.stopped || !rows.again.is_empty() {
        out.push(format!(
            "case {case_name}: probe {} unregistered still renders {} lua lines",
            probe.kind,
            rows.again.len()
        ));
    }
    out
}

/// The failures one faulting probe must show: the stav frame failed
/// and the Lua leg carries the failure marker.
fn failing_probe_failures(
    case_name: &str,
    probe: &ProjectionProbe,
    rows: &ProbeRows,
) -> Vec<String> {
    let mut out = Vec::new();
    if rows.frame != serde_json::json!("failed") {
        out.push(format!(
            "case {case_name}: probe {} faulted but held {}",
            probe.kind, rows.frame
        ));
    }
    if !rows.marker {
        out.push(format!(
            "case {case_name}: probe {} faulted without the lua marker",
            probe.kind
        ));
    }
    out
}

/// The failures one body probe must show: the stav frame carries
/// variants, the Lua leg renders the same lines on both paints, and
/// the repaint evaluation count is flat.
fn body_probe_failures(case_name: &str, probe: &ProjectionProbe, rows: &ProbeRows) -> Vec<String> {
    let mut out = Vec::new();
    if rows.frame.get("variants").is_none() {
        out.push(format!(
            "case {case_name}: probe {} held {} instead of body variants",
            probe.kind, rows.frame
        ));
    }
    if rows.lines.is_empty() {
        out.push(format!(
            "case {case_name}: probe {} rendered no lua lines",
            probe.kind
        ));
    }
    if rows.lines != rows.again {
        out.push(format!(
            "case {case_name}: probe {} repainted different lua lines",
            probe.kind
        ));
    }
    if rows.evals.len() == 2 && rows.evals[0] != rows.evals[1] {
        out.push(format!(
            "case {case_name}: probe {} repainted with different evaluation counts {:?}",
            probe.kind, rows.evals
        ));
    }
    out
}

/// The failures one lua-only probe must show: the runtime registration
/// renders on the Lua leg while the stav side refuses it at check
/// time.
fn lua_only_probe_failures(
    case_name: &str,
    probe: &ProjectionProbe,
    rows: &ProbeRows,
    golden: &Golden,
) -> Vec<String> {
    let mut out = Vec::new();
    if rows.lines.is_empty() {
        out.push(format!(
            "case {case_name}: probe {} rendered no lua lines",
            probe.kind
        ));
    }
    if !golden
        .stav
        .refusals
        .iter()
        .any(|code| code == "declaration-projection")
    {
        out.push(format!(
            "case {case_name}: probe {} rendered on lua but the stav side \
             did not refuse the registration",
            probe.kind
        ));
    }
    out
}

/// Pair every block probe's frozen stav frame with the frozen Lua
/// rendering of the same payload. A body probe renders variants on
/// both legs, the declined probe unregisters to nothing, the revoked
/// probe holds a placeholder on the stav leg, the broken probe fails
/// visibly on both, and the runtime-registered kind renders on the Lua
/// leg only because the stav side refuses it at check time. Rows pair
/// by position: the stav leg skips lua-only probes and the Lua leg
/// skips revoked probes, so each leg advances its own index.
#[must_use]
fn projection_renderers_match(case: &Case, golden: &Golden) -> Vec<String> {
    let case_name = golden.case.as_str();
    let mut out = Vec::new();
    let none = serde_json::Value::Null;
    let mut lua_index = 0;
    let mut stav_index = 0;
    for probe in &case.projections {
        let stav_row = if probe.lua_only {
            &none
        } else {
            match golden.stav.renderings.get(stav_index) {
                Some(row) => {
                    stav_index += 1;
                    row
                }
                None => &none,
            }
        };
        let lua_row = if probe.revoke {
            None
        } else {
            match golden.lua.renderings.get(lua_index) {
                Some(row) => {
                    lua_index += 1;
                    Some(row)
                }
                None => None,
            }
        };
        let rows = probe_rows(stav_row, lua_row);
        if probe.revoke {
            out.extend(revoked_probe_failures(case_name, probe, &rows));
        } else if probe.unregister {
            out.extend(unregistered_probe_failures(case_name, probe, &rows));
        } else if probe.fails {
            out.extend(failing_probe_failures(case_name, probe, &rows));
        } else if probe.lua_only {
            out.extend(lua_only_probe_failures(case_name, probe, &rows, golden));
        } else {
            out.extend(body_probe_failures(case_name, probe, &rows));
        }
    }
    let stav_kinds = golden.stav.renderings.len();
    let expected_stav = case.projections.iter().filter(|p| !p.lua_only).count();
    if stav_kinds != expected_stav {
        out.push(format!(
            "case {case_name}: the stav leg holds {stav_kinds} rendering rows, \
             the manifest probes {expected_stav}"
        ));
    }
    let lua_kinds = golden.lua.renderings.len();
    let expected_lua = case.projections.iter().filter(|p| !p.revoke).count();
    if lua_kinds != expected_lua {
        out.push(format!(
            "case {case_name}: the lua leg holds {lua_kinds} rendering rows, \
             the manifest probes {expected_lua}"
        ));
    }
    out
}

/// Pair every block probe's frozen stav frame with the frozen Lua
#[must_use]
fn key_link_failures(case: &Case, golden: &Golden) -> Vec<String> {
    let case_name = case.name.as_str();
    let mut out = Vec::new();
    if golden.lua.keymap.len() != golden.stav.routes.len() {
        out.push(format!(
            "case {case_name}: the frozen legs hold {} lua keymap rows and {} stav routes",
            golden.lua.keymap.len(),
            golden.stav.routes.len()
        ));
        return out;
    }
    for (index, probe) in case.keys.iter().enumerate() {
        let lua = &golden.lua.keymap[index];
        let route = &golden.stav.routes[index];
        if lua.get("lhs") != route.get("lhs") {
            out.push(format!(
                "case {case_name}: probe {} pairs lua lhs {:?} with stav lhs {:?}",
                probe.lhs,
                lua.get("lhs"),
                route.get("lhs")
            ));
            continue;
        }
        out.extend(probe_link_failures(case_name, probe, lua, route));
    }
    out
}

/// The failures one probed key produces under its expectation.
fn probe_link_failures(
    case_name: &str,
    probe: &crate::manifest::KeyProbe,
    lua: &serde_json::Value,
    route: &serde_json::Value,
) -> Vec<String> {
    let found = lua.get("found").and_then(serde_json::Value::as_bool);
    let lua_kind = lua
        .get("rhs")
        .and_then(|rhs| rhs.get("kind"))
        .and_then(serde_json::Value::as_str);
    let route_kind = route
        .get("route")
        .and_then(|route| route.get("kind"))
        .and_then(serde_json::Value::as_str);
    let same_kind = lua_kind.is_some_and(|kind| Some(kind) == route_kind);
    let mut out = Vec::new();
    match probe.expect.as_str() {
        "both" => {
            if found != Some(true) || !same_kind {
                out.push(format!(
                    "case {case_name}: probe {} expects both legs to answer with one kind, \
                     found {found:?}, lua kind {lua_kind:?}, stav kind {route_kind:?}",
                    probe.lhs
                ));
            }
        }
        "action" => {
            let name_equal = lua
                .get("rhs")
                .and_then(|rhs| rhs.get("name"))
                .zip(route.get("route").and_then(|r| r.get("name")))
                .is_some_and(|(a, b)| a == b);
            let count_equal = lua
                .get("rhs")
                .and_then(|rhs| rhs.get("count"))
                .zip(route.get("route").and_then(|r| r.get("count")))
                .is_some_and(|(a, b)| a == b);
            if lua_kind != Some("action")
                || route_kind != Some("action")
                || !name_equal
                || !count_equal
            {
                out.push(format!(
                    "case {case_name}: probe {} expects one action on both legs, \
                     lua kind {lua_kind:?}, stav kind {route_kind:?}",
                    probe.lhs
                ));
            }
        }
        "command" => {
            if lua_kind != Some("command") || route_kind != Some("command") {
                out.push(format!(
                    "case {case_name}: probe {} expects one command on both legs, \
                     lua kind {lua_kind:?}, stav kind {route_kind:?}",
                    probe.lhs
                ));
            }
        }
        "live" => {
            if found != Some(true) || route_kind.is_none_or(|kind| kind == "unbound") {
                out.push(format!(
                    "case {case_name}: probe {} expects both legs to answer, \
                     found {found:?}, stav kind {route_kind:?}",
                    probe.lhs
                ));
            }
        }
        "lua-only" => {
            if found != Some(true) || route_kind != Some("unbound") {
                out.push(format!(
                    "case {case_name}: probe {} expects only the lua keymap to answer, \
                     found {found:?}, stav kind {route_kind:?}",
                    probe.lhs
                ));
            }
        }
        "none" => {
            if found != Some(false) || route_kind != Some("unbound") {
                out.push(format!(
                    "case {case_name}: probe {} expects neither leg to answer, \
                     found {found:?}, stav kind {route_kind:?}",
                    probe.lhs
                ));
            }
        }
        other => out.push(format!(
            "case {case_name}: probe {} names the unknown expectation {other}",
            probe.lhs
        )),
    }
    out
}

/// The command declarations one leg froze, keyed by command name.
fn command_shapes(
    case_name: &str,
    rows: &[serde_json::Value],
    side: &str,
) -> Result<Vec<(String, serde_json::Value)>, Vec<String>> {
    let mut out = Vec::new();
    for row in rows {
        let Some(name) = row.get("name").and_then(serde_json::Value::as_str) else {
            return Err(vec![format!(
                "case {case_name}: a frozen {side} command row carries no name"
            )]);
        };
        out.push((name.to_owned(), row.clone()));
    }
    Ok(out)
}

/// Every command the Stav package declares must reach the Lua registry
/// with the same description, aliases and typed argument schema.
#[must_use]
fn commands_match_view(golden: &Golden) -> Vec<String> {
    let case_name = golden.case.as_str();
    let lua = match command_shapes(case_name, &golden.lua.commands, "lua") {
        Ok(map) => map,
        Err(failures) => return failures,
    };
    let mut out = Vec::new();
    if golden.stav.view.is_empty() {
        out.push(format!(
            "case {case_name}: the frozen stav view carries no commands"
        ));
    }
    for row in &golden.stav.view {
        let Some(id) = row.get("id").and_then(serde_json::Value::as_str) else {
            out.push(format!(
                "case {case_name}: a frozen stav view row carries no id"
            ));
            continue;
        };
        let Some((_, name)) = id.rsplit_once('.') else {
            out.push(format!(
                "case {case_name}: the stav id {id} is not qualified"
            ));
            continue;
        };
        let Some(lua_row) = lua
            .iter()
            .find(|(name_l, _)| name_l == name)
            .map(|(_, row)| row)
        else {
            out.push(format!(
                "case {case_name}: the lua registry holds no command {name}"
            ));
            continue;
        };
        for field in ["description", "aliases"] {
            if lua_row.get(field) != row.get(field) {
                out.push(format!(
                    "case {case_name}: command {name} disagrees on {field}: \
                     lua {:?}, stav {:?}",
                    lua_row.get(field),
                    row.get(field)
                ));
            }
        }
        match (lua_row.get("args"), row.get("args")) {
            (Some(lua_args), Some(stav_args)) => {
                if !args_match(lua_args, stav_args) {
                    out.push(format!(
                        "case {case_name}: command {name} declares different argument schemas: \
                         lua {lua_args}, stav {stav_args}"
                    ));
                }
            }
            (lua_args, stav_args) => out.push(format!(
                "case {case_name}: command {name} carries mismatched argument lists: \
                 lua {lua_args:?}, stav {stav_args:?}"
            )),
        }
    }
    out
}

/// Whether the frozen argument lists agree on name, kind, values and
/// optionality, order included. The stav side has no hint text, so a
/// hint only has to agree when the stav row carries one.
#[must_use]
fn args_match(lua_args: &serde_json::Value, stav_args: &serde_json::Value) -> bool {
    let (Some(lua_args), Some(stav_args)) = (lua_args.as_array(), stav_args.as_array()) else {
        return false;
    };
    if lua_args.len() != stav_args.len() {
        return false;
    }
    lua_args.iter().zip(stav_args.iter()).all(|(lua, stav)| {
        lua.get("name") == stav.get("name")
            && lua.get("kind") == stav.get("kind")
            && lua.get("values") == stav.get("values")
            && lua.get("optional") == stav.get("optional")
    })
}

/// The hatch keys warn on the Lua side, answer in the Lua keymap only,
/// never reach a single observer, and the plain key still runs on both
/// legs.
#[must_use]
fn hatch_keys_reach_zero_observers(golden: &Golden) -> Vec<String> {
    let case_name = golden.case.as_str();
    let mut out = Vec::new();
    let warnings = golden
        .lua
        .logs
        .iter()
        .filter(|(_, message)| message.contains("never fires"))
        .count();
    if warnings != 2 {
        out.push(format!(
            "case {case_name}: the lua leg logged {warnings} hatch warnings, not 2"
        ));
    }
    out.extend(key_link_failures_hatch(golden));
    for row in &golden.stav.observations {
        let Some(key) = row.get("key").and_then(serde_json::Value::as_str) else {
            out.push(format!(
                "case {case_name}: a frozen stav observation carries no key"
            ));
            continue;
        };
        let observed = row
            .get("observed")
            .and_then(serde_json::Value::as_array)
            .map_or(&[][..], Vec::as_slice);
        let consumed_any = observed
            .iter()
            .any(|verdict| verdict.get("consumed") == Some(&serde_json::Value::Bool(true)));
        if key == "x" {
            if observed.is_empty() || !consumed_any {
                out.push(format!(
                    "case {case_name}: the delivered key x reached no consuming observer"
                ));
            }
        } else if !observed.is_empty() {
            out.push(format!(
                "case {case_name}: the undelivered key {key} reached observers: {observed:?}"
            ));
        }
    }
    let lua_events = golden
        .lua
        .hooks
        .iter()
        .filter(|row| row.get("key").is_some());
    for row in lua_events {
        let verdicts = row
            .get("verdicts")
            .and_then(serde_json::Value::as_array)
            .map_or(&[][..], Vec::as_slice);
        let Some(last) = verdicts.last() else {
            out.push(format!(
                "case {case_name}: the lua hooks hold no verdict for the delivered key"
            ));
            continue;
        };
        if last != &serde_json::Value::Bool(true) {
            out.push(format!(
                "case {case_name}: the lua consuming hook did not consume the delivered key: \
                 verdicts {verdicts:?}"
            ));
        }
    }
    out
}

/// The hatch probes themselves: the quit and interrupt keys answer in
/// the Lua keymap only.
#[must_use]
fn key_link_failures_hatch(golden: &Golden) -> Vec<String> {
    let case_name = golden.case.as_str();
    let mut out = Vec::new();
    for lua in &golden.lua.keymap {
        let lhs = lua
            .get("lhs")
            .and_then(serde_json::Value::as_str)
            .unwrap_or("");
        let found = lua.get("found").and_then(serde_json::Value::as_bool);
        if found != Some(true) {
            out.push(format!(
                "case {case_name}: the hatch key {lhs} holds no lua mapping"
            ));
        }
    }
    for row in &golden.stav.routes {
        let kind = row
            .get("route")
            .and_then(|route| route.get("kind"))
            .and_then(serde_json::Value::as_str);
        if kind != Some("unbound") {
            out.push(format!(
                "case {case_name}: the registry answers a hatch key: {row}"
            ));
        }
    }
    out
}

/// The out-of-values argument is refused before any handler runs on
/// both legs: the registry refuses the typed resolution, the Lua
/// command reports an error naming the value, and no proposal reaches
/// the host.
#[must_use]
fn choice_refused_before_the_handler(golden: &Golden) -> Vec<String> {
    let case_name = golden.case.as_str();
    let mut out = Vec::new();
    let refused = golden
        .stav
        .resolved
        .first()
        .and_then(|entry| entry.get("refused"))
        .and_then(serde_json::Value::as_str);
    if refused != Some("not-in-choices") {
        out.push(format!(
            "case {case_name}: the stav leg did not refuse the choice: {refused:?}"
        ));
    }
    if !golden.stav.proposals.is_empty() {
        out.push(format!(
            "case {case_name}: the refused command still delivered {:?}",
            golden.stav.proposals
        ));
    }
    if !golden.lua.is_error {
        out.push(format!(
            "case {case_name}: the lua leg reported no error for the refused choice"
        ));
    }
    if !golden.lua.text.contains("east") {
        out.push(format!(
            "case {case_name}: the lua refusal text does not name the value: {:?}",
            golden.lua.text
        ));
    }
    if !golden.lua.notifies.is_empty() {
        out.push(format!(
            "case {case_name}: the lua handler ran despite the refusal: {:?}",
            golden.lua.notifies
        ));
    }
    out
}

/// The alias resolves to the same handler the plain name serves, and
/// the delivered proposal equals the Lua command output.
#[must_use]
fn alias_resolves_to_the_handler(golden: &Golden) -> Vec<String> {
    let case_name = golden.case.as_str();
    let mut out = Vec::new();
    let resolved = golden.stav.resolved.first();
    let id = resolved
        .and_then(|entry| entry.get("id"))
        .and_then(serde_json::Value::as_str);
    let Some(id) = id else {
        out.push(format!(
            "case {case_name}: the alias did not resolve: {resolved:?}"
        ));
        return out;
    };
    if id.rsplit('.').next() != Some("greet") {
        out.push(format!("case {case_name}: the alias resolved to {id}"));
    }
    if resolved
        .and_then(|entry| entry.get("input"))
        .and_then(serde_json::Value::as_str)
        != Some("name=sam")
    {
        out.push(format!(
            "case {case_name}: the alias input is not the serialized text argument: {resolved:?}"
        ));
    }
    if golden.stav.proposals.len() != 1 {
        out.push(format!(
            "case {case_name}: the aliased command delivered {:?}",
            golden.stav.proposals
        ));
    } else if golden.stav.proposals[0] != golden.lua.text {
        out.push(format!(
            "case {case_name}: the aliased proposal {:?} differs from the lua text {:?}",
            golden.stav.proposals[0], golden.lua.text
        ));
    }
    out
}

/// A handler that fails is refused on both legs: the Lua command
/// reports an error and the delivery reaches no proposal.
#[must_use]
fn handler_failure_refused_both(golden: &Golden) -> Vec<String> {
    let case_name = golden.case.as_str();
    let mut out = Vec::new();
    if !golden.lua.is_error {
        out.push(format!(
            "case {case_name}: the lua leg reported no error for the failing handler"
        ));
    }
    if !golden.stav.proposals.is_empty() {
        out.push(format!(
            "case {case_name}: the failing handler still delivered {:?}",
            golden.stav.proposals
        ));
    }
    if !golden
        .stav
        .refusals
        .iter()
        .any(|code| code == "preview-call")
    {
        out.push(format!(
            "case {case_name}: the stav leg did not record the refused delivery: {:?}",
            golden.stav.refusals
        ));
    }
    out
}

/// Every delivered key stops at the first consuming verdict on both
/// legs: within one list of verdicts at most one consumes and a
/// consuming verdict is the last one seen.
#[must_use]
fn verdicts_stop_at_the_first_consume(golden: &Golden) -> Vec<String> {
    let case_name = golden.case.as_str();
    let mut out = Vec::new();
    for row in &golden.stav.observations {
        let key = row
            .get("key")
            .and_then(serde_json::Value::as_str)
            .unwrap_or("");
        let observed = row
            .get("observed")
            .and_then(serde_json::Value::as_array)
            .cloned()
            .unwrap_or_default();
        let consumed: Vec<bool> = observed
            .iter()
            .filter_map(|verdict| verdict.get("consumed").and_then(serde_json::Value::as_bool))
            .collect();
        let trues = consumed.iter().filter(|consumed| **consumed).count();
        if trues > 1 || (trues == 1 && consumed.last() != Some(&true)) {
            out.push(format!(
                "case {case_name}: the observers of key {key} did not stop at the first consume: \
                 consumed {consumed:?}"
            ));
        }
    }
    for row in &golden.lua.hooks {
        let Some(verdicts) = row.get("verdicts").and_then(serde_json::Value::as_array) else {
            continue;
        };
        let consumed: Vec<bool> = verdicts
            .iter()
            .filter_map(serde_json::Value::as_bool)
            .collect();
        let trues = consumed.iter().filter(|consumed| **consumed).count();
        if trues > 1 || (trues == 1 && consumed.last() != Some(&true)) {
            out.push(format!(
                "case {case_name}: the lua hooks did not stop at the first consume: \
                 verdicts {verdicts:?}"
            ));
        }
    }
    out
}

/// The `off` returned by one registration removes exactly its own
/// hook: one hook remains on the Lua side, and the reload removed the
/// package's own observer so only the surviving observer answers.
#[must_use]
fn off_removes_exactly_its_own(case: &Case, golden: &Golden) -> Vec<String> {
    let case_name = golden.case.as_str();
    let mut out = Vec::new();
    let remaining = golden
        .lua
        .hooks
        .iter()
        .find_map(|row| row.get("remaining").and_then(serde_json::Value::as_u64));
    if remaining != Some(1) {
        out.push(format!(
            "case {case_name}: the lua leg holds {remaining:?} hooks after the offs, not 1"
        ));
    }
    for row in &golden.lua.hooks {
        let Some(verdicts) = row.get("verdicts").and_then(serde_json::Value::as_array) else {
            continue;
        };
        let matches = verdicts.len() == 1 && verdicts[0] == serde_json::Value::Bool(true);
        if !matches {
            out.push(format!(
                "case {case_name}: the delivered key reached {verdicts:?}, not exactly the \
                 surviving hook"
            ));
        }
    }
    for row in &golden.stav.observations {
        let key = row
            .get("key")
            .and_then(serde_json::Value::as_str)
            .unwrap_or("");
        let observed = row
            .get("observed")
            .and_then(serde_json::Value::as_array)
            .cloned()
            .unwrap_or_default();
        let owner = serde_json::Value::String(case.owner.clone());
        let foreign = observed
            .iter()
            .any(|verdict| verdict.get("owner") != Some(&owner));
        if foreign {
            out.push(format!(
                "case {case_name}: the removed observer of key {key} still answers: {observed:?}"
            ));
        }
        if observed.len() != 1 {
            out.push(format!(
                "case {case_name}: the delivered key {key} reached {} observers, not exactly the \
                 surviving one",
                observed.len()
            ));
        }
    }
    out
}

/// A late or slow verdict passes the key through on both legs: the Lua
/// hook times out once with exactly one warning, and the observer with
/// an expired deadline consumes nothing.
#[must_use]
fn a_late_or_slow_verdict_passes_through(golden: &Golden) -> Vec<String> {
    let case_name = golden.case.as_str();
    let mut out = Vec::new();
    let warnings = golden
        .lua
        .logs
        .iter()
        .filter(|(_, message)| message.contains("no verdict within"))
        .count();
    if warnings != 1 {
        out.push(format!(
            "case {case_name}: the lua leg warned {warnings} times about slow hooks, not once"
        ));
    }
    let mut saw_pass = false;
    for row in &golden.lua.hooks {
        let Some(verdicts) = row.get("verdicts").and_then(serde_json::Value::as_array) else {
            continue;
        };
        let consumed: Vec<bool> = verdicts
            .iter()
            .filter_map(serde_json::Value::as_bool)
            .collect();
        if consumed.contains(&true) {
            saw_pass = true;
        }
    }
    if !saw_pass {
        out.push(format!(
            "case {case_name}: no lua hook consumed the key it answered in time"
        ));
    }
    for row in &golden.stav.observations {
        let key = row
            .get("key")
            .and_then(serde_json::Value::as_str)
            .unwrap_or("");
        let observed = row
            .get("observed")
            .and_then(serde_json::Value::as_array)
            .cloned()
            .unwrap_or_default();
        let consumed = observed
            .iter()
            .any(|verdict| verdict.get("consumed") == Some(&serde_json::Value::Bool(true)));
        if consumed {
            out.push(format!(
                "case {case_name}: the late observer of key {key} still consumed the key"
            ));
        }
    }
    out
}

/// The removal must be refused the second time: the first merge
/// removes the binding, the second names a binding that no longer
/// exists, and neither leg answers the removed key afterwards.
#[must_use]
fn removal_refused_the_second_time(golden: &Golden) -> Vec<String> {
    let case_name = golden.case.as_str();
    let mut out = Vec::new();
    if golden.stav.refusals != ["remove-missing"] {
        out.push(format!(
            "case {case_name}: the second merge was not refused: {:?}",
            golden.stav.refusals
        ));
    }
    let first = golden
        .lua
        .structured
        .get("first")
        .and_then(serde_json::Value::as_str)
        .unwrap_or("");
    let second = golden
        .lua
        .structured
        .get("second")
        .and_then(serde_json::Value::as_str)
        .unwrap_or("");
    if !first.is_empty() {
        out.push(format!(
            "case {case_name}: the first lua deletion failed: {first}"
        ));
    }
    if second.is_empty() || !second.contains("no mapping") {
        out.push(format!(
            "case {case_name}: the second lua deletion did not report a missing mapping: {second}"
        ));
    }
    for row in &golden.stav.routes {
        let kind = row
            .get("route")
            .and_then(|route| route.get("kind"))
            .and_then(serde_json::Value::as_str);
        if kind != Some("unbound") {
            out.push(format!(
                "case {case_name}: the registry still answers the removed key: {row}"
            ));
        }
    }
    out
}

/// Replacing a binding inside one layer is refused, while a later
/// layer replaces the same key silently.
#[must_use]
fn replace_refused_in_layer(case: &Case, golden: &Golden) -> Vec<String> {
    let case_name = golden.case.as_str();
    let mut out = Vec::new();
    if !golden
        .stav
        .refusals
        .iter()
        .any(|code| code == "declaration-check")
    {
        out.push(format!(
            "case {case_name}: the double binding was not refused at declaration check: {:?}",
            golden.stav.refusals
        ));
    }
    let second = golden
        .lua
        .structured
        .get("notes")
        .and_then(|notes| notes.get("del_error"))
        .and_then(serde_json::Value::as_str)
        .unwrap_or("");
    if !second.contains("no mapping") {
        out.push(format!(
            "case {case_name}: the lua leg froze no refusal for the double delete: {second}"
        ));
    }
    out.extend(key_link_failures(case, golden));
    out
}

/// The action surface is pinned: the Lua action count equals the
/// registry action count, the surface is read-only from Lua, the
/// scroll action is a callable, and a plain action is not.
#[must_use]
fn the_action_surface_is_pinned(golden: &Golden) -> Vec<String> {
    let case_name = golden.case.as_str();
    let mut out = Vec::new();
    let count = golden
        .lua
        .structured
        .get("count")
        .and_then(serde_json::Value::as_u64);
    if count != Some(golden.stav.actions.len() as u64) {
        out.push(format!(
            "case {case_name}: the lua action count {count:?} differs from the registry table \
             len {}",
            golden.stav.actions.len()
        ));
    }
    if golden.stav.actions.is_empty() {
        out.push(format!(
            "case {case_name}: the registry froze no action rows"
        ));
    }
    for field in ["readonly", "scroll_callable", "openhelp_not_callable"] {
        match golden.lua.structured.get(field) {
            Some(serde_json::Value::Bool(true)) => {}
            other => out.push(format!(
                "case {case_name}: the lua surface pin {field} froze as {other:?}"
            )),
        }
    }
    out
}

/// The built-in default layers agree: every embedded default the Lua
/// keymap holds exists in the registry with the same mode, lhs, action
/// and count, and every registry built-in default exists in the Lua
/// keymap. Each Lua default carries a description and a help group.
#[must_use]
fn the_default_layers_match(golden: &Golden) -> Vec<String> {
    let case_name = golden.case.as_str();
    let mut out = Vec::new();
    let mut lua_defaults = std::collections::BTreeMap::new();
    for row in &golden.lua.keymap {
        if row.get("owner").and_then(serde_json::Value::as_str) != Some("defaults") {
            continue;
        }
        let Some((mode, lhs, rhs)) = row_shape(row) else {
            out.push(format!(
                "case {case_name}: a frozen default lua row carries no shape: {row}"
            ));
            continue;
        };
        if row
            .get("desc")
            .and_then(serde_json::Value::as_str)
            .is_none_or(str::is_empty)
            || row
                .get("group")
                .and_then(serde_json::Value::as_str)
                .is_none_or(str::is_empty)
        {
            out.push(format!(
                "case {case_name}: the lua default {mode} {lhs} carries no description or group"
            ));
        }
        let action = rhs
            .get("name")
            .and_then(serde_json::Value::as_str)
            .map(str::to_owned);
        let count = rhs.get("count").cloned();
        lua_defaults.insert((mode, lhs), (action, count));
    }
    if lua_defaults.is_empty() {
        out.push(format!(
            "case {case_name}: the lua leg froze no default mappings"
        ));
    }
    let mut stav_defaults = std::collections::BTreeMap::new();
    for row in &golden.stav.bindings {
        if row.get("layer").and_then(serde_json::Value::as_u64) != Some(0) {
            continue;
        }
        let Some(mode) = row.get("mode").and_then(serde_json::Value::as_str) else {
            continue;
        };
        let Some(lhs) = row.get("lhs").and_then(serde_json::Value::as_str) else {
            continue;
        };
        let rhs = row.get("rhs").cloned().unwrap_or(serde_json::Value::Null);
        let action = rhs
            .get("name")
            .and_then(serde_json::Value::as_str)
            .map(str::to_owned);
        let count = rhs.get("count").cloned();
        stav_defaults.insert((mode.to_owned(), lhs.to_owned()), (action, count));
    }
    if stav_defaults.is_empty() {
        out.push(format!(
            "case {case_name}: the registry froze no built-in default bindings"
        ));
    }
    for (key, (action, count)) in &lua_defaults {
        match stav_defaults.get(key) {
            Some((stav_action, stav_count)) => {
                if action != stav_action || *count != *stav_count {
                    out.push(format!(
                        "case {case_name}: the default {} {} disagrees: \
                         lua {action:?} {count:?}, stav {stav_action:?} {stav_count:?}",
                        key.0, key.1
                    ));
                }
            }
            None => out.push(format!(
                "case {case_name}: the lua default {} {} holds no registry binding",
                key.0, key.1
            )),
        }
    }
    for key in stav_defaults.keys() {
        if !lua_defaults.contains_key(key) {
            out.push(format!(
                "case {case_name}: the registry default {} {} holds no lua mapping",
                key.0, key.1
            ));
        }
    }
    out
}

/// The (mode, lhs, rhs) shape of one frozen Lua keymap row.
#[must_use]
fn row_shape(row: &serde_json::Value) -> Option<(String, String, serde_json::Value)> {
    let mode = row.get("mode").and_then(serde_json::Value::as_str)?;
    let lhs = row.get("lhs").and_then(serde_json::Value::as_str)?;
    let rhs = row.get("rhs")?.clone();
    Some((mode.to_owned(), lhs.to_owned(), rhs))
}

/// The local handler name of one frozen Stav hook id: the part after
/// the owner dot.
#[must_use]
fn hook_local(id: &str) -> &str {
    id.rsplit('.').next().unwrap_or(id)
}

/// Pair the typed option audit of the stav leg with the lua audit of
/// the same steps, comparing every row except the source label.
#[must_use]
fn the_option_audits_agree(_case: &Case, golden: &Golden) -> Vec<String> {
    let case_name = golden.case.as_str();
    let mut out = Vec::new();
    let lua_rows = golden
        .lua
        .structured
        .get("rows")
        .and_then(serde_json::Value::as_array);
    let Some(lua_rows) = lua_rows else {
        out.push(format!(
            "case {case_name}: the lua side kept no option rows"
        ));
        return out;
    };
    if lua_rows.len() != golden.stav.options.len() {
        out.push(format!(
            "case {case_name}: {} lua rows against {} stav rows",
            lua_rows.len(),
            golden.stav.options.len()
        ));
        return out;
    }
    for (index, (lua_row, stav_row)) in lua_rows.iter().zip(golden.stav.options.iter()).enumerate()
    {
        if string_of(lua_row, "step").as_deref() != string_of(stav_row, "step").as_deref() {
            out.push(format!(
                "case {case_name}: row {index} disagrees on the step"
            ));
            continue;
        }
        if string_of(lua_row, "name").as_deref() != string_of(stav_row, "name").as_deref() {
            out.push(format!(
                "case {case_name}: row {index} disagrees on the option"
            ));
            continue;
        }
        if string_of(stav_row, "step").as_deref() == Some("refused") {
            let (Some(lua_refusal), Some(stav_refusal)) = (
                string_of(lua_row, "refusal"),
                string_of(stav_row, "refusal"),
            ) else {
                out.push(format!(
                    "case {case_name}: row {index} keeps no refusal text"
                ));
                continue;
            };
            if !lua_refusal.contains(stav_refusal.as_str()) {
                out.push(format!(
                    "case {case_name}: row {index} does not name {stav_refusal}"
                ));
            }
            continue;
        }
        if lua_row.get("value") != stav_row.get("value") {
            out.push(format!(
                "case {case_name}: row {index} stores a different value"
            ));
        }
    }
    out
}

/// Pair the planned package settings of the stav leg with the lua
/// notices the same settings produced, and require no field to leak
/// between packages.
#[must_use]
fn the_package_settings_are_isolated(_case: &Case, golden: &Golden) -> Vec<String> {
    let case_name = golden.case.as_str();
    let mut out = Vec::new();
    let Some(row) = golden.stav.generations.first() else {
        out.push(format!(
            "case {case_name}: the stav side planned no generation"
        ));
        return out;
    };
    let Some(planned) = row.get("packages").and_then(serde_json::Value::as_object) else {
        out.push(format!("case {case_name}: the stav plan names no packages"));
        return out;
    };
    if golden.lua.fires.len() != 1 || golden.stav.fires.len() != 1 {
        out.push(format!(
            "case {case_name}: the isolation case pairs one fire"
        ));
        return out;
    }
    let notices = fire_names(&golden.lua.fires[0], "notifies");
    if notices.len() != planned.len() {
        out.push(format!(
            "case {case_name}: {} lua notices against {} planned packages",
            notices.len(),
            planned.len()
        ));
        return out;
    }
    let mut owners = BTreeMap::new();
    for notice in &notices {
        let Some((name, fields)) = notice.split_once(' ') else {
            out.push(format!(
                "case {case_name}: the notice {notice:?} names no fields"
            ));
            continue;
        };
        let fields: Vec<&str> = fields.split(", ").collect();
        let Some(shape) = planned.get(name).and_then(serde_json::Value::as_object) else {
            out.push(format!(
                "case {case_name}: the lua side named the unknown package {name}"
            ));
            continue;
        };
        let planned_fields: Vec<&str> = shape.keys().map(String::as_str).collect();
        if fields != planned_fields {
            out.push(format!(
                "case {case_name}: package {name} saw {fields:?} against {planned_fields:?}"
            ));
        }
        for field in fields {
            if owners.insert(field, name).is_some() {
                out.push(format!(
                    "case {case_name}: the field {field} leaked between packages"
                ));
            }
        }
    }
    out
}

/// Require the switched stage to serve its own generation while the
/// fired hooks stay pinned to the generation that answered them.
#[must_use]
fn a_mode_switch_serves_its_own_generation(case: &Case, golden: &Golden) -> Vec<String> {
    let case_name = golden.case.as_str();
    let mut out = Vec::new();
    let stage = |name: &str| {
        golden
            .stav
            .generations
            .iter()
            .find(|row| string_of(row, "stage").as_deref() == Some(name))
    };
    let (Some(initial), Some(switched)) = (stage("initial"), stage("switched")) else {
        out.push(format!(
            "case {case_name}: the switch case freezes both stages"
        ));
        return out;
    };
    let generation_of =
        |row: &serde_json::Value| row.get("generation").and_then(serde_json::Value::as_u64);
    let (Some(first), Some(second)) = (generation_of(initial), generation_of(switched)) else {
        out.push(format!(
            "case {case_name}: the stages carry no generation ids"
        ));
        return out;
    };
    if first == second {
        out.push(format!(
            "case {case_name}: the switch reused generation {first}"
        ));
    }
    if string_of(switched, "mode").is_none_or(|mode| mode.is_empty()) {
        out.push(format!("case {case_name}: the switch activated no mode"));
    }
    let initial_order = fire_names(initial, "order");
    let switched_order = fire_names(switched, "order");
    if initial_order.is_empty() || initial_order == switched_order {
        out.push(format!("case {case_name}: the switch changed no order"));
    }
    if golden.stav.fires.len() != case.hook_fires.len() {
        out.push(format!(
            "case {case_name}: {} fires against {} planned fires",
            golden.stav.fires.len(),
            case.hook_fires.len()
        ));
    }
    out
}

/// Hold the refusal codes the stav leg observed against the pieces the
/// lua fixture froze: same count, same order, every piece a
/// composition refusal code.
#[must_use]
fn the_composition_refusals_match(case: &Case, golden: &Golden) -> Vec<String> {
    let case_name = case.name.as_str();
    let mut out = Vec::new();
    let pieces: Option<Vec<String>> = golden
        .lua
        .structured
        .get("pieces")
        .and_then(serde_json::Value::as_array)
        .map(|values| {
            values
                .iter()
                .filter_map(serde_json::Value::as_str)
                .map(str::to_owned)
                .collect()
        });
    let Some(pieces) = pieces else {
        out.push(format!(
            "case {case_name}: the lua side froze no refusal pieces"
        ));
        return out;
    };
    if pieces.len() != golden.stav.refusals.len() {
        out.push(format!(
            "case {case_name}: {} frozen pieces against {} observed refusals",
            pieces.len(),
            golden.stav.refusals.len()
        ));
        return out;
    }
    for (index, (piece, code)) in pieces.iter().zip(&golden.stav.refusals).enumerate() {
        if piece != code {
            out.push(format!(
                "case {case_name}: refusal {index} froze {piece} against {code}"
            ));
        }
        if !piece.starts_with("composition-") {
            out.push(format!(
                "case {case_name}: refusal {index} {piece} is not a composition refusal"
            ));
        }
    }
    out
}

/// The string of one frozen row field.
#[must_use]
fn string_of(row: &serde_json::Value, key: &str) -> Option<String> {
    row.get(key)
        .and_then(serde_json::Value::as_str)
        .map(str::to_owned)
}

/// The strings of one frozen fire row field.
#[must_use]
fn fire_names(row: &serde_json::Value, key: &str) -> Vec<String> {
    row.get(key)
        .and_then(serde_json::Value::as_array)
        .map(|values| {
            values
                .iter()
                .filter_map(serde_json::Value::as_str)
                .map(str::to_owned)
                .collect()
        })
        .unwrap_or_default()
}

/// The frozen fire row of one leg at `index`.
#[must_use]
fn fire_row(rows: &[serde_json::Value], index: usize) -> Option<&serde_json::Value> {
    rows.get(index)
}

/// The notified Lua names and asked Stav ids of one paired fire, with
/// the subscriber counts around it.
#[must_use]
fn paired_fire_counts(
    case_name: &str,
    index: usize,
    lua: &serde_json::Value,
    stav: &serde_json::Value,
) -> Vec<String> {
    let mut out = Vec::new();
    let lua_names = fire_names(lua, "notifies");
    let stav_ran = fire_names(stav, "ran");
    if lua_names.len() != stav_ran.len() {
        out.push(format!(
            "case {case_name}: fire {index} ran different handler counts: \
             lua {} {:?}, stav {} {:?}",
            lua_names.len(),
            lua_names,
            stav_ran.len(),
            stav_ran
        ));
        return out;
    }
    for (position, name) in lua_names.iter().enumerate() {
        if hook_local(&stav_ran[position]) != name {
            out.push(format!(
                "case {case_name}: fire {index} position {position} disagrees: \
                 lua {name}, stav {}",
                stav_ran[position]
            ));
        }
    }
    let lua_before = lua.get("before").and_then(serde_json::Value::as_u64);
    let stav_before = stav.get("before").and_then(serde_json::Value::as_u64);
    if lua_before != stav_before {
        out.push(format!(
            "case {case_name}: fire {index} before-count disagrees: \
             lua {lua_before:?}, stav {stav_before:?}"
        ));
    }
    let lua_remaining = lua.get("remaining").and_then(serde_json::Value::as_u64);
    let stav_remaining = stav.get("remaining").and_then(serde_json::Value::as_u64);
    if lua_remaining != stav_remaining {
        out.push(format!(
            "case {case_name}: fire {index} remaining-count disagrees: \
             lua {lua_remaining:?}, stav {stav_remaining:?}"
        ));
    }
    out
}

/// Compare the paired hook fires: per fire, the notified Lua handlers
/// and the asked Stav handlers agree in count and order (a Stav id
/// suffix-matches its Lua name), and the subscriber counts around the
/// fire agree.
#[must_use]
fn hook_dispatch_counts_match(golden: &Golden) -> Vec<String> {
    let case_name = golden.case.as_str();
    let mut out = Vec::new();
    if golden.lua.fires.is_empty() || golden.stav.fires.is_empty() {
        return vec![format!(
            "case {case_name}: the case names hook fires but a leg froze none"
        )];
    }
    if golden.lua.fires.len() != golden.stav.fires.len() {
        out.push(format!(
            "case {case_name}: the legs froze different fire counts: lua {}, stav {}",
            golden.lua.fires.len(),
            golden.stav.fires.len()
        ));
        return out;
    }
    for index in 0..golden.lua.fires.len() {
        let Some(lua) = fire_row(&golden.lua.fires, index) else {
            continue;
        };
        let Some(stav) = fire_row(&golden.stav.fires, index) else {
            continue;
        };
        out.extend(paired_fire_counts(case_name, index, lua, stav));
    }
    out
}

/// A later-declared handler raised to a higher priority is asked
/// first on the Stav side, while the Lua surface keeps its creation
/// order: the approved difference the pair documents.
#[must_use]
fn hook_priority_promotes(golden: &Golden) -> Vec<String> {
    let case_name = golden.case.as_str();
    let mut out = Vec::new();
    if golden.lua.fires.len() != 2 || golden.stav.fires.len() != 2 {
        return vec![format!(
            "case {case_name}: the priority pair needs two fires on both legs"
        )];
    }
    let lua_first = fire_names(&golden.lua.fires[0], "notifies");
    let lua_second = fire_names(&golden.lua.fires[1], "notifies");
    let stav_first = fire_names(&golden.stav.fires[0], "ran");
    let stav_second = fire_names(&golden.stav.fires[1], "ran");
    if lua_first.len() != 2 || stav_first.len() != 2 {
        out.push(format!(
            "case {case_name}: fire 0 asked two handlers: lua {lua_first:?}, stav {stav_first:?}"
        ));
        return out;
    }
    for (position, name) in lua_first.iter().enumerate() {
        if hook_local(&stav_first[position]) != name {
            out.push(format!(
                "case {case_name}: the first fire ran the layers in a different \
                 order: lua {lua_first:?}, stav {stav_first:?}"
            ));
        }
    }
    if lua_second != lua_first {
        out.push(format!(
            "case {case_name}: the lua creation order changed across fires: \
             {lua_first:?} then {lua_second:?}"
        ));
    }
    if stav_second == stav_first {
        out.push(format!(
            "case {case_name}: the stav order did not change across fires: {stav_second:?}"
        ));
    }
    let Some(promoted) = stav_second.first() else {
        return out;
    };
    if hook_local(promoted) != lua_first[1] {
        out.push(format!(
            "case {case_name}: the promoted handler is not the later one: \
             {promoted} against lua {lua_first:?}"
        ));
    }
    out
}

/// The plugin layers of both surfaces agree in order and the extra
/// Lua user layer follows them: the Stav harness wires no user hook
/// layer, so its third handler is a documented difference.
#[must_use]
fn hook_load_order_user_layer(golden: &Golden) -> Vec<String> {
    let case_name = golden.case.as_str();
    let mut out = Vec::new();
    if golden.lua.fires.len() != 1 || golden.stav.fires.len() != 1 {
        return vec![format!(
            "case {case_name}: the load-order case pairs one fire"
        )];
    }
    let lua_names = fire_names(&golden.lua.fires[0], "notifies");
    let stav_ran = fire_names(&golden.stav.fires[0], "ran");
    if stav_ran.len() != 2 || lua_names.len() < 3 {
        out.push(format!(
            "case {case_name}: the layered fire asked the two plugin layers and \
             the user layer: lua {lua_names:?}, stav {stav_ran:?}"
        ));
        return out;
    }
    // The harness loads the fixture directory and the plugin directory
    // as two passes, and each pass re-runs the trusted user init, so
    // the Lua user handler registers twice: the order claim is that
    // the fixture handler precedes the plugin handler, which precedes
    // the user handler's final registration. The Stav registry holds
    // the two package layers once, in load order.
    for (position, name) in stav_ran.iter().enumerate() {
        if hook_local(name) != ["a", "b"][position] {
            out.push(format!(
                "case {case_name}: the plugin layers ran in load order: \
                 {stav_ran:?}"
            ));
        }
    }
    let user_last = lua_names.last().map(String::as_str);
    if user_last != Some("c") {
        out.push(format!(
            "case {case_name}: the user layer answered last: {lua_names:?}"
        ));
    }
    let plugin_order = lua_names
        .iter()
        .position(|name| name == "a")
        .zip(lua_names.iter().position(|name| name == "b"));
    match plugin_order {
        Some((a, b)) if a < b && b < lua_names.len() - 1 => {}
        _ => out.push(format!(
            "case {case_name}: the fixture and plugin layers ran before the \
             user layer: {lua_names:?}"
        )),
    }
    out
}

/// The per-fire comparison of the transform chain: the asked handlers
/// agree in order and the final payloads agree.
#[must_use]
fn paired_transform_fire(
    case_name: &str,
    index: usize,
    lua: &serde_json::Value,
    stav: &serde_json::Value,
    initial: u64,
) -> Vec<String> {
    let mut out = Vec::new();
    let lua_names = fire_names(lua, "notifies");
    let stav_ran = fire_names(stav, "ran");
    if lua_names.len() != stav_ran.len() {
        out.push(format!(
            "case {case_name}: fire {index} asked different handler counts: \
             lua {lua_names:?}, stav {stav_ran:?}"
        ));
        return out;
    }
    for (position, name) in lua_names.iter().enumerate() {
        if hook_local(&stav_ran[position]) != name {
            out.push(format!(
                "case {case_name}: fire {index} position {position} disagrees: \
                 lua {name}, stav {}",
                stav_ran[position]
            ));
        }
    }
    let lua_payload = lua
        .get("payload")
        .and_then(serde_json::Value::as_str)
        .unwrap_or("");
    let stav_payload = stav
        .get("payload")
        .and_then(serde_json::Value::as_str)
        .unwrap_or("");
    if lua_payload != stav_payload {
        out.push(format!(
            "case {case_name}: fire {index} chained to a different payload: \
             lua {lua_payload:?}, stav {stav_payload:?}"
        ));
    }
    out.extend(paired_changes(
        case_name,
        index,
        stav,
        stav_payload,
        initial,
    ));
    out
}

/// The change rows of one transform fire: they chain byte counts from
/// the manifest payload through every handler to the final payload.
#[must_use]
fn paired_changes(
    case_name: &str,
    index: usize,
    stav: &serde_json::Value,
    payload: &str,
    initial: u64,
) -> Vec<String> {
    let mut out = Vec::new();
    let changes: Vec<(u64, u64)> = stav
        .get("changes")
        .and_then(serde_json::Value::as_array)
        .map(|values| {
            values
                .iter()
                .map(|change| {
                    (
                        change
                            .get("before_bytes")
                            .and_then(serde_json::Value::as_u64)
                            .unwrap_or_default(),
                        change
                            .get("after_bytes")
                            .and_then(serde_json::Value::as_u64)
                            .unwrap_or_default(),
                    )
                })
                .collect()
        })
        .unwrap_or_default();
    if changes.is_empty() {
        out.push(format!(
            "case {case_name}: fire {index} froze no transform changes"
        ));
        return out;
    }
    if changes[0].0 != initial {
        out.push(format!(
            "case {case_name}: fire {index} first change starts at {} not the \
             manifest payload of {initial}",
            changes[0].0
        ));
    }
    for pair in changes.windows(2) {
        if pair[0].1 != pair[1].0 {
            out.push(format!(
                "case {case_name}: fire {index} changes are not chained: {} ends \
                 where {} does not start",
                pair[0].1, pair[1].0
            ));
        }
    }
    let final_bytes = changes
        .last()
        .map(|change| usize::try_from(change.1).unwrap_or(0))
        .unwrap_or_default();
    if final_bytes != payload.len() {
        out.push(format!(
            "case {case_name}: fire {index} last change does not end at the final \
             payload: {final_bytes} against {payload:?}"
        ));
    }
    out
}

/// Transform handlers chain in load order: the asked handlers agree,
/// the final payloads agree, and the Stav changes chain byte counts
/// from the manifest payload through every handler.
#[must_use]
fn hook_transform_chains_in_load_order(case: &Case, golden: &Golden) -> Vec<String> {
    let case_name = golden.case.as_str();
    let mut out = Vec::new();
    if golden.lua.fires.len() != golden.stav.fires.len() || golden.lua.fires.is_empty() {
        return vec![format!(
            "case {case_name}: the legs froze different fire counts for the \
             transform chain"
        )];
    }
    for index in 0..golden.lua.fires.len() {
        let Some(lua) = fire_row(&golden.lua.fires, index) else {
            continue;
        };
        let Some(stav) = fire_row(&golden.stav.fires, index) else {
            continue;
        };
        let initial = match &case.hook_fires[index].payload {
            serde_json::Value::String(text) => text.len() as u64,
            other => serde_json::to_string(other).map_or(0, |text| text.len() as u64),
        };
        out.extend(paired_transform_fire(case_name, index, lua, stav, initial));
    }
    out
}
/// The denied shape of one guard fire: the verdict carries the named
/// reason and the failure row that produced it.
#[must_use]
fn guarded_fire_deny(
    case_name: &str,
    index: usize,
    stav: &serde_json::Value,
    denies: &str,
) -> Vec<String> {
    let mut out = Vec::new();
    let Some(verdict) = stav.get("verdict") else {
        return vec![format!(
            "case {case_name}: fire {index} froze no verdict for the expected \
             deny of {denies}"
        )];
    };
    let reason = verdict
        .get("verdict")
        .and_then(|verdict| verdict.get("deny"))
        .and_then(serde_json::Value::as_str)
        .unwrap_or("");
    if reason != denies {
        out.push(format!(
            "case {case_name}: fire {index} denied with {reason:?}, not {denies:?}"
        ));
    }
    let failures = stav
        .get("failures")
        .and_then(serde_json::Value::as_array)
        .cloned()
        .unwrap_or_default();
    let fault_row = |fault: &str| {
        failures
            .iter()
            .any(|failure| failure.get("fault").and_then(serde_json::Value::as_str) == Some(fault))
    };
    if denies == "handler fault" && failures.is_empty() {
        out.push(format!(
            "case {case_name}: fire {index} denied for a fault but froze no \
             failure row"
        ));
    }
    if denies == "fuel" && !fault_row("fuel") {
        out.push(format!(
            "case {case_name}: fire {index} denied for fuel without a fuel \
             failure row"
        ));
    }
    if denies == "timeout" && !fault_row("timeout") {
        out.push(format!(
            "case {case_name}: fire {index} denied for a timeout without a \
             timeout failure row"
        ));
    }
    out
}

/// The stopping shape of one guard fire: the first verdict stops the
/// point at one handler on both surfaces, through the guard deny or
/// the veto cancel.
#[must_use]
fn guarded_fire_stop(
    case_name: &str,
    index: usize,
    lua: &serde_json::Value,
    stav: &serde_json::Value,
) -> Vec<String> {
    let mut out = Vec::new();
    let ran = fire_names(stav, "ran");
    let reason = stav
        .get("verdict")
        .and_then(|verdict| verdict.get("verdict"))
        .and_then(|verdict| verdict.get("deny"))
        .and_then(serde_json::Value::as_str)
        .unwrap_or("");
    if ran.len() != 1 || reason.is_empty() {
        out.push(format!(
            "case {case_name}: fire {index} did not stop at the first verdict: \
             ran {ran:?}, verdict {:?}",
            stav.get("verdict")
        ));
    }
    let lua_names = fire_names(lua, "notifies");
    let lua_stopped = lua.get("stopped").and_then(serde_json::Value::as_bool);
    let lua_cancelled = lua.get("op").and_then(serde_json::Value::as_str) == Some("cancel");
    if lua_names.len() != 1 || !(lua_stopped == Some(true) || lua_cancelled) {
        out.push(format!(
            "case {case_name}: fire {index} lua side did not stop at one \
             handler: ran {lua_names:?}, stopped {lua_stopped:?}"
        ));
    }
    out
}

/// The tightening shape of one guard fire: the verdict and the veto
/// patch carry the same target, named deny on the Stav surface and
/// patch on the Lua surface.
#[must_use]
fn guarded_fire_tighten(
    case_name: &str,
    index: usize,
    lua: &serde_json::Value,
    stav: &serde_json::Value,
    tightens: &str,
) -> Vec<String> {
    let mut out = Vec::new();
    let target = stav
        .get("verdict")
        .and_then(|verdict| verdict.get("verdict"))
        .and_then(|verdict| verdict.get("tighten"))
        .and_then(serde_json::Value::as_str)
        .unwrap_or("");
    if target != tightens {
        out.push(format!(
            "case {case_name}: fire {index} tightened to {target:?}, not \
             {tightens:?}"
        ));
    }
    let lua_target = lua
        .get("target")
        .and_then(serde_json::Value::as_str)
        .unwrap_or("");
    let lua_op = lua.get("op").and_then(serde_json::Value::as_str);
    if lua_op != Some("patch") || lua_target != tightens {
        out.push(format!(
            "case {case_name}: fire {index} lua side did not patch the same \
             target: op {lua_op:?}, target {lua_target:?}"
        ));
    }
    out
}

/// The guard matrix: each manifest fire names its expected shape and
/// the frozen rows must carry it, with the Lua comparison the shape
/// allows. A fire that names no shape fails the manifest, so no fire
/// skips the matrix silently.
#[must_use]
fn hook_guard_matrix(case: &Case, golden: &Golden) -> Vec<String> {
    let case_name = golden.case.as_str();
    let mut out = Vec::new();
    if golden.lua.fires.len() != case.hook_fires.len()
        || golden.stav.fires.len() != case.hook_fires.len()
    {
        return vec![format!(
            "case {case_name}: the legs froze a different fire count than the \
             manifest names"
        )];
    }
    for (index, fire) in case.hook_fires.iter().enumerate() {
        if fire.denies.is_empty() && !fire.stops && fire.tightens.is_empty() {
            out.push(format!(
                "case {case_name}: fire {index} names no expected guard shape"
            ));
            continue;
        }
        let Some(lua) = fire_row(&golden.lua.fires, index) else {
            continue;
        };
        let Some(stav) = fire_row(&golden.stav.fires, index) else {
            continue;
        };
        if !fire.denies.is_empty() {
            out.extend(guarded_fire_deny(case_name, index, stav, &fire.denies));
        } else if fire.stops {
            out.extend(guarded_fire_stop(case_name, index, lua, stav));
        } else {
            out.extend(guarded_fire_tighten(
                case_name,
                index,
                lua,
                stav,
                &fire.tightens,
            ));
        }
    }
    out
}
/// Untrusted registrations without the context capability are refused
/// on the Stav surface, the Lua surface warns and refuses, and the
/// trusted registration both surfaces keep runs on the fire.
#[must_use]
fn hook_context_gate(golden: &Golden) -> Vec<String> {
    let case_name = golden.case.as_str();
    let mut out = Vec::new();
    if !golden
        .stav
        .refusals
        .iter()
        .any(|code| code == "declaration-hook-capability")
    {
        out.push(format!(
            "case {case_name}: the missing-context package was not refused: \
             {:?}",
            golden.stav.refusals
        ));
    }
    if golden
        .stav
        .refusals
        .iter()
        .any(|code| code.is_empty() || code == "merged")
    {
        out.push(format!(
            "case {case_name}: a gate refusal merged: {:?}",
            golden.stav.refusals
        ));
    }
    let warned = golden
        .lua
        .logs
        .iter()
        .filter(|(_, message)| message.contains("context"))
        .count();
    if warned == 0 {
        out.push(format!(
            "case {case_name}: the lua leg logged no context warning"
        ));
    }
    if golden.lua.fires.len() != 1 || golden.stav.fires.len() != 1 {
        out.push(format!(
            "case {case_name}: the gate case pairs one granted fire"
        ));
        return out;
    }
    let lua_names = fire_names(&golden.lua.fires[0], "notifies");
    let stav_ran = fire_names(&golden.stav.fires[0], "ran");
    if lua_names.len() != 1 || stav_ran.len() != 1 {
        out.push(format!(
            "case {case_name}: the granted fire ran one handler on both legs: \
             lua {lua_names:?}, stav {stav_ran:?}"
        ));
    }
    out
}

/// Every declared refusal refused, and the accepted declarations both
/// surfaces keep run on the fire.
#[must_use]
fn hook_check_refuses(case: &Case, golden: &Golden) -> Vec<String> {
    let case_name = golden.case.as_str();
    let mut out = Vec::new();
    if golden.stav.refusals.len() != case.refusals.len() {
        out.push(format!(
            "case {case_name}: froze {} refusal codes for {} variants: {:?}",
            golden.stav.refusals.len(),
            case.refusals.len(),
            golden.stav.refusals
        ));
    }
    for code in &golden.stav.refusals {
        if code.is_empty() || code == "merged" {
            out.push(format!(
                "case {case_name}: a bad-declaration variant merged: {code:?}"
            ));
        }
    }
    let Some(lua) = fire_row(&golden.lua.fires, 0) else {
        out.push(format!("case {case_name}: the lua leg froze no fire"));
        return out;
    };
    let Some(stav) = fire_row(&golden.stav.fires, 0) else {
        out.push(format!("case {case_name}: the stav leg froze no fire"));
        return out;
    };
    let lua_names = fire_names(lua, "notifies");
    let stav_ran = fire_names(stav, "ran");
    if lua_names.len() != stav_ran.len() || lua_names.is_empty() {
        out.push(format!(
            "case {case_name}: the accepted declarations ran on both legs: \
             lua {lua_names:?}, stav {stav_ran:?}"
        ));
    }
    for (position, name) in lua_names.iter().enumerate() {
        if hook_local(&stav_ran[position]) != name {
            out.push(format!(
                "case {case_name}: the accepted fire position {position} \
                 disagrees: lua {name}, stav {}",
                stav_ran[position]
            ));
        }
    }
    out
}

/// The unknown-event trio: both surfaces install nothing, the Lua
/// helper warns exactly once and its create call raises, and the
/// declaring refusal names the declaration-hook code.
#[must_use]
fn hook_no_handler_installed(golden: &Golden) -> Vec<String> {
    let case_name = golden.case.as_str();
    let mut out = Vec::new();
    if !golden
        .stav
        .refusals
        .iter()
        .any(|code| code == "declaration-hook")
    {
        out.push(format!(
            "case {case_name}: the unknown-event package was not refused: {:?}",
            golden.stav.refusals
        ));
    }
    let warnings = golden
        .lua
        .logs
        .iter()
        .filter(|(_, message)| message.contains("unknown"))
        .count();
    if warnings != 1 {
        out.push(format!(
            "case {case_name}: the unknown event warned {warnings} times, not once"
        ));
    }
    if golden
        .lua
        .structured
        .get("create_refused")
        .and_then(serde_json::Value::as_bool)
        != Some(true)
    {
        out.push(format!(
            "case {case_name}: the direct create call did not raise: {:?}",
            golden.lua.structured.get("create_refused")
        ));
    }
    let Some(lua) = fire_row(&golden.lua.fires, 0) else {
        out.push(format!("case {case_name}: the lua leg froze no fire"));
        return out;
    };
    let Some(stav) = fire_row(&golden.stav.fires, 0) else {
        out.push(format!("case {case_name}: the stav leg froze no fire"));
        return out;
    };
    let lua_names = fire_names(lua, "notifies");
    let stav_ran = fire_names(stav, "ran");
    if !lua_names.is_empty() || !stav_ran.is_empty() {
        out.push(format!(
            "case {case_name}: no handler may answer the unknown event: \
             lua {lua_names:?}, stav {stav_ran:?}"
        ));
    }
    let lua_before = lua.get("before").and_then(serde_json::Value::as_u64);
    let stav_before = stav.get("before").and_then(serde_json::Value::as_u64);
    if lua_before != Some(0) || stav_before != Some(0) {
        out.push(format!(
            "case {case_name}: nothing may be installed on the unknown event: \
             lua {lua_before:?}, stav {stav_before:?}"
        ));
    }
    out
}

/// Removing a declared hook refuses nothing, removing a hook nobody
/// declared refuses with the missing-removal code, and the paired Lua
/// deletion of a missing id is ignored where the Stav surface refuses.
#[must_use]
fn hook_removal_refuses_nothing(case: &Case, golden: &Golden) -> Vec<String> {
    let case_name = golden.case.as_str();
    let mut out = Vec::new();
    if golden.stav.refusals != ["remove-missing-hook"] {
        out.push(format!(
            "case {case_name}: the missing-removal variant froze {:?}, not the \
             remove-missing-hook code",
            golden.stav.refusals
        ));
    }
    if golden
        .lua
        .structured
        .get("missing_del_ok")
        .and_then(serde_json::Value::as_bool)
        != Some(true)
    {
        out.push(format!(
            "case {case_name}: the lua deletion of a missing id did not pass: \
             {:?}",
            golden.lua.structured.get("missing_del_ok")
        ));
    }
    if golden.lua.fires.len() != case.hook_fires.len()
        || golden.stav.fires.len() != case.hook_fires.len()
    {
        out.push(format!(
            "case {case_name}: the legs froze a different fire count than the \
             manifest names"
        ));
        return out;
    }
    for index in 0..golden.lua.fires.len() {
        let Some(lua) = fire_row(&golden.lua.fires, index) else {
            continue;
        };
        let Some(stav) = fire_row(&golden.stav.fires, index) else {
            continue;
        };
        let lua_names = fire_names(lua, "notifies");
        let stav_ran = fire_names(stav, "ran");
        if lua_names.len() != stav_ran.len() || lua_names.is_empty() {
            out.push(format!(
                "case {case_name}: fire {index} ran the kept handler on both \
                 legs: lua {lua_names:?}, stav {stav_ran:?}"
            ));
            continue;
        }
        for (position, name) in lua_names.iter().enumerate() {
            if hook_local(&stav_ran[position]) != name {
                out.push(format!(
                    "case {case_name}: fire {index} position {position} \
                     disagrees: lua {name}, stav {}",
                    stav_ran[position]
                ));
            }
        }
    }
    out
}

/// Event data stays plain on both surfaces: the planted metatable
/// never reaches a later handler, the finalizer registrations refuse,
/// and the observe-mutation declaration refuses with the
/// declaration-hook code.
#[must_use]
fn hook_plain_data(case: &Case, golden: &Golden) -> Vec<String> {
    let case_name = golden.case.as_str();
    let mut out = Vec::new();
    if !case.refusals.is_empty()
        && !golden
            .stav
            .refusals
            .iter()
            .any(|code| code == "declaration-hook")
    {
        out.push(format!(
            "case {case_name}: the observe-mutation package was not refused: \
             {:?}",
            golden.stav.refusals
        ));
    }
    for key in [
        "gc_refused_fn",
        "gc_refused_false",
        "metatable_kept",
        "trap_unseen",
    ] {
        if golden
            .lua
            .structured
            .get(key)
            .and_then(serde_json::Value::as_bool)
            != Some(true)
        {
            out.push(format!(
                "case {case_name}: the lua probe {key} did not hold: {:?}",
                golden.lua.structured.get(key)
            ));
        }
    }
    out.extend(hook_dispatch_counts_match(golden));
    out
}

/// A raising handler is attributed: the Stav row names the owner and
/// the fault, the Lua log names the description and the owner, and
/// the handler after the raise still runs on both surfaces.
#[must_use]
fn hook_attributes_its_fault(case: &Case, golden: &Golden) -> Vec<String> {
    let case_name = golden.case.as_str();
    let mut out = Vec::new();
    let Some(stav) = fire_row(&golden.stav.fires, 0) else {
        return vec![format!("case {case_name}: the stav leg froze no fire")];
    };
    let failures = stav
        .get("failures")
        .and_then(serde_json::Value::as_array)
        .cloned()
        .unwrap_or_default();
    let first = failures.first();
    let owner = first
        .and_then(|failure| failure.get("owner"))
        .and_then(serde_json::Value::as_str)
        .unwrap_or("");
    let fault = first
        .and_then(|failure| failure.get("fault"))
        .and_then(serde_json::Value::as_str)
        .unwrap_or("");
    if owner.is_empty() || fault != "raised" {
        out.push(format!(
            "case {case_name}: the stav failure row names no owner or fault: \
             {failures:?}"
        ));
    }
    if !owner.is_empty() && owner != case.owner {
        out.push(format!(
            "case {case_name}: the failure owner {owner:?} is not the case \
             package {:?}",
            case.owner
        ));
    }
    let logged = golden.lua.logs.iter().any(|(_, message)| {
        message.contains("boomer") && message.contains("boom") && message.contains("from")
    });
    if !logged {
        out.push(format!(
            "case {case_name}: the lua log names the desc, the owner and the \
             error: {:?}",
            golden.lua.logs
        ));
    }
    let notes = stav
        .get("notes")
        .and_then(serde_json::Value::as_array)
        .cloned()
        .unwrap_or_default();
    if notes.is_empty() {
        out.push(format!(
            "case {case_name}: the handler after the raise still noted: {notes:?}"
        ));
    }
    let Some(lua) = fire_row(&golden.lua.fires, 0) else {
        out.push(format!("case {case_name}: the lua leg froze no fire"));
        return out;
    };
    let lua_names = fire_names(lua, "notifies");
    if lua_names.len() != notes.len() {
        out.push(format!(
            "case {case_name}: the surviving handlers ran on both legs: lua \
             {lua_names:?}, stav notes {notes:?}"
        ));
    }
    out
}

/// The reload sweep: a mid generation that omits a handler drops it on
/// both surfaces, so the second fire asks one fewer handler. The two
/// legs disagree on within-layer order by design: the Lua leg freezes
/// the fixture's creation order while the Stav leg fires the
/// descriptor map's alphabetical order, so this check pairs the fires
/// by count and never by position.
#[must_use]
fn hook_reload_sweeps(golden: &Golden) -> Vec<String> {
    let case_name = golden.case.as_str();
    let mut out = Vec::new();
    if golden.lua.fires.len() != 2 || golden.stav.fires.len() != 2 {
        return vec![format!(
            "case {case_name}: the reload sweep pairs two fires"
        )];
    }
    let lua_first = fire_names(&golden.lua.fires[0], "notifies");
    let lua_second = fire_names(&golden.lua.fires[1], "notifies");
    let stav_first = fire_names(&golden.stav.fires[0], "ran");
    let stav_second = fire_names(&golden.stav.fires[1], "ran");
    if lua_first.len() != 2 || stav_first.len() != 2 {
        out.push(format!(
            "case {case_name}: the first fire asked both handlers: lua \
             {lua_first:?}, stav {stav_first:?}"
        ));
    }
    if lua_second.len() != 1 || stav_second.len() != 1 {
        out.push(format!(
            "case {case_name}: the sweep left one handler: lua {lua_second:?}, \
             stav {stav_second:?}"
        ));
    }
    for (position, name) in lua_second.iter().enumerate() {
        if hook_local(&stav_second[position]) != name {
            out.push(format!(
                "case {case_name}: the kept handler disagrees: lua {name}, \
                 stav {}",
                stav_second[position]
            ));
        }
    }
    let stav_before = golden
        .stav
        .fires
        .get(1)
        .and_then(|fire| fire.get("before"))
        .and_then(serde_json::Value::as_u64);
    let lua_remaining = golden
        .lua
        .fires
        .get(1)
        .and_then(|fire| fire.get("remaining"))
        .and_then(serde_json::Value::as_u64);
    if stav_before != Some(1) || lua_remaining != Some(1) {
        out.push(format!(
            "case {case_name}: the sweep left one subscription: stav before \
             {stav_before:?}, lua remaining {lua_remaining:?}"
        ));
    }
    out
}

/// The JSON a frozen fire row carries as its payload string.
#[must_use]
fn parsed_payload(row: &serde_json::Value) -> Option<serde_json::Value> {
    let text = row.get("payload").and_then(serde_json::Value::as_str)?;
    serde_json::from_str(text).ok()
}

/// The delta batches coalesce: the `message_start` fire pairs, each
/// leg froze one row per batch, the Stav leg ran fewer dispatches
/// than the deltas it folded, and the coalesced texts equal the Lua
/// deltas' concatenation per message id.
#[must_use]
fn hook_delta_coalesce(case: &Case, golden: &Golden) -> Vec<String> {
    let case_name = golden.case.as_str();
    let mut out = Vec::new();
    if golden.lua.fires.is_empty() || golden.stav.fires.is_empty() {
        return vec![format!("case {case_name}: a leg froze no fires")];
    }
    let lua_deltas = &golden.lua.fires[1..];
    let stav_deltas = &golden.stav.fires[1..];
    out.extend(paired_fire_counts(
        case_name,
        0,
        &golden.lua.fires[0],
        &golden.stav.fires[0],
    ));
    let expected_batches: usize = case
        .message_deltas
        .iter()
        .map(|row| row.batches.len())
        .sum();
    if lua_deltas.len() != expected_batches || stav_deltas.len() != expected_batches {
        out.push(format!(
            "case {case_name}: the legs froze {} lua and {} stav batch rows \
             for {} manifest batches",
            lua_deltas.len(),
            stav_deltas.len(),
            expected_batches
        ));
        return out;
    }
    for batch_row in &case.message_deltas {
        out.extend(batch_rows_match(
            case_name,
            batch_row,
            lua_deltas,
            stav_deltas,
        ));
    }
    out
}

/// The frozen batch rows of one message id against the manifest
/// batches: per batch one row on each leg, the coalesced texts equal
/// the Lua deltas' concatenation, and the Stav leg ran fewer
/// dispatches than the deltas it folded.
fn batch_rows_match(
    case_name: &str,
    batch_row: &crate::manifest::MessageDeltas,
    lua_deltas: &[serde_json::Value],
    stav_deltas: &[serde_json::Value],
) -> Vec<String> {
    fn id_of(row: &serde_json::Value) -> Option<&str> {
        row.get("id").and_then(serde_json::Value::as_str)
    }
    let mut out = Vec::new();
    let id = batch_row.id.as_str();
    let total: usize = batch_row.batches.iter().map(Vec::len).sum();
    if total < 2 {
        out.push(format!(
            "case {case_name}: id {id} carries {total} deltas, not a batch \
             worth coalescing"
        ));
        return out;
    }
    let lua_rows: Vec<&serde_json::Value> = lua_deltas
        .iter()
        .filter(|row| id_of(row) == Some(id))
        .collect();
    let stav_rows: Vec<&serde_json::Value> = stav_deltas
        .iter()
        .filter(|row| id_of(row) == Some(id))
        .collect();
    if lua_rows.len() != batch_row.batches.len() || stav_rows.len() != batch_row.batches.len() {
        out.push(format!(
            "case {case_name}: id {id} froze {} lua and {} stav batch rows for \
             {} batches",
            lua_rows.len(),
            stav_rows.len(),
            batch_row.batches.len()
        ));
        return out;
    }
    let mut stav_text = String::new();
    let mut stav_total = 0_usize;
    for (position, row) in stav_rows.iter().enumerate() {
        let saw = lua_rows[position]
            .get("notifies")
            .and_then(serde_json::Value::as_array)
            .map(Vec::len)
            .unwrap_or_default();
        if saw != batch_row.batches[position].len() {
            out.push(format!(
                "case {case_name}: lua batch {position} of id {id} fired {saw} \
                 dispatches for {} deltas",
                batch_row.batches[position].len()
            ));
        }
        let Some(payload) = parsed_payload(row) else {
            out.push(format!(
                "case {case_name}: batch {position} of id {id} froze no \
                 coalesced payload"
            ));
            continue;
        };
        if payload.get("id").and_then(serde_json::Value::as_str) != Some(id) {
            out.push(format!(
                "case {case_name}: batch {position} of id {id} coalesced for \
                 another id"
            ));
        }
        if let Some(text) = payload.get("text").and_then(serde_json::Value::as_str) {
            stav_text.push_str(text);
        }
        let deltas = payload
            .get("deltas")
            .and_then(serde_json::Value::as_u64)
            .and_then(|deltas| usize::try_from(deltas).ok())
            .unwrap_or_default();
        stav_total += deltas;
    }
    let mut lua_text = String::new();
    for row in &lua_rows {
        if let Some(delta) = row.get("delta").and_then(serde_json::Value::as_str) {
            lua_text.push_str(delta);
        }
    }
    if stav_text != lua_text {
        out.push(format!(
            "case {case_name}: id {id} coalesced to {stav_text:?} against the \
             lua deltas {lua_text:?}"
        ));
    }
    if stav_total != total {
        out.push(format!(
            "case {case_name}: id {id} coalesced {stav_total} deltas against \
             the manifest's {total}"
        ));
    }
    if stav_rows.len() >= total {
        out.push(format!(
            "case {case_name}: id {id} ran one dispatch per delta, not per \
             batch: {} batches for {total} deltas",
            stav_rows.len()
        ));
    }
    out
}

/// The queued repeats coalesce into the newest payload per key: the
/// Stav leg dispatches once per surviving key in first-appearance
/// order, the Lua handler saw exactly the surviving payloads, and a
/// key with repeats never delivered its stale payload.
#[must_use]
fn hook_notify_coalesce(case: &Case, golden: &Golden) -> Vec<String> {
    let case_name = golden.case.as_str();
    let mut out = Vec::new();
    let entries: Vec<(QueuedKey, serde_json::Value)> = case
        .queued
        .iter()
        .map(|entry| {
            (
                (entry.event.clone(), entry.session.clone(), entry.client),
                entry.payload.clone(),
            )
        })
        .collect();
    let survivors = coalesce_by_key(&entries);
    if survivors.len() < entries.len() && golden.stav.fires.len() >= entries.len() {
        out.push(format!(
            "case {case_name}: repeats queued for {} payloads but the stav leg \
             ran {} dispatches",
            entries.len(),
            golden.stav.fires.len()
        ));
    }
    if golden.stav.fires.len() != survivors.len() {
        out.push(format!(
            "case {case_name}: the stav leg froze {} dispatches for {} \
             surviving keys",
            golden.stav.fires.len(),
            survivors.len()
        ));
        return out;
    }
    if golden.lua.fires.len() != 1 {
        out.push(format!(
            "case {case_name}: the lua leg froze {} queued rows",
            golden.lua.fires.len()
        ));
        return out;
    }
    let queued = golden.lua.fires[0]
        .get("queued")
        .and_then(serde_json::Value::as_u64);
    if queued != Some(entries.len() as u64) {
        out.push(format!(
            "case {case_name}: the lua leg queued {queued:?} payloads for {} entries",
            entries.len()
        ));
    }
    let delivered: Vec<&serde_json::Value> = golden.lua.fires[0]
        .get("delivered")
        .and_then(serde_json::Value::as_array)
        .map(|values| values.iter().collect())
        .unwrap_or_default();
    if delivered.len() != survivors.len() {
        out.push(format!(
            "case {case_name}: the lua handler saw {} payloads for {} \
             surviving keys",
            delivered.len(),
            survivors.len()
        ));
        return out;
    }
    for (index, (key, payload)) in survivors.iter().enumerate() {
        out.extend(survivor_row_mismatches(
            case_name,
            index,
            key,
            payload,
            &golden.stav.fires[index],
            delivered[index],
        ));
    }
    out
}

/// One surviving key's frozen stav row against the key, the newest
/// payload and the Lua delivery text.
fn survivor_row_mismatches(
    case_name: &str,
    index: usize,
    (event, session, client): &QueuedKey,
    payload: &serde_json::Value,
    stav: &serde_json::Value,
    delivered: &serde_json::Value,
) -> Vec<String> {
    let mut out = Vec::new();
    if stav.get("event").and_then(serde_json::Value::as_str) != Some(event.as_str()) {
        out.push(format!(
            "case {case_name}: survivor {index} dispatched {:?}, not {event}",
            stav.get("event")
        ));
    }
    if stav.get("session").and_then(serde_json::Value::as_str) != Some(session.as_str()) {
        out.push(format!(
            "case {case_name}: survivor {index} named session {:?}, not \
             {session}",
            stav.get("session")
        ));
    }
    if stav.get("client") != Some(&serde_json::json!(client)) {
        out.push(format!(
            "case {case_name}: survivor {index} named client {:?}, not \
             {client:?}",
            stav.get("client")
        ));
    }
    match parsed_payload(stav) {
        Some(value) if value == *payload => {}
        Some(value) => out.push(format!(
            "case {case_name}: survivor {index} delivered {value} against \
             the newest payload {payload}"
        )),
        None => out.push(format!(
            "case {case_name}: survivor {index} froze no payload JSON"
        )),
    }
    let Some(text) = delivered.as_str() else {
        out.push(format!(
            "case {case_name}: survivor {index} froze a non-text delivery"
        ));
        return out;
    };
    if text != queue_probe(payload) {
        out.push(format!(
            "case {case_name}: survivor {index} delivered {text:?} against \
             the probe {:?}",
            queue_probe(payload)
        ));
    }
    out
}

/// The queue probe the fixture handler notifies for one delivered
/// payload: the command and its exit code in a fixed order.
#[must_use]
fn queue_probe(payload: &serde_json::Value) -> String {
    let command = payload.get("cmd").and_then(serde_json::Value::as_str);
    let exit = payload.get("exit_code").and_then(serde_json::Value::as_i64);
    match (command, exit) {
        (Some(command), Some(exit)) => format!("{command} exit {exit}"),
        _ => String::new(),
    }
}

/// The declared resource directories chain onto the discovery point:
/// every subscribing handler contributed, the final directory lists
/// carry the manifest base first and the declared paths after, the
/// changes chain byte counts through the contributing packages, and
/// the declaration without the context grant refused.
#[must_use]
fn hook_resources_declared(case: &Case, golden: &Golden) -> Vec<String> {
    let case_name = golden.case.as_str();
    let mut out = Vec::new();
    if golden.lua.fires.len() != 1 || golden.stav.fires.len() != 1 {
        return vec![format!(
            "case {case_name}: the resources case pairs one fire"
        )];
    }
    let lua = &golden.lua.fires[0];
    let stav = &golden.stav.fires[0];
    let contributors = fire_names(stav, "ran");
    let before = lua.get("before").and_then(serde_json::Value::as_u64);
    if contributors.is_empty() || Some(contributors.len() as u64) != before {
        out.push(format!(
            "case {case_name}: {} contributing packages against {} lua \
             subscribers",
            contributors.len(),
            before.unwrap_or_default()
        ));
    }
    let Some(stav_payload) = parsed_payload(stav) else {
        out.push(format!(
            "case {case_name}: the stav fire froze no payload JSON"
        ));
        return out;
    };
    let fire = case.hook_fires.first().map_or_else(
        || serde_json::Value::Object(serde_json::Map::new()),
        |fire| fire.payload.clone(),
    );
    let mut grew = false;
    for key in ["skills", "templates", "themes"] {
        out.extend(directory_list_matches(
            case_name,
            key,
            &fire,
            lua,
            &stav_payload,
            &mut grew,
        ));
    }
    if !grew {
        out.push(format!(
            "case {case_name}: no directory list grew past the manifest base"
        ));
    }
    let payload_text = stav
        .get("payload")
        .and_then(serde_json::Value::as_str)
        .unwrap_or_default();
    let initial = match &fire {
        serde_json::Value::String(text) => text.len() as u64,
        other => serde_json::to_string(other).map_or(0, |text| text.len() as u64),
    };
    out.extend(paired_changes(case_name, 0, stav, payload_text, initial));
    if !case.refusals.is_empty() {
        if golden.stav.refusals.len() != case.refusals.len() {
            out.push(format!(
                "case {case_name}: froze {} refusal codes for {} variants: {:?}",
                golden.stav.refusals.len(),
                case.refusals.len(),
                golden.stav.refusals
            ));
        }
        if !golden
            .stav
            .refusals
            .iter()
            .any(|code| code == "declaration-resources-capability")
        {
            out.push(format!(
                "case {case_name}: the missing-context declaration was not \
                 refused: {:?}",
                golden.stav.refusals
            ));
        }
    }
    out
}

/// One directory class of the resources fire against the manifest
/// base: both legs start at the base in order, and the legs agree on
/// the full list. Sets `grew` when the class gained declared paths.
fn directory_list_matches(
    case_name: &str,
    key: &str,
    fire: &serde_json::Value,
    lua: &serde_json::Value,
    stav_payload: &serde_json::Value,
    grew: &mut bool,
) -> Vec<String> {
    let mut out = Vec::new();
    let base = fire
        .get(key)
        .and_then(serde_json::Value::as_array)
        .cloned()
        .unwrap_or_default();
    let lua_list = lua
        .get("payload")
        .and_then(|payload| payload.get(key))
        .and_then(serde_json::Value::as_array)
        .cloned()
        .unwrap_or_default();
    let stav_list = stav_payload
        .get(key)
        .and_then(serde_json::Value::as_array)
        .cloned()
        .unwrap_or_default();
    for (leg, list) in [("lua", &lua_list), ("stav", &stav_list)] {
        if base.len() > list.len() || list[..base.len()] != base[..] {
            out.push(format!(
                "case {case_name}: the {leg} {key} list does not start at \
                 the manifest base: {list:?}"
            ));
        }
        *grew |= list.len() > base.len();
    }
    if lua_list != stav_list {
        out.push(format!(
            "case {case_name}: the {key} lists disagree: lua {lua_list:?}, \
             stav {stav_list:?}"
        ));
    }
    out
}

/// Every fire of the plugin-env case delivers the handler once, with
/// the closure state the plugin env keeps.
#[must_use]
fn hook_per_dispatch_count(golden: &Golden) -> Vec<String> {
    let case_name = golden.case.as_str();
    let mut out = Vec::new();
    if golden
        .lua
        .structured
        .get("hits")
        .and_then(serde_json::Value::as_u64)
        != Some(2)
    {
        out.push(format!(
            "case {case_name}: the plugin env counted two in-command \
             dispatches: {:?}",
            golden.lua.structured.get("hits")
        ));
    }
    out.extend(hook_dispatch_counts_match(golden));
    out
}

/// Granted context registrations run on both surfaces: the granted
/// fire asks one handler per leg, the off-deleted subscription asks
/// none on the Lua side while the declared stav hook still answers
/// (registration is activation-time there), and the deferred granted
/// registration answers after the settle.
#[must_use]
fn hook_granted_runs(golden: &Golden) -> Vec<String> {
    let case_name = golden.case.as_str();
    let mut out = Vec::new();
    if golden.lua.fires.len() != 4 || golden.stav.fires.len() != 4 {
        return vec![format!(
            "case {case_name}: the granted case pairs four fires"
        )];
    }
    let pairs = [(0, "granted"), (2, "deferred"), (3, "once")];
    for (index, what) in pairs {
        let lua_names = fire_names(&golden.lua.fires[index], "notifies");
        let stav_ran = fire_names(&golden.stav.fires[index], "ran");
        if lua_names.len() != stav_ran.len() || lua_names.is_empty() {
            out.push(format!(
                "case {case_name}: the {what} fire ran one handler on both legs: \
                 lua {lua_names:?}, stav {stav_ran:?}"
            ));
            continue;
        }
        for (position, name) in lua_names.iter().enumerate() {
            if hook_local(&stav_ran[position]) != name {
                out.push(format!(
                    "case {case_name}: the {what} fire position {position} \
                     disagrees: lua {name}, stav {}",
                    stav_ran[position]
                ));
            }
        }
    }
    let lua_before = golden.lua.fires[1]
        .get("before")
        .and_then(serde_json::Value::as_u64);
    let lua_names = fire_names(&golden.lua.fires[1], "notifies");
    let stav_ran = fire_names(&golden.stav.fires[1], "ran");
    if lua_before != Some(0) || !lua_names.is_empty() {
        out.push(format!(
            "case {case_name}: the off-deleted subscription left nothing: before \
             {lua_before:?}, ran {lua_names:?}"
        ));
    }
    if stav_ran.len() != 1 {
        out.push(format!(
            "case {case_name}: the declared hook still answers without a \
             run-time off: {stav_ran:?}"
        ));
    }
    out
}
