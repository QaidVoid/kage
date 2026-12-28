//! Engine pins for the dormant Stav timers: one fixture package of
//! timer, hook and command handlers driven through the [`Scheduler`]
//! and the delay engine.

use std::fs;
use std::sync::mpsc;
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use stav::{CancelToken, Value};

use super::{EntryKind, Heap, Scheduler, TimerAction, checked_deadline};
use crate::api::{HostLog, LogLevel, SharedHostLog};
use crate::hooks::{CallOutput, EFFECT_BYTES, Fault, HookMode};
use crate::typed_input::extension::{ConsentV1, Prepared, inspect};

const OWNER: &str = "ticktock";

/// The owner of the second fixture package, which declares the same
/// `tick` key as the first, so cross-package scoping is observable.
const SECOND: &str = "tock";

/// The fixture module: every timer shape the engine pins, plus the
/// delay hook handlers the fixture delay kind drives in steps.
const MODULE: &str = "\
fn tick(payload: Str) -> List<TimerEffect> = [note(\"tick #{payload}\")]
fn queue(payload: Str) -> List<TimerEffect> = [schedule(\"tick\", payload)]
fn rearm(payload: Str) -> List<TimerEffect> = [note(\"rearm #{payload}\"), repeat(\"rearm\", payload, 50)]
fn stopself(payload: Str) -> List<TimerEffect> = [note(\"once\"), cancel(\"stopself\")]
fn boom(payload: Str) -> List<TimerEffect> = [fail(\"boom #{payload}\")]
fn quiet(payload: Str) -> List<TimerEffect> = [cancel(\"tick\")]
fn hold(payload: Str) -> List<ObserveEffect> = [delay(400)]
fn edge(payload: Str) -> List<ObserveEffect> = [delay(500)]
fn capf(payload: Str) -> List<ObserveEffect> = [delay(600)]
fn neg(payload: Str) -> List<ObserveEffect> = [delay(-1)]
fn zero(payload: Str) -> List<ObserveEffect> = [delay(0), note(\"zero\")]
fn mix(payload: Str) -> List<ObserveEffect> = [note(\"first\"), delay(100), note(\"second\")]
fn say(input: Str) -> List<CommandEffect> = []
";

/// The fixture entry: one block per handler. The `timer` keys are the
/// request handles; the hooks are the delay-kind fixtures; `say` is
/// the no-op command the queued host jobs run.
const ENTRY: &str = "\
import \"./modules/review.stav\" as review
timer tick { run = review.tick }
timer queue { run = review.queue }
timer rearm { run = review.rearm }
timer stopself { run = review.stopself }
timer boom { run = review.boom }
timer quiet { run = review.quiet }
hook hold { run = review.hold }
hook edge { run = review.edge }
hook capf { run = review.capf }
hook neg { run = review.neg }
hook zero { run = review.zero }
hook mix { run = review.mix }
command say { run = review.say }
";

/// The second fixture module: the same `tick` key as the first
/// package, plus the handlers that arm and cancel it, so the
/// cross-package scoping of keys and cancels is observable.
const MODULE_SECOND: &str = "\
fn tick(payload: Str) -> List<TimerEffect> = [note(\"tock tick #{payload}\")]
fn starter(payload: Str) -> List<TimerEffect> = [defer(\"tick\", \"from-b\", 10)]
fn stopper(payload: Str) -> List<TimerEffect> = [note(\"stopper\"), cancel(\"tick\")]
";

/// The second fixture entry, with a grant-free descriptor: the timers
/// need no capability at all.
const ENTRY_SECOND: &str = "\
import \"./modules/review.stav\" as review
timer tick { run = review.tick }
timer starter { run = review.starter }
timer stopper { run = review.stopper }
";

/// What the host sink saw, split the way the fault contract splits it.
#[derive(Default, Clone)]
struct Recorded {
    notes: Vec<String>,
    errors: Vec<String>,
}

/// A sink that forwards notes and errors into a shared recording.
struct Forwarder(Arc<Mutex<Recorded>>);

impl HostLog for Forwarder {
    fn notify(&mut self, message: &str) {
        self.0.lock().unwrap().notes.push(message.to_owned());
    }

    fn log(&mut self, level: LogLevel, message: &str) {
        if level == LogLevel::Error {
            self.0.lock().unwrap().errors.push(message.to_owned());
        }
    }
}

/// A shared sink and the recording it fills.
fn sink() -> (SharedHostLog, Arc<Mutex<Recorded>>) {
    let recorded = Arc::new(Mutex::new(Recorded::default()));
    let shared: SharedHostLog = Arc::new(Mutex::new(Box::new(Forwarder(Arc::clone(&recorded)))));
    (shared, recorded)
}

/// Check the fixture package exactly as the host loads it, like the
/// projections fixtures do.
fn package() -> Prepared {
    let descriptor =
        "descriptor_version = 1\napi = 1\ncapabilities = [draft_insert, hook_events]\n";
    let manifest = format!("name = \"{OWNER}\"\nversion = \"0.1.0\"\n");
    let mut files: Vec<(&'static str, String)> = vec![
        ("kage.plugin.stav", descriptor.to_owned()),
        ("init.stav", ENTRY.to_owned()),
        ("modules/review.stav", MODULE.to_owned()),
    ];
    files.push((stav::manifest::FILE_NAME, manifest));
    package_files(OWNER, &files)
}

/// A checked package from written files; the tempdir may vanish once
/// the program holds its sources.
fn package_files(owner: &str, files: &[(&'static str, String)]) -> Prepared {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().join(owner);
    fs::create_dir_all(root.join("modules")).unwrap();
    for (path, body) in files {
        fs::write(root.join(path), body).unwrap();
    }
    let (descriptor, revision) = inspect(&root, owner).unwrap();
    let grants: Vec<_> = descriptor.requests.iter().copied().collect();
    let consent = ConsentV1 {
        root: root.as_path(),
        owner,
        revision,
        grants: &grants,
    };
    match Prepared::new(&consent, &[]) {
        Ok(prepared) => prepared,
        Err(error) => panic!("package {owner} failed to check: {error}"),
    }
}

/// The second fixture package: the same `tick` key under another
/// owner, declared with an empty capability list.
fn second_package() -> Prepared {
    let descriptor = "descriptor_version = 1\napi = 1\ncapabilities = []\n";
    let manifest = format!("name = \"{SECOND}\"\nversion = \"0.1.0\"\n");
    package_files(
        SECOND,
        &[
            ("kage.plugin.stav", descriptor.to_owned()),
            ("init.stav", ENTRY_SECOND.to_owned()),
            ("modules/review.stav", MODULE_SECOND.to_owned()),
            (stav::manifest::FILE_NAME, manifest),
        ],
    )
}

/// A scheduler over the fixture package with a recording sink.
fn scheduler() -> (Scheduler, Arc<Mutex<Recorded>>) {
    let (shared, recorded) = sink();
    let scheduler = Scheduler::start(vec![package()], shared).unwrap();
    (scheduler, recorded)
}

/// A scheduler over both fixture packages with a recording sink.
fn scheduler_two() -> (Scheduler, Arc<Mutex<Recorded>>) {
    let (shared, recorded) = sink();
    let scheduler = Scheduler::start(vec![package(), second_package()], shared).unwrap();
    (scheduler, recorded)
}

/// The recording, read out.
fn seen(recorded: &Mutex<Recorded>) -> Recorded {
    recorded.lock().unwrap().clone()
}

/// A deadline far enough out that no test call expires.
fn future() -> Instant {
    Instant::now() + Duration::from_secs(5)
}

/// Wait until the earliest pending entry is due, so a choreography
/// step that needs a due pass starts with the deadline already spent
/// instead of guessing it with a fixed sleep.
fn wait_due(scheduler: &Scheduler) {
    let deadline = Instant::now() + Duration::from_secs(5);
    while scheduler
        .next_wait()
        .is_some_and(|wait| wait > Duration::ZERO)
    {
        assert!(
            Instant::now() < deadline,
            "the pending entry never came due"
        );
        thread::sleep(Duration::from_millis(2));
    }
}

/// One `TimerEffect` variant value with named payload fields, the
/// shape a timer handler returns.
fn effect_of(ty: &str, name: &str, fields: &[(&str, Value)]) -> Value {
    Value::Variant {
        ty: ty.to_owned(),
        name: name.to_owned(),
        fields: Some(
            fields
                .iter()
                .map(|(key, value)| (key.to_string(), value.clone()))
                .collect(),
        ),
    }
}

/// Decode a list of values, the shape a timer handler returned.
fn decode(values: Vec<Value>) -> Result<Vec<TimerAction>, Fault> {
    super::decode_timer_output(&Value::List(values))
}

#[test]
fn a_defer_fires_once_near_its_deadline_and_cancel_stops_it() {
    let (mut scheduler, recorded) = scheduler();
    scheduler.defer("tick", "one", 80).unwrap();
    scheduler.run_until(Duration::from_millis(400));
    assert_eq!(
        seen(&recorded).notes,
        vec!["tick one".to_owned()],
        "the one-shot fired once"
    );

    // A cancel before the deadline removes the pending one-shot for
    // good, like `kage.timer.cancel` on the Lua side.
    scheduler.defer("tick", "two", 80).unwrap();
    scheduler.cancel("tick");
    scheduler.run_until(Duration::from_millis(400));
    assert_eq!(
        seen(&recorded).notes,
        vec!["tick one".to_owned()],
        "the cancelled one-shot never fired"
    );
    assert!(scheduler.quiescent());
}

#[test]
fn a_raising_timer_stops_and_logs_once() {
    let (mut scheduler, recorded) = scheduler();
    scheduler.repeat("boom", "x", 50).unwrap();
    scheduler.run_until(Duration::from_millis(250));
    let seen = seen(&recorded);
    assert_eq!(seen.errors.len(), 1, "one log line, not one per tick");
    assert!(
        seen.errors[0].contains("timer callback from 'ticktock' raised and was stopped"),
        "got: {}",
        seen.errors[0]
    );
    assert_eq!(
        seen.errors[0].matches("raised").count(),
        1,
        "no doubled raised"
    );
    assert!(seen.errors[0].contains("boom"));
    assert_eq!(scheduler.timer_evaluations(), 1, "no further invocation");
    assert!(scheduler.quiescent());
}

#[test]
fn a_due_pass_waits_for_the_running_job_to_settle() {
    let (mut scheduler, recorded) = scheduler();
    scheduler.defer("tick", "early", 0).unwrap();
    scheduler.queue_job(&format!("{OWNER}.say"), "{}", "job1");
    assert!(scheduler.run_turn());
    let traces = scheduler.traces();
    assert_eq!(
        traces,
        vec!["job1".to_owned(), "tick early".to_owned()],
        "the pass ran only once the job's delivery was consumed"
    );
    assert!(seen(&recorded).errors.is_empty());
}

#[test]
fn schedule_runs_after_the_job_and_before_the_next_queued_job() {
    let (mut scheduler, recorded) = scheduler();
    scheduler.queue_job(&format!("{OWNER}.say"), "{}", "job1");
    scheduler.queue_job(&format!("{OWNER}.say"), "{}", "job2");
    scheduler.schedule("tick", "s").unwrap();
    assert!(scheduler.run_turn());
    assert!(scheduler.run_turn());
    let traces = scheduler.traces();
    assert_eq!(
        traces,
        vec!["job1".to_owned(), "tick s".to_owned(), "job2".to_owned()],
        "the scheduled callback ran between the two queued jobs"
    );
    assert!(seen(&recorded).errors.is_empty());
}

#[test]
fn a_callback_scheduled_from_a_timer_waits_for_the_next_queued_job() {
    let (mut scheduler, recorded) = scheduler();
    scheduler.repeat("queue", "{}", 50).unwrap();
    // The holder turn gives the repeat a turn whose pass runs it while
    // both labeled jobs are still queued; the deadline is polled, not
    // guessed with a fixed sleep.
    wait_due(&scheduler);
    scheduler.queue_job(&format!("{OWNER}.say"), "{}", "");
    scheduler.queue_job(&format!("{OWNER}.say"), "{}", "job1");
    scheduler.queue_job(&format!("{OWNER}.say"), "{}", "job2");
    assert!(scheduler.run_turn(), "holder turn");
    assert_eq!(
        scheduler.timer_evaluations(),
        1,
        "the holder turn's pass ran the repeat, which scheduled the tick"
    );
    // Cancelling the repeat keeps later passes from scheduling more
    // ticks while the choreography drains.
    scheduler.cancel("queue");
    assert!(scheduler.run_turn(), "job1 turn");
    assert!(scheduler.run_turn(), "job2 turn");
    let traces = scheduler.traces();
    assert_eq!(
        traces,
        vec!["job1".to_owned(), "tick {}".to_owned(), "job2".to_owned()],
        "the scheduled callback ran after the next queued job and \
         before the one after it"
    );
    assert!(!scheduler.run_turn(), "nothing is left to drive");
    assert!(seen(&recorded).errors.is_empty());
}

#[test]
fn a_timer_repeats_at_the_floor_interval_until_cancelled() {
    let (mut scheduler, recorded) = scheduler();
    // A request below the floor is raised to the 50 ms floor.
    scheduler.repeat("tick", "r", 10).unwrap();
    scheduler.run_until(Duration::from_millis(220));
    let repeats = seen(&recorded);
    assert!(
        repeats.notes.len() >= 2 && repeats.notes.len() <= 8,
        "floor spacing, not the requested 10 ms: {:?}",
        repeats.notes
    );
    assert!(repeats.notes.iter().all(|note| note == "tick r"));
    let fired = repeats.notes.len();
    scheduler.cancel("tick");
    scheduler.run_until(Duration::from_millis(150));
    assert_eq!(seen(&recorded).notes.len(), fired, "no more ticks");
}

#[test]
fn a_generation_install_cancels_every_pending_timer() {
    let (mut scheduler, recorded) = scheduler();
    scheduler.defer("tick", "late", 5000).unwrap();
    let plain = crate::typed_input::api::example(false)
        .iter()
        .map(|(path, body)| (*path, body.clone()))
        .collect::<Vec<_>>();
    let plain = package_files("local-review", &plain);
    scheduler.install(vec![plain]).unwrap();
    assert!(
        scheduler.quiescent(),
        "the reload cancelled the pending timer"
    );
    scheduler.run_until(Duration::from_millis(120));
    assert!(scheduler.traces().is_empty());
    assert!(seen(&recorded).errors.is_empty());
}

#[test]
fn requests_replace_earlier_pending_ones_under_the_same_key() {
    let (mut scheduler, recorded) = scheduler();
    scheduler.defer("tick", "first", 100).unwrap();
    scheduler.defer("tick", "second", 100).unwrap();
    scheduler.run_until(Duration::from_millis(400));
    let seen = seen(&recorded);
    assert_eq!(seen.notes, vec!["tick second".to_owned()]);
    assert_eq!(seen.errors, Vec::<String>::new());
}

#[test]
fn a_negative_deferral_runs_at_once_and_overflow_is_refused() {
    let (mut scheduler, recorded) = scheduler();
    scheduler.defer("tick", "neg", -5).unwrap();
    assert!(scheduler.run_turn());
    assert_eq!(scheduler.traces(), vec!["tick neg".to_owned()]);
    // The deadline guard refuses a delay Instant cannot represent,
    // with the Lua wording.
    let refused =
        super::checked_deadline(Duration::from_secs(u64::MAX - 1), super::EntryKind::Defer)
            .unwrap_err();
    assert!(refused.to_string().contains("ms is too large"));
    assert!(scheduler.quiescent());
    assert!(seen(&recorded).errors.is_empty());
}

#[test]
fn a_positive_delay_outside_a_tool_or_provider_handler_faults_the_call() {
    let package = package();
    let token = CancelToken::new();
    let out = package.call_hook("review.hold", HookMode::Observe, "{}", future(), &token);
    let Err(Fault::Raised(message)) = out else {
        panic!("expected a refusal, got {out:?}");
    };
    assert!(
        message.contains(
            "delay: only a tool or provider handler can delay without blocking its worker"
        ),
        "got: {message}"
    );
}

#[test]
fn a_delay_above_the_cap_faults_the_call() {
    let package = package();
    let token = CancelToken::new();
    let out = package.call_hook("review.capf", HookMode::Delay, "{}", future(), &token);
    let Err(Fault::Raised(message)) = out else {
        panic!("expected a refusal, got {out:?}");
    };
    assert!(
        message.contains("exceeds cap of 500 ms")
            && message.contains("loop the sleep instead so cancellation stays responsive"),
        "got: {message}"
    );
}

#[test]
fn a_negative_delay_faults_the_call() {
    let package = package();
    let token = CancelToken::new();
    let out = package.call_hook("review.neg", HookMode::Delay, "{}", future(), &token);
    let Err(Fault::Raised(message)) = out else {
        panic!("expected a refusal, got {out:?}");
    };
    assert!(
        message.contains("delay: duration must be non-negative"),
        "got: {message}"
    );
}

#[test]
fn a_zero_delay_is_a_noop_in_every_handler_kind() {
    let package = package();
    let token = CancelToken::new();
    let observe = package.call_hook("review.zero", HookMode::Observe, "{}", future(), &token);
    assert_eq!(
        observe.unwrap(),
        CallOutput::Observe {
            notes: vec!["zero".to_owned()],
            session: Vec::new(),
            emits: Vec::new()
        },
        "the zero delay was skipped and the notes are the output"
    );
    let delay = package.call_hook("review.zero", HookMode::Delay, "{}", future(), &token);
    assert_eq!(
        delay.unwrap(),
        CallOutput::Observe {
            notes: vec!["zero".to_owned()],
            session: Vec::new(),
            emits: Vec::new()
        },
        "the delay kind skips a zero delay too"
    );
}

#[test]
fn a_delay_carries_the_notes_of_its_call() {
    let package = package();
    let token = CancelToken::new();
    let out = package.call_hook("review.mix", HookMode::Delay, "{}", future(), &token);
    assert_eq!(
        out.unwrap(),
        CallOutput::Delay(
            Duration::from_millis(100),
            vec!["first".to_owned(), "second".to_owned()]
        ),
        "the host has the whole call's notes before it waits"
    );
}

#[test]
fn a_cancelled_delay_ends_at_once_and_the_worker_stays_free() {
    let (scheduler, recorded) = scheduler();
    let cancel = CancelToken::new();
    // The probe shares the evaluation worker: while the host performs
    // the delay off it, another handler can run on it. The canceller
    // ends the wait as soon as the probe has proven that, so no fixed
    // sleep guesses the timing.
    let (probe_done_tx, probe_done_rx) = mpsc::channel::<()>();
    let stop = cancel.clone();
    let canceller = thread::spawn(move || {
        probe_done_rx.recv().expect("the probe finished");
        stop.cancel();
    });
    let probe_tx = scheduler.worker.tx.clone().unwrap();
    let packages = scheduler.packages.clone();
    let probe_token = CancelToken::new();
    let probe = thread::spawn(move || {
        thread::sleep(Duration::from_millis(80));
        let (tx, rx) = mpsc::channel();
        probe_tx
            .send(Box::new(move || {
                let _ =
                    tx.send(packages[0].call_timers("review.tick", "{}", future(), &probe_token));
            }))
            .unwrap();
        let answer = rx
            .recv_timeout(Duration::from_secs(2))
            .unwrap()
            .expect("the worker evaluated the probe during the delay");
        let _ = probe_done_tx.send(());
        answer
    });
    let started = Instant::now();
    let out = scheduler.drive_delay(0, "review.hold", "{}", &cancel);
    let elapsed = started.elapsed();
    assert!(
        matches!(&out, Err(Fault::Raised(message)) if message.contains("cancelled")),
        "got: {out:?}"
    );
    // The cancel lands right after the probe, well inside the 400 ms
    // delay even on a loaded runner, so no further invocation happens.
    assert!(
        elapsed < Duration::from_millis(390),
        "the cancel ended the wait at once, took {elapsed:?}"
    );
    assert_eq!(scheduler.timer_evaluations(), 1, "no further invocation");
    assert_eq!(
        probe.join().unwrap(),
        vec![TimerAction::Note("tick {}".to_owned())]
    );
    canceller.join().unwrap();
    assert!(seen(&recorded).errors.is_empty());
}

/// A repeating handler that returns `cancel` of its own key stops
/// after one delivery: the entry stayed live across its handler call,
/// so the cancel reached it and the pass never reschedules it.
#[test]
fn a_repeating_handler_cancelling_itself_stops_after_one_delivery() {
    let (mut scheduler, recorded) = scheduler();
    scheduler.repeat("stopself", "{}", 50).unwrap();
    scheduler.run_until(Duration::from_millis(200));
    assert_eq!(
        seen(&recorded).notes,
        vec!["once".to_owned()],
        "one delivery, then the self-cancel"
    );
    assert_eq!(scheduler.timer_evaluations(), 1, "no further invocation");
    assert!(
        scheduler.quiescent(),
        "the self-cancel removed the live entry"
    );
    assert!(seen(&recorded).errors.is_empty());
}

/// A repeating handler that re-arms its own key replaces its own live
/// entry instead of doubling it: one delivery and one live entry per
/// pass, however many passes run.
#[test]
fn a_repeating_handler_rearming_itself_never_doubles_entries() {
    let (mut scheduler, recorded) = scheduler();
    scheduler.repeat("rearm", "{}", 50).unwrap();
    for turn in 0..3 {
        assert!(scheduler.run_turn(), "turn {turn} stalled");
        assert_eq!(
            scheduler.timer_evaluations(),
            turn + 1,
            "exactly one delivery per pass"
        );
        let live = scheduler
            .heap
            .live
            .values()
            .filter(|entry| entry.key == "rearm")
            .count();
        assert_eq!(live, 1, "one live entry under the key after pass {turn}");
    }
    assert_eq!(
        seen(&recorded).notes,
        vec![
            "rearm {}".to_owned(),
            "rearm {}".to_owned(),
            "rearm {}".to_owned()
        ],
        "one note per pass"
    );
    scheduler.cancel("rearm");
    assert!(scheduler.quiescent());
    assert!(seen(&recorded).errors.is_empty());
}

/// A raising one-shot logs once, names the declaring package and never
/// carries the repeating-timer "and was stopped" suffix.
#[test]
fn a_raising_one_shot_logs_once_without_the_stopped_suffix() {
    let (mut scheduler, recorded) = scheduler();
    scheduler.defer("boom", "x", 0).unwrap();
    assert!(scheduler.run_turn());
    let seen = seen(&recorded);
    assert_eq!(seen.errors.len(), 1, "one log line");
    assert!(
        seen.errors[0].contains("defer callback from 'ticktock' raised: ")
            && seen.errors[0].contains("boom"),
        "got: {}",
        seen.errors[0]
    );
    assert_eq!(seen.errors[0].matches("raised").count(), 1);
    assert!(
        !seen.errors[0].contains("and was stopped"),
        "got: {}",
        seen.errors[0]
    );
    assert!(scheduler.quiescent());
}

/// A key no installed package declares is refused by name for both
/// request kinds, and nothing is armed.
#[test]
fn an_unknown_key_is_refused_by_name() {
    let (mut scheduler, recorded) = scheduler();
    let refused = scheduler.defer("x", "{}", 0).unwrap_err();
    assert!(
        refused.to_string().contains("defer: no timer named 'x'"),
        "got: {refused}"
    );
    let refused = scheduler.repeat("x", "{}", 50).unwrap_err();
    assert!(
        refused.to_string().contains("timer: no timer named 'x'"),
        "got: {refused}"
    );
    assert!(scheduler.quiescent());
    assert!(seen(&recorded).errors.is_empty());
}

/// Interval requests clamp like the Lua timer path: a negative
/// interval runs at the floor instead of being refused. An interval
/// the clock cannot represent refuses with the timer wording no
/// matter which request kind carries it (pinned at the unit level:
/// every millisecond value an i64 can hold fits the monotonic clock,
/// so only a direct `Duration` probe reaches the refusal).
#[test]
fn interval_requests_clamp_and_overflow_refuses() {
    let (mut scheduler, recorded) = scheduler();
    scheduler.repeat("tick", "r", -5).unwrap();
    scheduler.run_until(Duration::from_millis(200));
    assert!(
        !seen(&recorded).notes.is_empty(),
        "the negative request still fired at the floor"
    );
    scheduler.cancel("tick");
    let refused =
        checked_deadline(Duration::from_secs(u64::MAX - 1), EntryKind::Repeat).unwrap_err();
    assert!(
        refused.to_string().contains("timer: ms is too large"),
        "got: {refused}"
    );
    assert!(scheduler.quiescent());
    assert!(seen(&recorded).errors.is_empty());
}

/// A delay exactly at the cap is a request, not a refusal.
#[test]
fn a_delay_at_the_cap_is_accepted() {
    let package = package();
    let token = CancelToken::new();
    let out = package.call_hook("review.edge", HookMode::Delay, "{}", future(), &token);
    assert_eq!(
        out.unwrap(),
        CallOutput::Delay(Duration::from_millis(500), Vec::new()),
        "the boundary delay is a request the host performs"
    );
}

/// The notes a delay step carried reach the sink and the trace before
/// the host waits, so a cancellation during the wait cannot drop them.
#[test]
fn a_cancelled_delay_keeps_the_notes_it_already_carried() {
    let (scheduler, recorded) = scheduler();
    let cancel = CancelToken::new();
    let stop = cancel.clone();
    thread::spawn(move || {
        thread::sleep(Duration::from_millis(20));
        stop.cancel();
    });
    let out = scheduler.drive_delay(0, "review.mix", "{}", &cancel);
    assert!(
        matches!(&out, Err(Fault::Raised(message)) if message.contains("cancelled")),
        "got: {out:?}"
    );
    let seen = seen(&recorded);
    assert_eq!(
        seen.notes,
        vec!["first".to_owned(), "second".to_owned()],
        "every note the step carried survived the cancellation"
    );
    assert_eq!(
        scheduler.traces(),
        vec!["first".to_owned(), "second".to_owned()]
    );
    assert_eq!(scheduler.timer_evaluations(), 1, "no further invocation");
    assert!(seen.errors.is_empty());
}

/// The declared `quiet` handler cancels another pending entry of its
/// own package: the targeted one-shot never fires.
#[test]
fn a_handler_cancel_stops_another_entry_of_its_package() {
    let (mut scheduler, recorded) = scheduler();
    scheduler.defer("tick", "one", 80).unwrap();
    scheduler.defer("quiet", "{}", 10).unwrap();
    scheduler.run_until(Duration::from_millis(300));
    assert!(
        seen(&recorded).notes.is_empty(),
        "got: {:?}",
        seen(&recorded).notes
    );
    assert!(scheduler.quiescent(), "the handler cancel removed the tick");
    assert!(seen(&recorded).errors.is_empty());
}

/// Two packages declaring the same key never interfere: a scheduler
/// request under the key arms the first declaring package, and a
/// handler's cancel reaches only its own package's pending entry.
#[test]
fn cross_package_keys_do_not_interfere() {
    let (mut scheduler, recorded) = scheduler_two();
    scheduler.defer("tick", "A", 60).unwrap();
    scheduler.schedule("starter", "{}").unwrap();
    scheduler.schedule("stopper", "{}").unwrap();
    scheduler.run_until(Duration::from_millis(300));
    let seen = seen(&recorded);
    assert_eq!(
        seen.notes,
        vec!["stopper".to_owned(), "tick A".to_owned()],
        "tock's cancel removed tock's own pending tick, not ticktock's"
    );
    assert!(seen.errors.is_empty());
    assert!(scheduler.quiescent());
}

/// A due entry whose handler address is absent from the generation
/// stops with the one-line failure shape instead of vanishing
/// silently.
#[test]
fn a_missing_handler_is_logged_once_through_the_failure_shape() {
    let (mut scheduler, recorded) = scheduler();
    // Arm a heap entry under a key no entry of the generation declares;
    // the pass must stop it loudly, not skip it.
    scheduler.heap.arm_at(
        EntryKind::Defer,
        "ghost".to_owned(),
        "{}".to_owned(),
        Instant::now(),
        None,
        0,
    );
    assert!(scheduler.run_turn());
    let seen = seen(&recorded);
    assert_eq!(seen.errors.len(), 1, "one log line, not silence");
    assert!(
        seen.errors[0].contains("defer callback from 'ticktock' raised:"),
        "got: {}",
        seen.errors[0]
    );
    assert!(scheduler.quiescent(), "the dead entry did not stay live");
}

/// The decoder refuses every shape outside the effect contract: not a
/// list, a payloadless variant, a foreign type name, an unknown
/// action, a wrong field type, a missing field and a control
/// character.
#[test]
fn a_malformed_timer_output_is_refused_whole() {
    let malformed = Fault::Raised("timer output".to_owned());
    let bare = Value::Variant {
        ty: "TimerEffect".to_owned(),
        name: "note".to_owned(),
        fields: None,
    };
    let wrong_type = effect_of(
        "ObserveEffect",
        "note",
        &[("text", Value::Str("x".to_owned()))],
    );
    let unknown = effect_of(
        "TimerEffect",
        "stop",
        &[("key", Value::Str("tick".to_owned()))],
    );
    let wrong_field = effect_of("TimerEffect", "note", &[("text", Value::Int(1))]);
    let missing = effect_of(
        "TimerEffect",
        "schedule",
        &[("payload", Value::Str("{}".to_owned()))],
    );
    let control = effect_of(
        "TimerEffect",
        "note",
        &[("text", Value::Str("a\u{7}b".to_owned()))],
    );
    assert_eq!(
        super::decode_timer_output(&Value::Int(1)),
        Err(malformed.clone())
    );
    for value in [bare, wrong_type, unknown, wrong_field, missing, control] {
        assert_eq!(decode(vec![value]), Err(malformed.clone()));
    }
}

/// Note text and keys carry the effect text window; a request payload
/// carries the wider payload window; an absent payload stays empty.
#[test]
fn effect_text_and_payload_caps_are_distinct() {
    let at_text = "x".repeat(EFFECT_BYTES);
    let over_text = "x".repeat(EFFECT_BYTES + 1);
    assert!(
        decode(vec![effect_of(
            "TimerEffect",
            "note",
            &[("text", Value::Str(at_text))]
        )])
        .is_ok()
    );
    assert!(
        decode(vec![effect_of(
            "TimerEffect",
            "note",
            &[("text", Value::Str(over_text))]
        )])
        .is_err()
    );
    let at_payload = "y".repeat(crate::hooks::PAYLOAD_BYTES);
    let over_payload = "y".repeat(crate::hooks::PAYLOAD_BYTES + 1);
    let decoded = decode(vec![effect_of(
        "TimerEffect",
        "defer",
        &[
            ("key", Value::Str("tick".to_owned())),
            ("payload", Value::Str(at_payload)),
            ("delay_ms", Value::Int(5)),
        ],
    )])
    .unwrap();
    assert_eq!(
        decoded,
        vec![TimerAction::Defer {
            key: "tick".to_owned(),
            payload: "y".repeat(crate::hooks::PAYLOAD_BYTES),
            delay_ms: 5,
        }]
    );
    assert!(
        decode(vec![effect_of(
            "TimerEffect",
            "defer",
            &[
                ("key", Value::Str("tick".to_owned())),
                ("payload", Value::Str(over_payload)),
                ("delay_ms", Value::Int(5)),
            ],
        )])
        .is_err()
    );
    let decoded = decode(vec![effect_of(
        "TimerEffect",
        "schedule",
        &[("key", Value::Str("tick".to_owned()))],
    )])
    .unwrap();
    assert_eq!(
        decoded,
        vec![TimerAction::Schedule {
            key: "tick".to_owned(),
            payload: String::new(),
        }]
    );
}

/// A missed deadline re-anchors at the pass instant instead of
/// queueing the missed run, so a slow pass never bursts catch-up
/// deliveries.
#[test]
fn a_missed_deadline_reanchors_instead_of_bursting() {
    let mut heap = Heap {
        generation: 1,
        ..Heap::default()
    };
    heap.arm_at(
        EntryKind::Repeat,
        "tick".to_owned(),
        "{}".to_owned(),
        Instant::now(),
        Some(Duration::from_millis(50)),
        0,
    );
    let entry = heap
        .pop_due(Instant::now())
        .expect("the armed entry is due");
    // The pass returns long after the deadline plus the interval: the
    // reschedule re-anchors at the frozen now, one run, no catch-up.
    let now = Instant::now() + Duration::from_millis(500);
    heap.reschedule(&entry, now);
    assert!(
        heap.pop_due(now + Duration::from_millis(49)).is_none(),
        "the missed run stayed missed"
    );
    let fired = heap
        .pop_due(now + Duration::from_millis(50))
        .expect("exactly one run re-anchors");
    assert_eq!(fired.key, "tick");
    assert!(
        heap.pop_due(now + Duration::from_millis(50)).is_none(),
        "no burst of catch-up runs"
    );
}

/// The grant check precedes the host check: a session effect from an
/// ungranted package faults naming the grant even though no session
/// host is attached, and the same effect from a granted package
/// reaches the host check and faults naming the missing host.
#[test]
fn a_session_effect_names_the_grant_before_the_missing_host() {
    let module = "\
fn move_over(payload: Str) -> List<TimerEffect> = [switch(\"\")]
";
    let entry = "\
import \"./modules/review.stav\" as review
timer move { run = review.move_over }
";
    let package = |owner: &str, capabilities: &str| {
        let descriptor =
            format!("descriptor_version = 1\napi = 1\ncapabilities = [{capabilities}]\n");
        let manifest = format!("name = \"{owner}\"\nversion = \"0.1.0\"\n");
        package_files(
            owner,
            &[
                ("kage.plugin.stav", descriptor),
                ("init.stav", entry.to_owned()),
                ("modules/review.stav", module.to_owned()),
                (stav::manifest::FILE_NAME, manifest),
            ],
        )
    };
    let (shared, ungranted_seen) = sink();
    let mut nock = Scheduler::start(vec![package("nock", "")], shared).unwrap();
    let (shared, granted_seen) = sink();
    let mut gock = Scheduler::start(vec![package("gock", "session_write")], shared).unwrap();
    nock.schedule("move", "{}").unwrap();
    gock.schedule("move", "{}").unwrap();
    let pass = Duration::from_millis(200);
    nock.run_until(pass);
    gock.run_until(pass);
    let ungranted = seen(&ungranted_seen);
    assert_eq!(ungranted.errors.len(), 1, "{:?}", ungranted.errors);
    assert!(
        ungranted.errors[0]
            .contains("schedule callback from 'nock' raised: session effect 'switch' needs the session_write capability"),
        "the grant refusal comes first: {}",
        ungranted.errors[0]
    );
    let granted = seen(&granted_seen);
    assert_eq!(granted.errors.len(), 1, "{:?}", granted.errors);
    assert!(
        granted.errors[0]
            .contains("schedule callback from 'gock' raised: no session host is attached"),
        "the host refusal follows the grant check: {}",
        granted.errors[0]
    );
    assert!(ungranted.notes.is_empty() && granted.notes.is_empty());
    assert!(nock.quiescent() && gock.quiescent());
}
