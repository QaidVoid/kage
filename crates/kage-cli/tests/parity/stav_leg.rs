//! The Stav leg: the case package through the real Stav host. The
//! harness materializes the package under its owner name, inspects it,
//! prepares it against the descriptor's own requests, merges its
//! declarations into the host registry, runs the entry command through
//! a dispatcher with the delivery loop the engine's scoped commands
//! use, and drives the rehearsal entry points for the keys, events and
//! refusals the manifest asks about.

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use kage_core::SessionId;
use kage_core::keymap::{Mode, parse_keys};
use kage_plugin::coalesce::{DeltaCoalescer, coalesce_by_key};
use kage_plugin::events::SessionOpDecision;
use kage_plugin::registry::{ArgsError, CheckError, Client, DEFAULT_LEADER, KeySource, Registry};
use kage_plugin::session_plugins::SessionPlugins;
use kage_plugin::stav_sessions::{SessionAction, SessionOutcome};
use kage_plugin::typed_input::composition::{self as plugin_composition, Roots};
use kage_plugin::typed_input::extension::dispatch::{Dispatcher, Request};
use kage_plugin::typed_input::extension::{ConsentV1, Prepared, Proposal, inspect};
use serde::{Deserialize, Serialize};
use stav::CancelToken;

use crate::composition::{
    CatalogFacts, ComponentFacts, CompositionGenerations, Layer, Origin, PackageShapes, Rule,
    SettingKind, SettingShape, SwitchRefusal,
};
use crate::manifest::{self, Case};
use crate::rehearsal::{self, KeyRoute, host_registry};

/// The key one queued notification coalesces by: the event, the
/// session and the invoking client.
type QueuedKey = (String, String, Option<u64>);

/// How long one delivery wait may hold the host before the leg gives
/// up, matching the engine's scoped command window.
const WAIT: Duration = Duration::from_secs(20);

/// The deadline one observer verdict may take before the verdict is
/// late, when the case names no shorter window.
const OBSERVE_WAIT_MS: u64 = 5_000;

/// The outcome the Stav leg observed for one case.
#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
pub struct StavOutcome {
    /// Texts of the proposals the dispatcher delivered, in order.
    pub proposals: Vec<String>,
    /// The registry route of every probed key, in manifest order.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub routes: Vec<serde_json::Value>,
    /// The observer verdicts of every delivered key event, in manifest
    /// order.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub observations: Vec<serde_json::Value>,
    /// The typed resolution of the entry command, when the case offers
    /// one.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub resolved: Vec<serde_json::Value>,
    /// Codes of the refusals the leg observed: failed package checks,
    /// failed deliveries and a removal re-merge that must not succeed.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub refusals: Vec<String>,
    /// The slash view rows of the case package, when captured.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub view: Vec<serde_json::Value>,
    /// The help view action table of the registry, when captured.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub actions: Vec<serde_json::Value>,
    /// The keymap view rows of the registry, when captured.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub bindings: Vec<serde_json::Value>,
    /// The merged hook registry's outcome of every hook fire, when the
    /// case names hook fires.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub fires: Vec<serde_json::Value>,
    /// Typed option audit rows, when the case names option steps.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub options: Vec<serde_json::Value>,
    /// The composition generations the leg served, one per stage, when
    /// the case carries a composition document.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub generations: Vec<serde_json::Value>,
    /// The merged projection snapshot's rendering of every block
    /// probe, when the case names projection probes.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub renderings: Vec<serde_json::Value>,
    /// The host-visible order the timer choreography produced: one
    /// entry per queued job label and per timer callback note, in the
    /// order the scheduler performed them.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub traces: Vec<String>,
    /// The error lines the timer scheduler logged during the timer
    /// choreography. Compared against the golden even when empty, so
    /// the healthy cases pin "no errors" and a failure expectation
    /// freezes the exact lines.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub timer_errors: Vec<String>,
    /// The session effects the timer schedule performed through the
    /// leg's session host, one row per effect, in the order the
    /// schedule delivered them.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub session: Vec<serde_json::Value>,
}

/// The load order: the extra packages first, then the case package,
/// then the reload generation when the case names one. A reload
/// overwrites the case package's materialized files in place, so the
/// owner sees exactly the generation the merge sees.
#[allow(clippy::type_complexity)]
fn materialize_load_order(
    case: &Case,
    base: &std::path::Path,
) -> Result<Vec<(String, PathBuf)>, String> {
    let case_name = case.name.as_str();
    let mut load_order: Vec<(String, PathBuf)> = Vec::new();
    for extra in &case.extras {
        let root = base.join(extra);
        copy_tree(&manifest::extra_root(case).join(extra), &root)?;
        load_order.push((extra.clone(), root));
    }
    let root = base.join(&case.owner);
    copy_tree(&package_fixture_dir(case), &root)?;
    load_order.push((case.owner.clone(), root));
    if case.reload {
        let root = base.join(&case.owner);
        copy_tree(&manifest::reload_dir(case), &root)?;
        let position = load_order
            .iter()
            .position(|(owner, _)| owner == &case.owner)
            .ok_or_else(|| format!("case {case_name}: no package slot for the reload"))?;
        load_order[position] = (case.owner.clone(), root);
    }
    Ok(load_order)
}

/// Run the Stav leg of `case`: materialize, inspect, prepare, merge,
/// resolve, deliver and observe.
///
/// # Errors
///
/// Returns a case-named error for any materialization, check, dispatch
/// or delivery failure the case did not ask to observe.
#[allow(clippy::too_many_lines)]
pub fn run_case(case: &Case) -> Result<StavOutcome, String> {
    let case_name = case.name.as_str();
    let dir = tempfile::tempdir().map_err(|e| format!("case {case_name}: tempdir: {e}"))?;
    let base = dir.path();
    let mut refusals = Vec::new();
    let load_order = materialize_load_order(case, base)?;

    // Every refused variant must fail: against the descriptor check or
    // against a pristine host registry.
    for variant in &case.refusals {
        let refuse_dir =
            tempfile::tempdir().map_err(|e| format!("case {case_name}: tempdir: {e}"))?;
        let refuse_root = refuse_dir.path().join(&case.owner);
        copy_tree(&manifest::refuse_root(case).join(variant), &refuse_root)?;
        let source = manifest::refuse_root(case).join(variant);
        let composition = source.join("kage.composition.stav").is_file()
            || source.join(".kage/kage.composition.stav").is_file();
        refusals.push(if composition {
            composition_refused_code(case, variant, &refuse_root)?
        } else {
            refused_code(case, &refuse_root, variant)?
        });
    }

    // Prepare the load order twice: once owned for the dispatcher, once
    // shared for the observer runtime, exactly as the engine keeps both
    // sides of one generation, and merge the declarations in load
    // order after the built-in layer. The hook declarations merge into
    // their own registry, one layer per package in the same order.
    let mut registry =
        host_registry(&[]).map_err(|e| format!("case {case_name}: host registry: {e}"))?;
    let mut hooks = kage_plugin::hooks::HookRegistry::default();
    let mut layer = 0_u64;
    let mut declarations = Vec::new();
    let mut hook_layers: Vec<(u64, Arc<Prepared>)> = Vec::new();
    for (owner, root) in &load_order {
        let prepared = prepare_package(case, root, owner)?;
        registry
            .merge_package(
                &prepared.registration().declarations,
                layer + 1,
                DEFAULT_LEADER,
            )
            .map_err(|e| format!("case {case_name}: package {owner}: {e}"))?;
        hooks
            .merge_layer(&prepared.registration().hooks, layer + 1)
            .map_err(|e| format!("case {case_name}: package {owner}: hook merge: {e}"))?;
        layer += 1;
        declarations.push(prepared.registration().declarations.clone());
        hook_layers.push((layer, Arc::new(prepared)));
    }
    let packages: Vec<Arc<Prepared>> = hook_layers.iter().map(|(_, p)| Arc::clone(p)).collect();
    let install_list = load_order
        .iter()
        .map(|(owner, root)| prepare_package(case, root, owner))
        .collect::<Result<Vec<_>, _>>()?;

    // The removal case merges the main declarations a second time; the
    // second merge must fail, because the first already removed the
    // binding it names.
    if case.removal {
        let main_declarations = declarations
            .last()
            .ok_or_else(|| format!("case {case_name}: no declarations to re-merge"))?;
        match registry.merge_package(main_declarations, layer + 1, DEFAULT_LEADER) {
            Ok(()) => refusals.push("merged".to_owned()),
            Err(error) => refusals.push(check_code(&error).to_owned()),
        }
    }

    // Resolve the typed entry command when the manifest hands named
    // arguments; otherwise the leg delivers the raw hook input, the
    // form the coalescing and clock cases serve their handlers.
    let (resolved, delivery_input) = resolve_entry(case, &registry);

    // Deliver the entry command: with named arguments only when the
    // resolution carried an id, otherwise whenever the case names one.
    let deliverable = if case.given.is_empty() {
        !case.stav_command.is_empty()
    } else {
        resolved
            .first()
            .is_some_and(|entry| entry.get("id").is_some())
    };
    let mut proposals: Vec<Proposal> = Vec::new();
    if deliverable {
        // The engine offers the command the registry resolved the typed
        // word to, so an alias delivers under its resolved qualified id.
        let id = resolved
            .first()
            .and_then(|entry| entry.get("id"))
            .and_then(serde_json::Value::as_str)
            .map_or_else(
                || case.stav_command.clone(),
                std::string::ToString::to_string,
            );
        let delivery = deliver_command(case, install_list, &id, &delivery_input);
        match delivery {
            Ok(batch) => proposals = batch,
            Err(code) => refusals.push(code),
        }
    }

    let mut fires = Vec::new();
    if !case.hook_fires.is_empty() {
        fires = run_hook_fires(case, &mut hooks, &mut hook_layers)?;
    }
    if !case.message_deltas.is_empty() {
        fires.extend(run_message_deltas(case, &mut hooks, &hook_layers)?);
    }
    if !case.queued.is_empty() {
        fires.extend(run_queued(case, &mut hooks, &hook_layers)?);
    }
    let mut traces = Vec::new();
    let mut timer_errors = Vec::new();
    let mut session = Vec::new();
    if !case.timer.is_empty() {
        let (case_traces, case_errors, case_session) = run_timer_case(case, &load_order)?;
        traces = case_traces;
        timer_errors = case_errors;
        session = case_session;
    }

    // The typed option audit runs its own store: the case relation
    // holds the frozen rows of both legs against each other.
    let options = if case.options.is_empty() {
        Vec::new()
    } else {
        crate::options::audit(case)?
    };

    // The composition stages are recorded separately from the fires:
    // the stages describe the plan the case served, and the engine
    // unit test pins the in-flight retirement across the switch.
    let generations = run_composition(case)?;
    let renderings = run_projection_probes(case, &packages, &load_order)?;

    Ok(StavOutcome {
        proposals: proposals.iter().map(|p| p.text.clone()).collect(),
        routes: capture_routes(case, &registry)?,
        observations: capture_observations(case, &registry, &packages)?,
        resolved,
        refusals,
        view: capture_view(case, &registry),
        actions: capture_actions(case, &registry),
        bindings: capture_bindings(case, &registry),
        fires,
        options,
        generations,
        renderings,
        traces,
        timer_errors,
        session,
    })
}

/// A host log that keeps only the error lines the timer scheduler
/// emits, so the frozen outcome pins the fault contract.
#[derive(Clone, Default)]
struct TimerLog(Arc<Mutex<Vec<String>>>);

impl kage_plugin::api::HostLog for TimerLog {
    fn notify(&mut self, _message: &str) {}

    fn log(&mut self, level: kage_plugin::api::LogLevel, message: &str) {
        if level == kage_plugin::api::LogLevel::Error {
            self.0
                .lock()
                .expect("timer error log")
                .push(message.to_owned());
        }
    }
}

/// Poll until the scheduler's earliest timer deadline is due, without
/// sleeping through fixed margins.
fn wait_due(
    case_name: &str,
    scheduler: &kage_plugin::stav_timers::Scheduler,
) -> Result<(), String> {
    let start = Instant::now();
    loop {
        if matches!(scheduler.next_wait(), Some(wait) if wait.is_zero()) {
            return Ok(());
        }
        if start.elapsed() > Duration::from_secs(5) {
            return Err(format!("case {case_name}: the timer never came due"));
        }
        std::thread::sleep(Duration::from_millis(2));
    }
}

/// What one timer choreography turn froze: the owner-loop traces, the
/// fault log lines, and the session-effect rows it recorded.
type TimerTurn = (Vec<String>, Vec<String>, Vec<serde_json::Value>);

/// Run the timer choreography of `case` through the dormant scheduler
/// over the case package. The leg arms the fixture's timer, queues the
/// host jobs the manifest's shape pins and drives the owner loop turn
/// by turn; each turn runs at most one queued job and then the timer
/// pass, so the interleaving is pinned by the turn order alone and no
/// step sleeps on a fixed margin except a turn waiting its own timer
/// out.
#[allow(clippy::too_many_lines)]
fn run_timer_case(case: &Case, load_order: &[(String, PathBuf)]) -> Result<TimerTurn, String> {
    let case_name = case.name.as_str();
    let packages = load_order
        .iter()
        .map(|(owner, root)| prepare_package(case, root, owner))
        .collect::<Result<Vec<_>, _>>()?;
    let errors = TimerLog::default();
    let scheduler = &mut kage_plugin::stav_timers::Scheduler::start(
        packages,
        Arc::new(Mutex::new(
            Box::new(errors.clone()) as Box<dyn kage_plugin::api::HostLog + Send>
        )),
    )
    .map_err(|e| format!("case {case_name}: timer scheduler: {e}"))?;
    let id = format!("{}.hold", case.owner);
    match case.timer.as_str() {
        // The tick defers, the tick handler schedules the nested
        // callback, and the nested callback lands between two queued
        // jobs: one turn runs the holder job and the due tick, the
        // next runs the first queued job and the due nested pass, the
        // last runs the second queued job.
        "nested-schedule" => {
            scheduler
                .defer("tick", "{}", 50)
                .map_err(|e| format!("case {case_name}: arm tick: {e}"))?;
            scheduler.queue_job(&id, "{}", "");
            scheduler.queue_job(&id, "{}", "job1");
            scheduler.queue_job(&id, "{}", "job2");
            wait_due(case_name, scheduler)?;
            turn(case_name, scheduler, "the holder turn")?;
            turn(case_name, scheduler, "the first job turn")?;
            turn(case_name, scheduler, "the second job turn")?;
        }
        // The tick repeats by rescheduling itself from its own
        // callback: each queued job gets its own turn, and a turn with
        // no queued job sleeps until the repeat comes due, so the
        // ticks land strictly between the job turns.
        "self-reschedule" => {
            scheduler
                .repeat("tick", "{}", 50)
                .map_err(|e| format!("case {case_name}: arm tick: {e}"))?;
            scheduler.queue_job(&id, "{}", "job1");
            turn(case_name, scheduler, "the first job turn")?;
            turn(case_name, scheduler, "the first tick turn")?;
            scheduler.queue_job(&id, "{}", "job2");
            turn(case_name, scheduler, "the second job turn")?;
            scheduler.queue_job(&id, "{}", "job3");
            turn(case_name, scheduler, "the third job turn")?;
            turn(case_name, scheduler, "the second tick turn")?;
            scheduler.queue_job(&id, "{}", "job4");
            turn(case_name, scheduler, "the fourth job turn")?;
            scheduler.cancel("tick");
        }
        // The session-effect choreography: one timer callback whose
        // effect list the leg's session host performs and records.
        "session-fork-vs-fork-to" | "session-automatic-writes" | "session-guard-redirect" => {
            let rows = run_session_effect_case(case, scheduler, load_order, &errors)?;
            return Ok((
                Vec::new(),
                errors.0.lock().expect("timer error log").clone(),
                rows,
            ));
        }
        other => {
            return Err(format!("case {case_name}: unknown timer case {other}"));
        }
    }
    Ok((
        scheduler.traces(),
        errors.0.lock().expect("timer error log").clone(),
        Vec::new(),
    ))
}

/// The session-effect choreographies: the schedule arms one timer
/// whose callback emits the case's session effects, and the leg's
/// session host records one row per effect. The same frozen rows come
/// out of the Lua leg, whose harness drains the queued session
/// requests and consults the same guards.
fn run_session_effect_case(
    case: &Case,
    scheduler: &mut kage_plugin::stav_timers::Scheduler,
    load_order: &[(String, PathBuf)],
    errors: &TimerLog,
) -> Result<Vec<serde_json::Value>, String> {
    let case_name = case.name.as_str();
    let adapter_packages = load_order
        .iter()
        .map(|(owner, root)| prepare_package(case, root, owner))
        .collect::<Result<Vec<_>, _>>()?;
    let adapter = Arc::new(kage_plugin::stav_sessions::StavSessionPlugins::new(
        adapter_packages.into_iter().map(Arc::new).collect(),
        kage_plugin::stav_sessions::shared_stav_messages(),
        Arc::new(Mutex::new(
            Box::new(errors.clone()) as Box<dyn kage_plugin::api::HostLog + Send>
        )),
    ));
    let rows = Arc::new(Mutex::new(Vec::new()));
    scheduler.attach_session_host(Box::new(LegSessionHost {
        rows: Arc::clone(&rows),
        plugins: Arc::clone(&adapter),
    }));
    let key = match case.timer.as_str() {
        // The guard case splits its effects across three timers: the
        // schedule performs a callback's effect list inline, so one
        // refusal would cancel the effects after it. Each timer arms
        // in declaration order, so the rows keep the frozen order.
        "session-guard-redirect" => {
            for key in ["deny_switch", "patch_switch", "patch_fork"] {
                scheduler
                    .schedule(key, "{}")
                    .map_err(|e| format!("case {case_name}: arm {key}: {e}"))?;
            }
            scheduler.run_until(Duration::from_secs(2));
            let rows = rows.lock().expect("session trace").clone();
            if rows.is_empty() {
                return Err(format!(
                    "case {case_name}: the session effects never landed"
                ));
            }
            return Ok(rows);
        }
        "session-automatic-writes" => "put",
        _ => "probe",
    };
    scheduler
        .schedule(key, "{}")
        .map_err(|e| format!("case {case_name}: arm {key}: {e}"))?;
    scheduler.run_until(Duration::from_secs(2));
    let mut rows = rows.lock().expect("session trace").clone();
    let logged = errors.0.lock().expect("timer error log").clone();
    rows.extend(grant_refusal_rows(&logged));
    if rows.is_empty() {
        return Err(format!(
            "case {case_name}: the session effects never landed"
        ));
    }
    Ok(rows)
}

/// One row per gated effect the scheduler's delivery refused: the
/// callback fault names the effect and the grant, and the frozen row
/// carries both without the log's prefix.
fn grant_refusal_rows(errors: &[String]) -> Vec<serde_json::Value> {
    const NEEDLE: &str = "session effect '";
    const SUFFIX: &str = "' needs the session_write capability";
    errors
        .iter()
        .filter_map(|line| {
            let start = line.find(NEEDLE)? + NEEDLE.len();
            let rest = &line[start..];
            let end = rest.find(SUFFIX)?;
            let kind = &rest[..end];
            if kind.contains('\'') || kind.is_empty() {
                return None;
            }
            Some(serde_json::json!({
                "action": kind,
                "outcome": "refused",
                "note": "needs the session_write capability",
            }))
        })
        .collect()
}

/// How a guard consult over one target ended.
#[derive(PartialEq, Eq)]
enum Verdict {
    /// No handler objected, whatever patches it took to get there.
    Proceed,
    /// A handler refused with its reason.
    Refused(String),
}

/// The engine's veto pass bound: one pass over the original target
/// plus fresh passes over patched targets.
const VETO_PASSES: usize = 4;

/// The leg's session host: a recording performer that consults the
/// package guards the way the engine's switch and fork paths do,
/// applies the miniature host model (a fork lands a child, a `fork_to`
/// also reseats onto it), and freezes one row per effect.
struct LegSessionHost {
    rows: Arc<Mutex<Vec<serde_json::Value>>>,
    plugins: Arc<kage_plugin::stav_sessions::StavSessionPlugins>,
}

/// What one guard consult settled on: the target the guards accepted,
/// the first patch for the row note, and the verdict.
struct Consult {
    target: String,
    patch: Option<String>,
    verdict: Verdict,
}

impl LegSessionHost {
    fn record(&self, row: serde_json::Value) {
        self.rows.lock().expect("session trace").push(row);
    }

    /// Consult `event`'s guards over `target` the way the engine's
    /// veto pass loop does: a `cancel` wins at once, a patch
    /// re-consults the fresh target as a fresh pass, and a veto that
    /// keeps patching past [`VETO_PASSES`] refuses with the engine's
    /// wording.
    fn vetted(&self, event: &str, target: &str) -> Consult {
        let mut current = target.to_owned();
        let mut patch = None;
        let mut last_patcher = None;
        for _ in 0..VETO_PASSES {
            match self.plugins.dispatch_session_op(event, &current) {
                Ok(SessionOpDecision::Proceed) => {
                    return Consult {
                        target: current,
                        patch,
                        verdict: Verdict::Proceed,
                    };
                }
                Ok(SessionOpDecision::Patch {
                    target: next,
                    owner,
                }) => {
                    if patch.is_none() {
                        patch = Some(next.clone());
                    }
                    current = next;
                    last_patcher = owner;
                }
                Ok(SessionOpDecision::Cancel { reason, owner }) => {
                    let note = match owner {
                        Some(owner) => format!("refused by {owner}: {reason}"),
                        None => format!("refused: {reason}"),
                    };
                    return Consult {
                        target: current,
                        patch,
                        verdict: Verdict::Refused(note),
                    };
                }
                Err(err) => {
                    // The engine logs a guard fault and reads it as a
                    // pass; no fixture triggers this today.
                    return Consult {
                        target: current,
                        patch,
                        verdict: Verdict::Refused(format!("guard fault: {err}")),
                    };
                }
            }
        }
        let note = match last_patcher {
            Some(owner) => {
                format!("refused by {owner}: the veto kept patching across {VETO_PASSES} passes")
            }
            None => format!("refused: the veto kept patching across {VETO_PASSES} passes"),
        };
        Consult {
            target: current,
            patch,
            verdict: Verdict::Refused(note),
        }
    }

    /// Record and answer one guarded move: switch, fork or `fork_to`.
    /// A `fork_to`'s reseat is a second consult through the switch
    /// guards over the landed child, the way the engine's reseat
    /// runs; a refused reseat still reports Ok, the row only loses
    /// the reseat note.
    fn perform_move(
        &self,
        action: &'static str,
        event: &'static str,
        target: &str,
        reseat: bool,
    ) -> SessionOutcome {
        let consult = self.vetted(event, target);
        match consult.verdict {
            Verdict::Refused(reason) => {
                self.record(serde_json::json!({
                    "action": action,
                    "at": target,
                    "outcome": "refused",
                    "note": reason,
                }));
                SessionOutcome::Refused(format!("{action} {reason}"))
            }
            Verdict::Proceed => {
                let reseat = reseat
                    && self
                        .vetted("session_before_switch", &consult.target)
                        .verdict
                        == Verdict::Proceed;
                let mut row = serde_json::json!({
                    "action": action,
                    "at": target,
                    "outcome": "ok",
                });
                if let Some(note) = nonempty_note(consult.patch.as_deref(), reseat) {
                    row["note"] = note.into();
                }
                self.record(row);
                SessionOutcome::Ok
            }
        }
    }
}

/// The row note for a guarded move: the patched target and, for a
/// `fork_to`, the reseat. Empty collapses to no note at all.
fn nonempty_note(patched: Option<&str>, reseat: bool) -> Option<String> {
    let mut parts = Vec::new();
    if let Some(to) = patched {
        parts.push(format!("patched to {to}"));
    }
    if reseat {
        parts.push("reseat".to_owned());
    }
    let note = parts.join(" ");
    (!note.is_empty()).then_some(note)
}

impl kage_plugin::stav_sessions::SessionPerformer for LegSessionHost {
    fn perform(
        &mut self,
        _session: Option<SessionId>,
        _package: &str,
        action: &SessionAction,
    ) -> SessionOutcome {
        use kage_plugin::stav_sessions::{to_message, validate};

        if let Err(text) = validate(action) {
            self.record(serde_json::json!({
                "action": action.kind(),
                "outcome": "refused",
                "note": text,
            }));
            return SessionOutcome::Refused(text);
        }
        match action {
            SessionAction::Fork { at } => {
                self.perform_move("fork", "session_before_fork", at, false)
            }
            SessionAction::ForkTo { at } => {
                self.perform_move("fork_to", "session_before_fork", at, true)
            }
            SessionAction::Switch { target } => {
                self.perform_move("switch", "session_before_switch", target, false)
            }
            SessionAction::Label { anchor, text } => {
                self.record(serde_json::json!({
                    "action": "label",
                    "at": anchor,
                    "text": text,
                    "outcome": "ok",
                }));
                SessionOutcome::Ok
            }
            SessionAction::Append { kind, data } => {
                self.record(serde_json::json!({
                    "action": "append",
                    "kind": kind,
                    "data": serde_json::from_str::<serde_json::Value>(data)
                        .unwrap_or(serde_json::Value::Null),
                    "outcome": "ok",
                }));
                SessionOutcome::Ok
            }
            SessionAction::Send { text, .. } => {
                let Some(message) = to_message(action) else {
                    return SessionOutcome::Ok;
                };
                self.plugins.queue_message(message);
                self.record(serde_json::json!({
                    "action": "send",
                    "text": text,
                    "outcome": "ok",
                }));
                SessionOutcome::Ok
            }
            SessionAction::Compact { .. } => {
                self.record(serde_json::json!({ "action": "compact", "outcome": "ok" }));
                SessionOutcome::Ok
            }
            SessionAction::ReadSessions { .. }
            | SessionAction::ReadEntries { .. }
            | SessionAction::ReadUsage { .. } => {
                let fault = "read effects deliver through the timers schedule, not the write path";
                self.record(serde_json::json!({
                    "action": action.kind(),
                    "outcome": "fault",
                    "note": fault,
                }));
                SessionOutcome::Fault(fault.to_owned())
            }
        }
    }

    fn read(
        &mut self,
        _session: Option<SessionId>,
        _package: &str,
        action: &SessionAction,
    ) -> Result<String, String> {
        self.record(serde_json::json!({
            "action": action.kind(),
            "outcome": "ok",
        }));
        Ok("[]".to_owned())
    }
}

/// Drive one owner-loop turn or name the step that stalled.
fn turn(
    case_name: &str,
    scheduler: &mut kage_plugin::stav_timers::Scheduler,
    step: &str,
) -> Result<(), String> {
    if scheduler.run_turn() {
        Ok(())
    } else {
        Err(format!("case {case_name}: the turn loop stopped at {step}"))
    }
}

/// Merge the mid package after the first hook fire, then dispatch
/// every hook fire of `case` through the merged hook registry: the
/// snapshot of handlers the point's mode orders, each called through
/// the declaring package's checked program, under the default fuel or
/// the fire's own budget.
/// Merge the mid package between the first fire and the rest, so the
/// first dispatch completes over the load-order snapshot and the
/// later dispatches see the merged generation.
fn merge_mid_package(
    case: &Case,
    hooks: &mut kage_plugin::hooks::HookRegistry,
    hook_layers: &mut Vec<(u64, Arc<Prepared>)>,
) -> Result<(), String> {
    let case_name = case.name.as_str();
    let root = manifest::mid_dir(case).join(&case.mid_stav);
    let prepared = prepare_package(case, &root, &case.mid_stav)?;
    let next_layer = hook_layers.last().map_or(1, |(layer, _)| layer + 1);
    hooks
        .merge_layer(&prepared.registration().hooks, next_layer)
        .map_err(|e| format!("case {case_name}: mid package {}: {e}", case.mid_stav))?;
    hook_layers.push((next_layer, Arc::new(prepared)));
    Ok(())
}

/// The frozen row of one stav fire: the asked handlers, the counts
/// around the dispatch and the outcome's notes, changes, failures and
/// verdict.
#[allow(clippy::too_many_lines)]
fn stav_fire_row(
    fire: &crate::manifest::HookFire,
    dispatch: &kage_plugin::hooks::HookDispatch,
    ran: &[String],
    before: usize,
    remaining: usize,
    outcome: &kage_plugin::hooks::Outcome,
) -> serde_json::Value {
    let mut row = serde_json::json!({
        "event": fire.event,
        "mode": dispatch.mode().as_str(),
        "ran": ran,
        "before": before,
        "remaining": remaining,
        "payload": outcome.payload,
        "notes": outcome
            .notes
            .iter()
            .map(|note| serde_json::json!({ "owner": note.owner, "text": note.text }))
            .collect::<Vec<_>>(),
        "changes": outcome
            .changes
            .iter()
            .map(|change| {
                serde_json::json!({
                    "owner": change.owner,
                    "handler": change.handler,
                    "before_bytes": change.before_bytes,
                    "after_bytes": change.after_bytes,
                })
            })
            .collect::<Vec<_>>(),
        "failures": outcome
            .failures
            .iter()
            .map(|failure| {
                serde_json::json!({
                    "owner": failure.owner,
                    "handler": failure.handler,
                    "fault": failure.fault.as_str(),
                    "reason": match &failure.fault {
                        kage_plugin::hooks::Fault::Raised(reason) => reason.clone(),
                        _ => String::new(),
                    },
                })
            })
            .collect::<Vec<_>>(),
    });
    if let Some(verdict) = &outcome.verdict {
        row["verdict"] = serde_json::json!({
            "owner": verdict.owner,
            "verdict": match &verdict.verdict {
                kage_plugin::hooks::GuardVerdict::Deny { reason } => {
                    serde_json::json!({ "deny": reason })
                }
                kage_plugin::hooks::GuardVerdict::Tighten { target } => {
                    serde_json::json!({ "tighten": target })
                }
            },
        });
    }
    row
}

fn run_hook_fires(
    case: &Case,
    hooks: &mut kage_plugin::hooks::HookRegistry,
    hook_layers: &mut Vec<(u64, Arc<Prepared>)>,
) -> Result<Vec<serde_json::Value>, String> {
    let case_name = case.name.as_str();
    let mid_pending = !case.mid_stav.is_empty();
    if mid_pending && case.hook_fires.len() < 2 {
        return Err(format!(
            "case {case_name}: a mid package needs two hook fires"
        ));
    }
    if case.mid_stav.is_empty() && case.lua_reload_mid {
        return Err(format!(
            "case {case_name}: lua_reload_mid without a mid package"
        ));
    }
    let cancel = CancelToken::new();
    let mut rows = Vec::new();
    for (index, fire) in case.hook_fires.iter().enumerate() {
        if mid_pending && index == 1 {
            merge_mid_package(case, hooks, hook_layers)?;
        }
        if fire.event == "resources_discover" {
            rows.push(resource_fire_row(case, hook_layers, fire)?);
            continue;
        }
        let payload_text = match &fire.payload {
            serde_json::Value::String(text) => text.clone(),
            other => serde_json::to_string(other)
                .map_err(|e| format!("case {case_name}: fire payload: {e}"))?,
        };
        let match_value = kage_plugin::hooks::match_value(&fire.event, &fire.payload);
        let before = hooks.count(&fire.event);
        let dispatch = hooks.begin(&fire.event, match_value);
        let fuel = hook_fuel(fire);
        let mut ran = Vec::new();
        let outcome = dispatch.run(&payload_text, None, 1, fuel, |entry, payload, fuel| {
            ran.push(entry.id.clone());
            let package = hook_layers
                .iter()
                .find(|(layer, _)| *layer == entry.provenance.layer)
                .map(|(_, package)| package)
                .ok_or_else(|| {
                    kage_plugin::hooks::Fault::Raised("no package for this layer".to_owned())
                })?;
            package.call_hook(
                &entry.handler,
                dispatch.mode(),
                payload,
                fuel.deadline,
                &cancel,
            )
        });
        rows.push(stav_fire_row(
            fire,
            &dispatch,
            &ran,
            before,
            hooks.count(&fire.event),
            &outcome,
        ));
    }
    Ok(rows)
}

/// The fuel one fire spends: the default budget, a spent deadline for a
/// late fire, or a fire-named call budget.
fn hook_fuel(fire: &crate::manifest::HookFire) -> kage_plugin::hooks::Fuel {
    let budget = kage_plugin::hooks::Fuel::budget();
    match (fire.calls, fire.late) {
        (calls, _) if calls > 0 => kage_plugin::hooks::Fuel {
            deadline: budget.deadline,
            calls,
        },
        (_, true) => kage_plugin::hooks::Fuel {
            deadline: Instant::now(),
            calls: budget.calls,
        },
        _ => budget,
    }
}

/// The frozen row of a `resources_discover` fire: a declaration fold
/// the leg assembles itself, not a registry dispatch. The declared
/// resource directories of every loaded package chain onto the
/// manifest payload base in load order; the changes rows record each
/// contributing package's byte growth, and the counts stay zero
/// because the typed registry holds no handlers for the point.
fn resource_fire_row(
    case: &Case,
    hook_layers: &[(u64, Arc<Prepared>)],
    fire: &crate::manifest::HookFire,
) -> Result<serde_json::Value, String> {
    let case_name = case.name.as_str();
    let mut payload = fire.payload.clone();
    let object = payload
        .as_object_mut()
        .ok_or_else(|| format!("case {case_name}: a resources fire payload must be an object"))?;
    let mut before_bytes = serde_json::to_string(&fire.payload)
        .map_err(|e| format!("case {case_name}: fire payload: {e}"))?
        .len();
    let mut ran = Vec::new();
    let mut changes = Vec::new();
    for (_, prepared) in hook_layers {
        let resources = &prepared.registration().resources;
        if resources.skills.is_empty()
            && resources.templates.is_empty()
            && resources.themes.is_empty()
        {
            continue;
        }
        let owner = prepared.registration().owner.as_str();
        append_dirs(object, "skills", &resources.skills);
        append_dirs(object, "templates", &resources.templates);
        append_dirs(object, "themes", &resources.themes);
        let payload_text = serde_json::to_string(&object)
            .map_err(|e| format!("case {case_name}: fire payload: {e}"))?;
        let after_bytes = payload_text.len();
        changes.push(serde_json::json!({
            "owner": owner,
            "handler": format!("{owner}.resources"),
            "before_bytes": before_bytes,
            "after_bytes": after_bytes,
        }));
        before_bytes = after_bytes;
        ran.push(owner.to_owned());
    }
    Ok(serde_json::json!({
        "event": fire.event,
        "mode": "transform",
        "ran": ran,
        "before": 0,
        "remaining": 0,
        "payload": serde_json::to_string(&payload)
            .map_err(|e| format!("case {case_name}: fire payload: {e}"))?,
        "notes": [],
        "changes": changes,
        "failures": [],
    }))
}

/// Append one directory class of declared paths onto the payload
/// object, creating an empty list when the manifest carried none.
fn append_dirs(
    object: &mut serde_json::Map<String, serde_json::Value>,
    key: &str,
    dirs: &[std::path::PathBuf],
) {
    if dirs.is_empty() {
        return;
    }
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

/// Fold every delta batch of `case` with the coalescer and dispatch
/// one payload per batch through the merged hook registry: the
/// handler runs once per batch, never once per delta. Each row
/// carries its batch's coalesced payload text.
fn run_message_deltas(
    case: &Case,
    hooks: &mut kage_plugin::hooks::HookRegistry,
    hook_layers: &[(u64, Arc<Prepared>)],
) -> Result<Vec<serde_json::Value>, String> {
    let case_name = case.name.as_str();
    let cancel = CancelToken::new();
    let mut rows = Vec::new();
    for batch_row in &case.message_deltas {
        let mut coalescer = DeltaCoalescer::default();
        for batch in &batch_row.batches {
            let before = hooks.count("message_update");
            for delta in batch {
                coalescer.push(&batch_row.id, delta);
            }
            let drained = coalescer
                .drain(&batch_row.id)
                .ok_or_else(|| format!("case {case_name}: a delta batch drains nothing"))?;
            let text = serde_json::to_string(&drained.payload())
                .map_err(|e| format!("case {case_name}: coalesced payload: {e}"))?;
            let dispatch = hooks.begin("message_update", None);
            let fuel = kage_plugin::hooks::Fuel::budget();
            let mut ran = Vec::new();
            let outcome = dispatch.run(&text, None, 1, fuel, |entry, payload, fuel| {
                ran.push(entry.id.clone());
                let package = hook_layers
                    .iter()
                    .find(|(layer, _)| *layer == entry.provenance.layer)
                    .map(|(_, package)| package)
                    .ok_or_else(|| {
                        kage_plugin::hooks::Fault::Raised("no package for this layer".to_owned())
                    })?;
                package.call_hook(
                    &entry.handler,
                    dispatch.mode(),
                    payload,
                    fuel.deadline,
                    &cancel,
                )
            });
            rows.push(serde_json::json!({
                "event": "message_update",
                "id": batch_row.id,
                "mode": "observe",
                "ran": ran,
                "before": before,
                "remaining": hooks.count("message_update"),
                "payload": text,
                "notes": outcome
                    .notes
                    .iter()
                    .map(|note| {
                        serde_json::json!({ "owner": note.owner, "text": note.text })
                    })
                    .collect::<Vec<_>>(),
                "changes": [],
                "failures": outcome
                    .failures
                    .iter()
                    .map(|failure| {
                        serde_json::json!({
                            "owner": failure.owner,
                            "handler": failure.handler,
                            "fault": failure.fault.as_str(),
                        })
                    })
                    .collect::<Vec<_>>(),
            }));
        }
    }
    Ok(rows)
}

/// Coalesce the queued notifications of `case` by event and
/// invocation and dispatch one payload per surviving key, in
/// first-appearance key order: a repeat delivers once, with the
/// newest payload. Each row carries the key it survived for.
fn run_queued(
    case: &Case,
    hooks: &mut kage_plugin::hooks::HookRegistry,
    hook_layers: &[(u64, Arc<Prepared>)],
) -> Result<Vec<serde_json::Value>, String> {
    let case_name = case.name.as_str();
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
    let cancel = CancelToken::new();
    let mut rows = Vec::new();
    for ((event, session, client), payload) in &coalesce_by_key(&entries) {
        let payload_text = serde_json::to_string(&payload)
            .map_err(|e| format!("case {case_name}: queued payload: {e}"))?;
        let fire = crate::manifest::HookFire {
            event: event.clone(),
            payload: payload.clone(),
            calls: 0,
            late: false,
            denies: String::new(),
            stops: false,
            tightens: String::new(),
        };
        let before = hooks.count(event);
        let dispatch = hooks.begin(event, None);
        let fuel = kage_plugin::hooks::Fuel::budget();
        let mut ran = Vec::new();
        let outcome = dispatch.run(&payload_text, None, 1, fuel, |entry, payload, fuel| {
            ran.push(entry.id.clone());
            let package = hook_layers
                .iter()
                .find(|(layer, _)| *layer == entry.provenance.layer)
                .map(|(_, package)| package)
                .ok_or_else(|| {
                    kage_plugin::hooks::Fault::Raised("no package for this layer".to_owned())
                })?;
            package.call_hook(
                &entry.handler,
                dispatch.mode(),
                payload,
                fuel.deadline,
                &cancel,
            )
        });
        let mut row = stav_fire_row(&fire, &dispatch, &ran, before, hooks.count(event), &outcome);
        row["session"] = serde_json::json!(session);
        row["client"] = serde_json::json!(client);
        rows.push(row);
    }
    Ok(rows)
}

/// Start the dispatcher, install the packages and offer the entry
/// command of `case`. The error is the refusal code the host names.
fn deliver_command(
    case: &Case,
    install_list: Vec<Prepared>,
    id: &str,
    delivery_input: &str,
) -> Result<Vec<Proposal>, String> {
    let case_name = case.name.as_str();
    let mut host =
        Dispatcher::start().map_err(|e| format!("case {case_name}: dispatcher start: {e}"))?;
    host.install(install_list)
        .map_err(|e| format!("case {case_name}: package install: {e}"))?;
    let binding = host
        .bind(SessionId::new())
        .map_err(|e| format!("case {case_name}: session bind: {e}"))?;
    let request = host
        .user_command(&binding, id, delivery_input)
        .map_err(|e| format!("case {case_name}: command offer: {e}"))?;
    settle(&mut host, &request)
}

/// Resolve the typed entry command of `case` when the manifest hands
/// named arguments; otherwise the leg delivers the raw hook input, the
/// form the coalescing and clock cases serve their handlers.
#[must_use]
fn resolve_entry(case: &Case, registry: &Registry) -> (Vec<serde_json::Value>, String) {
    let mut resolved = Vec::new();
    let mut delivery_input = manifest::hook_input(case);
    if case.given.is_empty() {
        return (resolved, delivery_input);
    }
    let given: Vec<(&str, &str)> = case
        .given
        .iter()
        .map(|(name, value)| (name.as_str(), value.as_str()))
        .collect();
    match rehearsal::resolve_invocation(registry, &case.stav_command, &given, |_fact| true) {
        Ok(found) => {
            delivery_input.clone_from(&found.input);
            resolved.push(serde_json::json!({
                "given": case.given,
                "id": found.id,
                "input": found.input,
            }));
        }
        Err(error) => {
            resolved.push(serde_json::json!({
                "given": case.given,
                "refused": args_code(&error),
            }));
        }
    }
    (resolved, delivery_input)
}

/// The slash rows of the case package, when the manifest asks for the
/// view capture.
#[must_use]
fn capture_view(case: &Case, registry: &Registry) -> Vec<serde_json::Value> {
    if !case.capture.iter().any(|token| token == "view") {
        return Vec::new();
    }
    rehearsal::views(registry)
        .slash
        .iter()
        .filter(|row| row.owner == case.owner)
        .map(row_value)
        .collect()
}

/// The help view action table, when the manifest asks for the action
/// capture.
#[must_use]
fn capture_actions(case: &Case, registry: &Registry) -> Vec<serde_json::Value> {
    if !case.capture.iter().any(|token| token == "actions") {
        return Vec::new();
    }
    rehearsal::views(registry)
        .help
        .actions
        .iter()
        .map(row_value)
        .collect()
}

/// Every keymap view row of the registry, when the manifest asks for
/// the binding capture.
#[must_use]
fn capture_bindings(case: &Case, registry: &Registry) -> Vec<serde_json::Value> {
    if !case.capture.iter().any(|token| token == "bindings") {
        return Vec::new();
    }
    rehearsal::views(registry)
        .keymap
        .iter()
        .map(row_value)
        .collect()
}

/// Render one serializable rehearsal view row.
fn row_value<T: serde::Serialize>(row: &T) -> serde_json::Value {
    serde_json::to_value(row).unwrap_or(serde_json::Value::Null)
}

/// The registry route of every probed key, in manifest order.
fn capture_routes(case: &Case, registry: &Registry) -> Result<Vec<serde_json::Value>, String> {
    let mut rows = Vec::new();
    for probe in &case.keys {
        let Some(mode) = Mode::parse(&probe.mode) else {
            return Err(format!(
                "case {}: probe mode {} does not parse",
                case.name, probe.mode
            ));
        };
        let keys = parse_keys(&probe.lhs, DEFAULT_LEADER)
            .map_err(|e| format!("case {}: probe lhs {}: {e}", case.name, probe.lhs))?;
        // A global binding answers in every mode, under the exact-mode
        // row when one exists.
        let route = [
            rehearsal::route_key(registry, mode, Client::Terminal, &keys, |_fact| true),
            rehearsal::route_key(registry, Mode::Global, Client::Terminal, &keys, |_fact| {
                true
            }),
        ]
        .into_iter()
        .find(|route| *route != KeyRoute::Unbound)
        .unwrap_or(KeyRoute::Unbound);
        let route = match route {
            KeyRoute::Command { id } => serde_json::json!({ "kind": "command", "id": id }),
            KeyRoute::Action { name, count } => {
                serde_json::json!({ "kind": "action", "name": name, "count": count })
            }
            KeyRoute::Nop => serde_json::json!({ "kind": "nop" }),
            KeyRoute::Unbound => serde_json::json!({ "kind": "unbound" }),
        };
        rows.push(serde_json::json!({
            "mode": probe.mode,
            "lhs": probe.lhs,
            "route": route,
        }));
    }
    Ok(rows)
}

/// The observer verdicts of every key event, in manifest order. An
/// event the Lua fixture registers no hook for still reaches the
/// observers, so the manifest marks it stav-only and each leg records
/// its own side of the same key.
fn capture_observations(
    case: &Case,
    registry: &Registry,
    packages: &[Arc<Prepared>],
) -> Result<Vec<serde_json::Value>, String> {
    let cancel = CancelToken::new();
    let mut rows = Vec::new();
    for event in &case.events {
        let source = match event.source.as_str() {
            "" | "user" => KeySource::User,
            "approval" => KeySource::ApprovalPrompt,
            "recovery" => KeySource::RecoveryShell,
            "confidential" => KeySource::Confidential,
            other => return Err(format!("case {}: unknown key source {other}", case.name)),
        };
        let deadline = if event.late {
            Instant::now()
        } else {
            Instant::now() + Duration::from_millis(event.deadline_ms.max(OBSERVE_WAIT_MS))
        };
        let observed = rehearsal::observe_key(
            registry,
            packages,
            &event.key,
            source,
            |_fact| true,
            deadline,
            &cancel,
        );
        rows.push(serde_json::json!({
            "key": event.key,
            "observed": observed
                .iter()
                .map(|verdict| {
                    serde_json::json!({
                        "owner": verdict.owner,
                        "observer": verdict.observer,
                        "consumed": verdict.consumed,
                    })
                })
                .collect::<Vec<_>>(),
        }));
    }
    Ok(rows)
}

/// The refusal code one variant of the case package must produce: the
/// descriptor prepare error, the registry check error, or `merged`
/// when neither refuses it.
fn refused_code(case: &Case, root: &Path, variant: &str) -> Result<String, String> {
    let owner = case.owner.as_str();
    let (descriptor, revision) = inspect(root, owner)
        .map_err(|e| format!("case {}: refusal {variant}: inspect: {e}", case.name))?;
    let grants: Vec<_> = descriptor.requests.iter().copied().collect();
    let consent = ConsentV1 {
        root,
        owner,
        revision,
        grants: &grants,
    };
    match Prepared::new(&consent, &[]) {
        Err(error) => Ok(error.code().to_owned()),
        Ok(prepared) => {
            let mut registry = host_registry(&[])
                .map_err(|e| format!("case {}: refusal {variant}: registry: {e}", case.name))?;
            match registry.merge_package(&prepared.registration().declarations, 1, DEFAULT_LEADER) {
                Ok(()) => {
                    let hooks = hook_refusal_code(&prepared);
                    if hooks != "merged" {
                        return Ok(hooks);
                    }
                    Ok(projection_refusal_code(&prepared))
                }
                Err(error) => Ok(check_code(&error).to_owned()),
            }
        }
    }
}

/// The refusal code one variant's hook declarations must produce: the
/// layered hook check against an empty registry, or `merged` when the
/// declarations carry no hooks.
fn hook_refusal_code(prepared: &Prepared) -> String {
    let mut hooks = kage_plugin::hooks::HookRegistry::default();
    match hooks.merge_layer(&prepared.registration().hooks, 1) {
        Ok(()) => "merged".to_owned(),
        Err(error) => hook_check_code(&error).to_owned(),
    }
}

/// The refusal code of one hook registry check failure.
#[must_use]
fn hook_check_code(error: &kage_plugin::hooks::HookCheckError) -> &'static str {
    match error {
        kage_plugin::hooks::HookCheckError::UnknownEvent { .. }
        | kage_plugin::hooks::HookCheckError::BadPattern { .. }
        | kage_plugin::hooks::HookCheckError::HandlerMissing { .. }
        | kage_plugin::hooks::HookCheckError::DuplicateName { .. }
        | kage_plugin::hooks::HookCheckError::DuplicateGroup { .. } => "declaration-hook",
        kage_plugin::hooks::HookCheckError::UnknownGroup { .. } => "unknown-hook-group",
        kage_plugin::hooks::HookCheckError::RemoveMissing { .. } => "remove-missing-hook",
        kage_plugin::hooks::HookCheckError::DuplicateRemoval { .. } => "duplicate-hook-removal",
    }
}

/// Check the package under `root` exactly as the host loads one: the
/// manifest owner and the directory must agree, and the grants come
/// from the descriptor's own requests.
fn prepare_package(case: &Case, root: &Path, owner: &str) -> Result<Prepared, String> {
    let (descriptor, revision) = inspect(root, owner)
        .map_err(|e| format!("case {}: package {owner}: inspect: {e}", case.name))?;
    let grants: Vec<_> = descriptor.requests.iter().copied().collect();
    let consent = ConsentV1 {
        root,
        owner,
        revision,
        grants: &grants,
    };
    Prepared::new(&consent, &[])
        .map_err(|e| format!("case {}: package {owner}: prepare: {e}", case.name))
}

/// The refusal code of one registry check failure.
#[must_use]
fn check_code(error: &CheckError) -> &'static str {
    match error {
        CheckError::MalformedChord { .. } => "malformed-chord",
        CheckError::UnknownCommand { .. } => "unknown-command",
        CheckError::UnknownAction { .. } => "unknown-action",
        CheckError::ActionCount { .. } => "action-count",
        CheckError::ChoiceWithoutValues { .. } => "choice-without-values",
        CheckError::DuplicateKey { .. } => "duplicate-key",
        CheckError::RemoveMissing { .. } => "remove-missing",
        CheckError::RemoveObserverMissing { .. } => "remove-observer-missing",
        CheckError::DuplicateRemoval { .. } => "duplicate-removal",
        CheckError::DuplicateObserverRemoval { .. } => "duplicate-observer-removal",
        CheckError::DuplicateAlias { .. } => "duplicate-alias",
        CheckError::ValuesOutsideChoice { .. } => "values-outside-choice",
        CheckError::ObserverWithoutHandler { .. } => "observer-without-handler",
    }
}

/// The refusal code of one typed argument refusal.
#[must_use]
fn args_code(error: &ArgsError) -> &'static str {
    match error {
        ArgsError::UnknownCommand { .. } => "unknown-command",
        ArgsError::Unavailable { .. } => "unavailable",
        ArgsError::UnknownArg { .. } => "unknown-arg",
        ArgsError::MissingArg { .. } => "missing-arg",
        ArgsError::NotInChoices { .. } => "not-in-choices",
        ArgsError::BadFlag { .. } => "bad-flag",
    }
}

/// Validate and deliver one finished request. The delivery fails with
/// the dispatcher wait code until the worker reports, so the loop
/// drains one completion per pass and retries; this mirrors the
/// delivery loop of the engine's scoped commands against the public
/// dispatcher API alone.
fn settle(host: &mut Dispatcher, request: &Request) -> Result<Vec<Proposal>, String> {
    let mut batch = Vec::new();
    loop {
        let delivered = host.deliver(request, |_session, proposals| {
            batch = proposals.to_vec();
        });
        match delivered {
            Ok(()) => return Ok(batch),
            Err(error) if error.code() == "dispatch-pending" => {
                let completion = host.wait(WAIT).map_err(|error| error.to_string())?;
                if completion.request.same(request) {
                    completion.result.map_err(|error| error.code().to_owned())?;
                }
            }
            Err(error) => return Err(error.code().to_owned()),
        }
    }
}

/// Recursively copy every entry of `src` into `dst`, replacing files
/// that already exist so a reload generation overwrites its package.
fn copy_tree(src: &Path, dst: &Path) -> Result<(), String> {
    fs::create_dir_all(dst).map_err(|e| format!("copy {}: {e}", dst.display()))?;
    for entry in fs::read_dir(src).map_err(|e| format!("read {}: {e}", src.display()))? {
        let entry = entry.map_err(|e| format!("entry {}: {e}", src.display()))?;
        let from = entry.path();
        let to = dst.join(entry.file_name());
        if from.is_dir() {
            copy_tree(&from, &to)?;
        } else {
            fs::copy(&from, &to).map_err(|e| format!("copy {}: {e}", from.display()))?;
        }
    }
    Ok(())
}

/// The package fixture directory the Stav leg materializes for `case`.
#[must_use]
fn package_fixture_dir(case: &Case) -> PathBuf {
    manifest::fixture_dir(case).join("stav")
}

/// The composition roots of one directory: both layers read the same
/// root, and a missing document simply contributes nothing.
fn composition_roots(dir: &Path) -> Roots<'_> {
    Roots {
        user: Some(dir),
        project: Some(dir),
    }
}

/// One component entry of the frozen catalog facts file.
#[derive(Deserialize)]
struct FactsEntry {
    id: String,
    #[serde(default)]
    requires: Vec<String>,
    #[serde(default)]
    owns: Vec<String>,
    #[serde(default)]
    protected: bool,
}

/// The frozen catalog facts file the composition check reads.
#[derive(Deserialize)]
struct FactsFile {
    components: Vec<FactsEntry>,
}

/// One declared settings shape of the package shapes file.
#[derive(Deserialize)]
struct ShapeEntry {
    kind: String,
    #[serde(default)]
    values: Vec<String>,
}

/// The vendored kind one shape kind name carries.
fn shape_kind(name: &str) -> Result<SettingKind, String> {
    match name {
        "bool" => Ok(SettingKind::Bool),
        "int" => Ok(SettingKind::Int),
        "float" => Ok(SettingKind::Float),
        "string" => Ok(SettingKind::Str),
        "choice" => Ok(SettingKind::Choice),
        other => Err(format!("unknown setting kind {other}")),
    }
}

/// The catalog facts of `case`: its own snapshot when the composition
/// directory carries one, else the frozen global snapshot.
fn catalog_facts(case: &Case, dir: &Path) -> Result<CatalogFacts, String> {
    let local = dir.join("catalog.json");
    let path = if local.is_file() {
        local
    } else {
        manifest::fixtures_root()
            .join("composition")
            .join("catalog.json")
    };
    let text = fs::read_to_string(&path)
        .map_err(|e| format!("case {}: {}: {e}", case.name, path.display()))?;
    let file: FactsFile = serde_json::from_str(&text)
        .map_err(|e| format!("case {}: {}: {e}", case.name, path.display()))?;
    Ok(CatalogFacts {
        components: file
            .components
            .into_iter()
            .map(|entry| ComponentFacts {
                id: entry.id,
                requires: entry.requires,
                owns: entry.owns,
                protected: entry.protected,
            })
            .collect(),
    })
}

/// The declared package settings shapes of the composition directory,
/// empty when it declares none.
fn package_shapes(case: &Case, dir: &Path) -> Result<PackageShapes, String> {
    let path = dir.join("packages.json");
    if !path.is_file() {
        return Ok(BTreeMap::new());
    }
    let text = fs::read_to_string(&path)
        .map_err(|e| format!("case {}: {}: {e}", case.name, path.display()))?;
    let file: BTreeMap<String, BTreeMap<String, ShapeEntry>> = serde_json::from_str(&text)
        .map_err(|e| format!("case {}: {}: {e}", case.name, path.display()))?;
    let mut shapes = BTreeMap::new();
    for (name, fields) in file {
        let mut declared = BTreeMap::new();
        for (field, entry) in fields {
            declared.insert(
                field,
                SettingShape {
                    kind: shape_kind(&entry.kind)?,
                    values: entry.values,
                },
            );
        }
        shapes.insert(name, declared);
    }
    Ok(shapes)
}

/// The settings map one decoded JSON object carries.
fn settings_map(value: &serde_json::Value) -> BTreeMap<String, serde_json::Value> {
    value
        .as_object()
        .map(|entries| {
            entries
                .iter()
                .map(|(k, v)| (k.clone(), v.clone()))
                .collect()
        })
        .unwrap_or_default()
}

/// The vendored rule of one decoded component instruction.
fn rule_of(rule: &plugin_composition::ComponentRule) -> Rule {
    Rule {
        enable: rule.enable,
        after: rule.after.clone(),
        settings: settings_map(&rule.settings),
    }
}

/// The vendored layer of one decoded composition document.
fn layer_of(origin: Origin, doc: &plugin_composition::Doc) -> Layer {
    let decoded = &doc.composition;
    Layer {
        origin,
        revision: doc.revision,
        locations: doc.locations.clone(),
        components: decoded
            .components
            .iter()
            .map(|(id, rule)| (id.clone(), rule_of(rule)))
            .collect(),
        presets: decoded
            .presets
            .iter()
            .map(|(name, preset)| {
                (
                    name.clone(),
                    crate::composition::Preset {
                        base: preset.base.clone(),
                        components: preset
                            .components
                            .iter()
                            .map(|(id, rule)| (id.clone(), rule_of(rule)))
                            .collect(),
                    },
                )
            })
            .collect(),
        modes: decoded
            .modes
            .iter()
            .map(|(name, binding)| (name.clone(), binding.preset.clone()))
            .collect(),
        packages: decoded
            .packages
            .iter()
            .map(|(name, value)| (name.clone(), settings_map(value)))
            .collect(),
    }
}

/// The vendored layers of the decoded documents, user layer first.
fn layers_of(documents: &plugin_composition::Documents) -> Vec<Layer> {
    let mut out = Vec::new();
    if let Some(doc) = &documents.user {
        out.push(layer_of(Origin::User, doc));
    }
    if let Some(doc) = &documents.project {
        out.push(layer_of(Origin::Project, doc));
    }
    out
}

/// The composition stage rows of `case`: the initial generation, then
/// the switched generation when the case names a mode.
fn run_composition(case: &Case) -> Result<Vec<serde_json::Value>, String> {
    let dir = manifest::fixture_dir(case).join("composition");
    if !dir.is_dir() {
        return Ok(Vec::new());
    }
    let catalog = catalog_facts(case, &dir)?;
    let shapes = package_shapes(case, &dir)?;
    let documents = plugin_composition::resolve(&composition_roots(&dir))
        .map_err(|e| format!("case {}: composition resolve: {e}", case.name))?;
    let layers = layers_of(&documents);
    let generations = CompositionGenerations::default();
    let mut rows = vec![stage_row(
        &generations,
        &catalog,
        &shapes,
        &layers,
        "",
        "initial",
    )];
    if !case.switch_mode.is_empty() {
        let layers = if case.composition_reload {
            let reload = manifest::fixture_dir(case).join("composition-reload");
            let documents = plugin_composition::resolve(&composition_roots(&reload))
                .map_err(|e| format!("case {}: composition reload resolve: {e}", case.name))?;
            layers_of(&documents)
        } else {
            layers
        };
        rows.push(stage_row(
            &generations,
            &catalog,
            &shapes,
            &layers,
            &case.switch_mode,
            "switched",
        ));
    }
    Ok(rows)
}

/// One generation stage row: the stage, the mode, the generation id
/// and its plan, or the sorted failure codes when the swap refused.
#[allow(clippy::too_many_lines)]
fn stage_row(
    generations: &CompositionGenerations,
    catalog: &CatalogFacts,
    shapes: &PackageShapes,
    layers: &[Layer],
    mode: &str,
    stage: &str,
) -> serde_json::Value {
    match generations.switch(catalog, shapes, layers, mode) {
        Ok(generation) => serde_json::json!({
            "stage": stage,
            "mode": mode,
            "generation": generation.id,
            "order": generation.plan.order,
            "component_settings": generation.plan.component_settings,
            "packages": generation.plan.packages,
        }),
        Err(SwitchRefusal::Failed(failures)) => serde_json::json!({
            "stage": stage,
            "mode": mode,
            "refused": failures.iter().map(|f| f.code).collect::<Vec<_>>(),
        }),
        Err(SwitchRefusal::Unchanged) => serde_json::json!({
            "stage": stage,
            "mode": mode,
            "refused": ["composition-unchanged"],
        }),
    }
}

/// The refusal code one composition variant must produce: the first
/// sorted code of the decode-and-check pipeline over the variant's
/// composition documents, or `merged` when nothing refuses it.
fn composition_refused_code(case: &Case, variant: &str, dir: &Path) -> Result<String, String> {
    let catalog = catalog_facts(case, dir)?;
    let shapes = package_shapes(case, dir)?;
    let documents = plugin_composition::resolve(&composition_roots(dir)).map_err(|e| {
        format!(
            "case {}: refusal {variant}: composition resolve: {e}",
            case.name
        )
    })?;
    let layers = layers_of(&documents);
    let failures = crate::composition::check(&catalog, &shapes, &layers, "");
    Ok(failures
        .first()
        .map_or_else(|| "merged".to_owned(), |failure| failure.code.to_owned()))
}

/// The refusal code for the projections stage: the projection merge of
/// the package's declarations, or `merged` when nothing refuses them.
fn projection_refusal_code(prepared: &Prepared) -> String {
    let mut projections = kage_plugin::projections::ProjectionRegistry::default();
    match projections.merge_layer(&prepared.registration().projections, 1) {
        Ok(()) => "merged".to_owned(),
        Err(_) => "declaration-projection".to_owned(),
    }
}

/// The merged projection snapshot's rendering of every block probe of
/// `case`: the retained frame and the evaluation counts of the first
/// render and its immediate repaint. The leg double-renders every
/// probe to pin the cache, and the revoked probe paints the held
/// placeholder while its grant is withdrawn.
fn run_projection_probes(
    case: &Case,
    packages: &[Arc<Prepared>],
    load_order: &[(String, PathBuf)],
) -> Result<Vec<serde_json::Value>, String> {
    if case.projections.is_empty() {
        return Ok(Vec::new());
    }
    let case_name = case.name.as_str();
    let mut registry = kage_plugin::projections::ProjectionRegistry::default();
    for (index, (owner, root)) in load_order.iter().enumerate() {
        let prepared = prepare_package(case, root, owner)?;
        let layer = u64::try_from(index + 1).unwrap_or(u64::MAX);
        registry
            .merge_layer(&prepared.registration().projections, layer)
            .map_err(|e| format!("case {case_name}: package {owner}: projection merge: {e}"))?;
    }
    let owners: Vec<&str> = load_order.iter().map(|(owner, _)| owner.as_str()).collect();
    let grants = kage_plugin::projections::ProjectionGrants::all(&owners);
    let projections = kage_plugin::projections::snapshot_renderers(&registry, packages, &grants)
        .map_err(|e| format!("case {case_name}: projection snapshot: {e}"))?;
    let mut rows = Vec::new();
    for probe in case.projections.iter().filter(|p| !p.lua_only) {
        let Some(projection) = projections.iter().find(|p| p.kind() == probe.kind) else {
            return Err(format!(
                "case {case_name}: probe {}: no projection registered",
                probe.kind
            ));
        };
        if probe.revoke {
            grants.set_granted(projection.owner(), false);
        }
        let mut payload = probe.payload.clone();
        if projection.exact_width()
            && let Some(object) = payload.as_object_mut()
        {
            object.insert("width".into(), serde_json::json!(probe.width));
        }
        let frame = projection.render(&payload);
        let first = projection.evaluation_count();
        let again = projection.render(&payload);
        let repaint = projection.evaluation_count();
        if probe.revoke {
            grants.set_granted(projection.owner(), true);
        }
        if !projection_frames_agree(frame.as_ref(), again) {
            return Err(format!(
                "case {case_name}: probe {}: repaint changed the frame",
                probe.kind
            ));
        }
        rows.push(serde_json::json!({
            "kind": probe.kind,
            "frame": projection_frame_value(frame),
            "evals": [first, repaint],
        }));
    }
    Ok(rows)
}

/// Whether the repaint of one probe retained the frame: pending stays
/// pending and a settled frame repeats.
fn projection_frames_agree(
    first: Option<&kage_plugin::projections::ProjectionFrame>,
    again: Option<kage_plugin::projections::ProjectionFrame>,
) -> bool {
    use kage_plugin::projections::ProjectionFrame;
    match (first, again) {
        (None, None)
        | (Some(ProjectionFrame::Removed), Some(ProjectionFrame::Removed))
        | (Some(ProjectionFrame::Failed), Some(ProjectionFrame::Failed)) => true,
        (Some(ProjectionFrame::Body(left)), Some(ProjectionFrame::Body(right))) => left == &right,
        _ => false,
    }
}

/// The JSON row of one rendered frame: the body variants or the
/// retained placeholder state.
fn projection_frame_value(
    frame: Option<kage_plugin::projections::ProjectionFrame>,
) -> serde_json::Value {
    match frame {
        None => serde_json::json!("pending"),
        Some(kage_plugin::projections::ProjectionFrame::Removed) => serde_json::json!("removed"),
        Some(kage_plugin::projections::ProjectionFrame::Failed) => serde_json::json!("failed"),
        Some(kage_plugin::projections::ProjectionFrame::Body(variants)) => {
            serde_json::json!({
                "variants": variants.iter().map(|v| serde_json::json!({
                    "min_width": v.min_width,
                    "folded": v.folded,
                    "body": serde_json::to_value(&v.body)
                        .unwrap_or(serde_json::Value::Null),
                })).collect::<Vec<_>>(),
            })
        }
    }
}
