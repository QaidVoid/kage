//! Dormant Stav timers: the typed successor of the Lua `kage.schedule`,
//! `kage.defer` and `kage.timer` machinery ([`crate::schedule`]) and of
//! the Lua owner loop's job alternation ([`crate::host`]).
//!
//! A package declares its timers as `timer <key>` entry blocks; the key
//! is the whole declaration and doubles as the request handle, because
//! handlers return pure data. A timer handler receives the scheduled
//! event's payload JSON and returns `List<TimerEffect>`; the host
//! performs the decoded effects: notes go to the host sink, scheduling
//! requests enter the deadline heap, and cancels remove entries that
//! have not run. Everything else mirrors the Lua ground truth: one
//! deadline heap per generation, a 50 ms repeat floor, a negative
//! deferral that runs at once, an overflow that refuses with
//! "ms is too large", a pass that freezes `now` at its start and runs
//! only the callbacks due then, a raising repeating timer that logs
//! exactly one error and stops, and a package install that cancels
//! every pending timer.
//!
//! The [`Scheduler`] owns the ordering between dispatcher host jobs and
//! timer passes the way the Lua owner loop does: after one queued host
//! job completes, one pass over the callbacks that are due runs before
//! the next queued host job starts, so a callback scheduled from a
//! timer or deferred callback runs after the next queued host job and
//! before the one after it, and a self-rescheduling callback cannot
//! starve queued work. Drivers that need timers submit host jobs through the scheduler; drivers
//! that do not keep calling the dispatcher directly, and nothing in
//! the render or paint path runs a pass.
//!
//! The whole module stays dormant by design: no shipped engine path
//! constructs it yet.

use std::cmp::Reverse;
use std::collections::{BTreeMap, BinaryHeap, VecDeque};
use std::io;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc::{self, Sender};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use kage_core::SessionId;
use kage_core::sync::lock;
use stav::{CancelToken, Value};

use crate::api::{LogLevel, SharedHostLog};
use crate::hooks::{CallOutput, EFFECT_BYTES, Fault, HookMode, PAYLOAD_BYTES};
use crate::stav_sessions::{self, SessionAction, SessionOutcome, SessionPerformer};
use crate::typed_input::InputError;
use crate::typed_input::api::Capability;
use crate::typed_input::extension::Prepared;
use crate::typed_input::extension::dispatch::{Binding, Dispatcher, worker_budget};

/// Shortest interval a repeating timer accepts, in milliseconds. A
/// request below the floor is raised to the floor, like the Lua
/// `MIN_INTERVAL_MS` clamp.
pub const MIN_INTERVAL_MS: u64 = 50;

/// How long one host-job delivery may hold the scheduler, matching the
/// engine's scoped command window.
const JOB_WAIT: Duration = Duration::from_secs(20);

/// The grain at which the delay wait polls its cancel token, so a
/// cancellation ends the delay at once like the dropped coroutine
/// await point does on the Lua side.
const DELAY_POLL: Duration = Duration::from_millis(2);

/// One decoded timer effect. The host validates and performs these; no
/// other shape crosses the boundary.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum TimerAction {
    /// A note the host may log.
    Note(String),
    /// Run the timers entry `key` once at delay zero, with no handle.
    Schedule {
        /// The timers entry the request targets.
        key: String,
        /// The payload JSON the handler receives.
        payload: String,
    },
    /// Run the timers entry `key` once after `delay_ms`; a negative
    /// delay runs at once.
    Defer {
        /// The timers entry the request targets.
        key: String,
        /// The payload JSON the handler receives.
        payload: String,
        /// The requested delay in milliseconds.
        delay_ms: i64,
    },
    /// Run the timers entry `key` every `every_ms`; a value below the
    /// floor is raised to the floor.
    Repeat {
        /// The timers entry the request targets.
        key: String,
        /// The payload JSON the handler receives.
        payload: String,
        /// The requested interval in milliseconds.
        every_ms: i64,
    },
    /// Cancel the pending delivery or stop the repeating timer under
    /// `key` of the same handler; stale keys are a no-op.
    Cancel {
        /// The timers entry the request cancels.
        key: String,
    },
    /// One session effect the host performs after grant and host
    /// checks: a write goes to the session host, a read schedules its
    /// result JSON under the action's key at delay zero.
    Session(crate::stav_sessions::SessionAction),
    /// One event the handler emitted; the host dispatches it after
    /// the pass, through the emit delivery it holds.
    Emit(crate::emit::EmitAction),
}

/// Decode one timer handler output. A malformed answer is a fault the
/// host refuses, like a hook output outside the effect shape.
pub(crate) fn decode_timer_output(value: &Value) -> Result<Vec<TimerAction>, Fault> {
    let malformed = || Fault::Raised("timer output".to_owned());
    let mut out = Vec::new();
    let Value::List(values) = value else {
        return Err(malformed());
    };
    for value in values {
        let Value::Variant {
            ty,
            name,
            fields: Some(fields),
        } = value
        else {
            return Err(malformed());
        };
        if ty.as_str() != "TimerEffect" {
            return Err(malformed());
        }
        let action = match name.as_str() {
            "note" => TimerAction::Note(text_field(fields, "text", EFFECT_BYTES)?),
            "schedule" => TimerAction::Schedule {
                key: text_field(fields, "key", EFFECT_BYTES)?,
                payload: optional_text_field(fields, "payload", PAYLOAD_BYTES)?,
            },
            "defer" => TimerAction::Defer {
                key: text_field(fields, "key", EFFECT_BYTES)?,
                payload: optional_text_field(fields, "payload", PAYLOAD_BYTES)?,
                delay_ms: int_field(fields, "delay_ms")?,
            },
            "repeat" => TimerAction::Repeat {
                key: text_field(fields, "key", EFFECT_BYTES)?,
                payload: optional_text_field(fields, "payload", PAYLOAD_BYTES)?,
                every_ms: int_field(fields, "every_ms")?,
            },
            "cancel" => TimerAction::Cancel {
                key: text_field(fields, "key", EFFECT_BYTES)?,
            },
            _ => {
                match crate::stav_sessions::decode_effect_variant(
                    ty.as_str(),
                    name.as_str(),
                    fields,
                )? {
                    Some(crate::stav_sessions::EffectAction::Session(action)) => {
                        TimerAction::Session(action)
                    }
                    Some(crate::stav_sessions::EffectAction::Emit(action)) => {
                        TimerAction::Emit(action)
                    }
                    None => return Err(malformed()),
                }
            }
        };
        out.push(action);
    }
    Ok(out)
}

/// The shared "timer output" fault for any malformed handler response.
fn malformed() -> Fault {
    Fault::Raised("timer output".to_owned())
}

/// Read one positional text field under `cap`: note text and keys
/// carry the effect text window, a request payload the wider payload
/// window. Every field stays control-free.
fn text_field(fields: &[(String, Value)], name: &str, cap: usize) -> Result<String, Fault> {
    let Some((_, value)) = fields.iter().find(|(key, _)| key == name) else {
        return Err(malformed());
    };
    text_value(value, cap)
}

/// Read one optional text field: an absent field is an empty one, a
/// present one must still fit the cap (the payload of a request).
fn optional_text_field(
    fields: &[(String, Value)],
    name: &str,
    cap: usize,
) -> Result<String, Fault> {
    match fields.iter().find(|(key, _)| key == name) {
        None => Ok(String::new()),
        Some((_, value)) => text_value(value, cap),
    }
}

/// Validate one text value under `cap`. Every field stays control-free.
fn text_value(value: &Value, cap: usize) -> Result<String, Fault> {
    let Value::Str(text) = value else {
        return Err(malformed());
    };
    if text.len() > cap
        || text.contains(|c: char| c.is_control() || matches!(c, '\u{2028}' | '\u{2029}'))
    {
        return Err(malformed());
    }
    Ok(text.clone())
}

/// Read one positional integer field.
fn int_field(fields: &[(String, Value)], name: &str) -> Result<i64, Fault> {
    let Some((_, value)) = fields.iter().find(|(key, _)| key == name) else {
        return Err(malformed());
    };
    let Value::Int(ms) = value else {
        return Err(malformed());
    };
    Ok(*ms)
}

/// What kind of request armed an entry; used for fault log wording.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum EntryKind {
    Schedule,
    Defer,
    Repeat,
}

impl EntryKind {
    fn as_str(self) -> &'static str {
        match self {
            EntryKind::Schedule => "schedule",
            EntryKind::Defer => "defer",
            EntryKind::Repeat => "timer",
        }
    }
}

/// One pending timer entry in the deadline heap. Entries are scoped by
/// the declaring package index and the entry key, so two packages
/// declaring the same key never collide.
#[derive(Clone, Debug)]
struct TimerEntry {
    id: u64,
    deadline: Instant,
    every: Option<Duration>,
    kind: EntryKind,
    key: String,
    payload: String,
    generation: u64,
    package: usize,
}

/// The deadline heap behind one scheduler generation, mirroring
/// [`crate::schedule::Scheduler`]: one heap, live entries keyed by id,
/// a frozen-`now` pass and a generation swap that cancels everything
/// pending. A later request under the same key replaces the earlier one.
#[derive(Default)]
struct Heap {
    next_id: u64,
    queue: BinaryHeap<Reverse<(Instant, u64)>>,
    live: BTreeMap<u64, TimerEntry>,
    generation: u64,
}

impl Heap {
    /// Arm one request under `(package, key)`. The later request under
    /// a key replaces the earlier pending one, whatever the kinds.
    fn arm_at(
        &mut self,
        kind: EntryKind,
        key: String,
        payload: String,
        deadline: Instant,
        every: Option<Duration>,
        package: usize,
    ) {
        self.cancel(package, &key);
        let id = self.next_id;
        self.next_id += 1;
        let entry = TimerEntry {
            id,
            deadline,
            every,
            kind,
            key,
            payload,
            generation: self.generation,
            package,
        };
        self.queue.push(Reverse((entry.deadline, id)));
        self.live.insert(id, entry);
    }

    /// Cancel the live entry under `package` and `key`; stale keys are
    /// a no-op, like `kage.timer.cancel` on the Lua side. A handler
    /// reaches only its own package's entries, so cross-package keys
    /// never interfere.
    fn cancel(&mut self, package: usize, key: &str) -> bool {
        let Some(id) = self
            .live
            .values()
            .find(|entry| entry.package == package && entry.key == key)
            .map(|entry| entry.id)
        else {
            return false;
        };
        self.live.remove(&id).is_some()
    }

    /// Drop every entry armed before the current generation, as a
    /// package install does on reload.
    fn retire_before(&mut self, generation: u64) {
        let stale: Vec<u64> = self
            .live
            .values()
            .filter(|entry| entry.generation < generation)
            .map(|entry| entry.id)
            .collect();
        for id in stale {
            self.live.remove(&id);
        }
    }

    /// Time until the next live entry is due; stale ids are skipped.
    fn next_wait(&self) -> Option<Duration> {
        let now = Instant::now();
        self.queue
            .iter()
            .filter(|Reverse((_, id))| self.live.contains_key(id))
            .map(|Reverse((deadline, _))| {
                deadline
                    .checked_duration_since(now)
                    .unwrap_or(Duration::ZERO)
            })
            .min()
    }

    /// Pop the next entry whose deadline has passed, comparing against
    /// the caller's frozen instant only. A repeating entry stays in the
    /// live set across its handler call, exactly like the Lua pop: a
    /// handler's `cancel` of its own key must be able to reach its own
    /// entry, and a same-key re-arm must replace it before the pass
    /// reschedules.
    fn pop_due(&mut self, now: Instant) -> Option<TimerEntry> {
        while let Some(Reverse((deadline, _))) = self.queue.peek() {
            if *deadline > now {
                break;
            }
            let Reverse((_, id)) = self.queue.pop().expect("peeked");
            if let Some(entry) = self.live.get(&id) {
                if entry.every.is_some() {
                    return Some(entry.clone());
                }
                return self.live.remove(&id);
            }
        }
        None
    }

    /// Re-arm one repeating entry under its own id, the way the Lua
    /// reschedule keeps the timer's handle stable. The caller checks
    /// that the id is still live, so a handler that cancelled or
    /// re-armed the key during its call stops the repetition. A missed
    /// deadline re-anchors at the frozen pass instant, so a missed run
    /// never bursts into catch-up runs.
    fn reschedule(&mut self, entry: &TimerEntry, now: Instant) {
        let every = entry.every.expect("reschedule of one-shot");
        let deadline = entry
            .deadline
            .checked_add(every)
            .filter(|next| *next > now)
            .unwrap_or_else(|| now + every);
        let mut next = entry.clone();
        next.deadline = deadline;
        next.generation = self.generation;
        self.queue.push(Reverse((deadline, next.id)));
        self.live.insert(next.id, next);
    }

    fn is_empty(&self) -> bool {
        self.live.is_empty()
    }
}

/// One queued host job: a qualified command id with its input and the
/// trace label the fixtures pin.
struct Job {
    id: String,
    input: String,
    label: String,
}

/// Shared trace of host-visible order: job labels and timer notes, in
/// the order the scheduler performed them.
type SharedTrace = Arc<Mutex<Vec<String>>>;

/// Record one label on the trace, recovering from poison like every
/// workspace lock.
fn record(trace: &SharedTrace, label: String) {
    lock(trace).push(label);
}

/// The dormant Stav timer scheduler. It owns a [`Dispatcher`], the
/// deadline heap and one evaluation worker, and reproduces the Lua
/// owner loop: queued host jobs run before due timer passes, one pass
/// runs after each job, and the pass freezes `now` at its start.
pub struct Scheduler {
    host: Dispatcher,
    packages: Arc<[Prepared]>,
    binding: Binding,
    heap: Heap,
    jobs: VecDeque<Job>,
    worker: Worker,
    sink: SharedHostLog,
    trace: SharedTrace,
    evaluations: Arc<AtomicU64>,
    performer: Option<Box<dyn SessionPerformer + Send>>,
    emit: Option<Box<dyn crate::emit::EmitPerformer + Send>>,
}

impl Scheduler {
    /// Start a scheduler over `packages`: the dispatcher starts, the
    /// packages install as generation one, and one session binding is
    /// opened for the queued host jobs.
    ///
    /// # Errors
    ///
    /// Returns thread creation and install refusals unchanged.
    pub fn start(packages: Vec<Prepared>, sink: SharedHostLog) -> io::Result<Self> {
        let mut host = Dispatcher::start()?;
        let packages: Arc<[Prepared]> = packages.into();
        host.install_shared(Arc::clone(&packages))
            .map_err(|error| io::Error::other(error.code()))?;
        let binding = host
            .bind(SessionId::new())
            .map_err(|error| io::Error::other(error.code()))?;
        Ok(Self {
            host,
            packages,
            binding,
            heap: Heap {
                generation: 1,
                ..Heap::default()
            },
            jobs: VecDeque::new(),
            worker: Worker::start()?,
            sink,
            trace: Arc::new(Mutex::new(Vec::new())),
            evaluations: Arc::new(AtomicU64::new(0)),
            performer: None,
            emit: None,
        })
    }

    /// Attach the session host the scheduler performs session effects
    /// through. Without one, a session effect faults naming the
    /// missing host, after the grant check.
    pub fn attach_session_host(&mut self, performer: Box<dyn SessionPerformer + Send>) {
        self.performer = Some(performer);
    }

    /// Attach the emit delivery the scheduler performs emitted events
    /// through. Without one, an emit effect faults naming the missing
    /// delivery, so a handler cannot silently drop an emission.
    pub fn attach_emit_performer(&mut self, performer: Box<dyn crate::emit::EmitPerformer + Send>) {
        self.emit = Some(performer);
    }

    /// Install a new package generation. Every pending timer of the
    /// retired generation is cancelled, like a reload.
    ///
    /// # Errors
    ///
    /// Returns the install refusal unchanged.
    pub fn install(&mut self, packages: Vec<Prepared>) -> Result<(), InputError> {
        let packages: Arc<[Prepared]> = packages.into();
        self.host.install_shared(Arc::clone(&packages))?;
        self.packages = packages;
        self.heap.generation += 1;
        self.heap.retire_before(self.heap.generation);
        // A retired generation cannot leak nesting depth into the new
        // one: the delivery counter starts over.
        if let Some(emit) = self.emit.as_mut() {
            emit.reset();
        }
        // Rebind so the retired generation drops instead of pinning the
        // heap's cancels at the next install.
        self.binding = self.host.bind(self.binding.session())?;
        Ok(())
    }

    /// Queue one host job: the qualified command `id` runs with `input`
    /// through the dispatcher and `label` lands on the trace when the
    /// job completes.
    pub fn queue_job(&mut self, id: &str, input: &str, label: &str) {
        self.jobs.push_back(Job {
            id: id.to_owned(),
            input: input.to_owned(),
            label: label.to_owned(),
        });
    }

    /// Schedule the timers entry `key` once at delay zero, with no
    /// handle, like `kage.schedule`.
    ///
    /// # Errors
    ///
    /// Refuses a key no installed package declares.
    pub fn schedule(&mut self, key: &str, payload: &str) -> Result<(), Fault> {
        self.arm(EntryKind::Schedule, key, payload, Duration::ZERO, None)
    }

    /// Defer the timers entry `key` by `delay_ms`; a negative delay
    /// runs at once.
    ///
    /// # Errors
    ///
    /// Refuses an unknown key or an overflowing delay.
    pub fn defer(&mut self, key: &str, payload: &str, delay_ms: i64) -> Result<(), Fault> {
        let delay = checked_delay(delay_ms);
        let deadline = checked_deadline(delay, EntryKind::Defer)?;
        self.arm_at(EntryKind::Defer, key, payload, deadline, None)
    }

    /// Repeat the timers entry `key` every `every_ms`; a value below
    /// the floor is raised to the floor.
    ///
    /// # Errors
    ///
    /// Refuses an unknown key or an overflowing interval.
    pub fn repeat(&mut self, key: &str, payload: &str, every_ms: i64) -> Result<(), Fault> {
        let every = checked_interval(every_ms);
        let deadline = checked_deadline(every, EntryKind::Repeat)?;
        self.arm_at(EntryKind::Repeat, key, payload, deadline, Some(every))
    }

    /// Cancel the pending delivery or stop the repeating timer under
    /// `key` of the package the key resolves to. Stale keys are a
    /// no-op.
    pub fn cancel(&mut self, key: &str) {
        if let Some(package) = self
            .packages
            .iter()
            .position(|package| package.registration().timers.contains_key(key))
        {
            self.heap.cancel(package, key);
        }
    }

    fn arm(
        &mut self,
        kind: EntryKind,
        key: &str,
        payload: &str,
        delay: Duration,
        every: Option<Duration>,
    ) -> Result<(), Fault> {
        let deadline = checked_deadline(delay, kind)?;
        self.arm_at(kind, key, payload, deadline, every)
    }

    fn arm_at(
        &mut self,
        kind: EntryKind,
        key: &str,
        payload: &str,
        deadline: Instant,
        every: Option<Duration>,
    ) -> Result<(), Fault> {
        let package = self
            .packages
            .iter()
            .position(|package| package.registration().timers.contains_key(key))
            .ok_or_else(|| Fault::Raised(format!("{}: no timer named '{key}'", kind.as_str())))?;
        self.heap.arm_at(
            kind,
            key.to_owned(),
            payload.to_owned(),
            deadline,
            every,
            package,
        );
        Ok(())
    }

    /// Run one owner-loop turn: a queued host job first, then one pass
    /// over the callbacks due at the end of the turn. Returns false
    /// once nothing is queued and nothing is armed.
    pub fn run_turn(&mut self) -> bool {
        self.run_turn_within(None)
    }

    /// Run one owner-loop turn, sleeping at most `cap` while waiting
    /// for the next due entry, so a budget in force bounds the turn.
    fn run_turn_within(&mut self, cap: Option<Duration>) -> bool {
        if self.jobs.is_empty() {
            match self.heap.next_wait() {
                None => return false,
                Some(wait) if wait > Duration::ZERO => {
                    thread::sleep(cap.map_or(wait, |cap| cap.min(wait)));
                }
                _ => {}
            }
        }
        if let Some(job) = self.jobs.pop_front() {
            self.run_job(job);
        }
        if self.heap.next_wait() == Some(Duration::ZERO) {
            self.run_pass();
        }
        true
    }

    /// Run turns until nothing is queued or armed, or `budget` has
    /// passed. Self-rescheduling timers keep the loop going until they
    /// are cancelled; each turn sleeps at most the remaining budget, so
    /// the wait never overshoots it.
    pub fn run_until(&mut self, budget: Duration) {
        let start = Instant::now();
        while start.elapsed() < budget {
            let remaining = budget.saturating_sub(start.elapsed());
            if !self.run_turn_within(Some(remaining)) {
                break;
            }
        }
    }

    /// Time until the next live entry is due, zero when one is due
    /// now, or `None` when nothing is armed. Choreography drivers poll
    /// this instead of guessing deadlines.
    #[must_use]
    pub fn next_wait(&self) -> Option<Duration> {
        self.heap.next_wait()
    }

    /// Deliver one queued host job. A stuck or stale delivery may hold
    /// the dispatcher's pending slot: the job stops its outstanding
    /// call, drains replies until the slot frees, and offers once more
    /// before it reports the refusal by name. Nothing here drops a job
    /// silently.
    fn run_job(&mut self, job: Job) {
        let trace = Arc::clone(&self.trace);
        let sink = Arc::clone(&self.sink);
        for attempt in 0..2 {
            let request = match self.host.user_command(&self.binding, &job.id, &job.input) {
                Ok(request) => request,
                Err(error) => {
                    // The session may hold a cancelled delivery's slot;
                    // drain its reply once and offer again.
                    if attempt == 0 && self.free_slot(None) {
                        continue;
                    }
                    lock(&self.sink).log(
                        LogLevel::Error,
                        &format!("command '{}' was not delivered: {error}", job.id),
                    );
                    break;
                }
            };
            let mut retry = false;
            let mut stuck = false;
            let mut session_batch: Vec<crate::stav_sessions::OwnedSessionAction> = Vec::new();
            loop {
                let delivery = self.host.deliver(&request, |_session, proposals| {
                    for proposal in proposals {
                        if !proposal.text.is_empty() {
                            record(&trace, proposal.text.clone());
                            lock(&sink).notify(&proposal.text);
                        }
                        session_batch.extend(proposal.session.iter().map(|action| {
                            crate::stav_sessions::OwnedSessionAction {
                                owner: proposal.owner.clone(),
                                action: action.clone(),
                            }
                        }));
                    }
                });
                match delivery {
                    Err(error) if error.code() == "dispatch-pending" => {}
                    Err(error) => {
                        lock(&sink).log(
                            LogLevel::Error,
                            &format!("command '{}' failed to deliver: {error}", job.id),
                        );
                        break;
                    }
                    Ok(()) => break,
                }
                match self.host.wait(JOB_WAIT) {
                    Ok(completion) if completion.request.same(&request) => {
                        if let Err(error) = completion.result {
                            lock(&self.sink).log(
                                LogLevel::Error,
                                &format!("command '{}' failed: {error}", job.id),
                            );
                            break;
                        }
                        // The batch is validated and ready; the next
                        // deliver consumes it and frees the slot.
                    }
                    // A timeout or a reply for an older request leaves
                    // the outstanding call holding the pending slot.
                    // Stop the call and drain until the slot frees, so
                    // later jobs cannot die silently on dispatch-busy.
                    _ => {
                        retry = self.free_slot(Some(&request));
                        stuck = true;
                        break;
                    }
                }
            }
            if stuck {
                if retry && attempt == 0 {
                    continue;
                }
                lock(&sink).log(
                    LogLevel::Error,
                    &format!(
                        "command '{}' was not delivered: the delivery slot stayed busy",
                        job.id
                    ),
                );
                return;
            }
            if !session_batch.is_empty() {
                self.perform_job_sessions(session_batch);
            }
            if !job.label.is_empty() {
                record(&self.trace, job.label);
            }
            return;
        }
    }

    /// Perform the session effects one delivered command proposed,
    /// each under its proposing package's grants. A refusal or fault
    /// is logged once and the remaining effects still run, the way a
    /// Lua session write that raises leaves the later ones queued.
    fn perform_job_sessions(&mut self, batch: Vec<crate::stav_sessions::OwnedSessionAction>) {
        for owned in batch {
            let crate::stav_sessions::OwnedSessionAction { owner, action } = owned;
            let Some(package) = self
                .packages
                .iter()
                .position(|package| package.registration().owner == owner)
            else {
                continue;
            };
            let kind = action.kind();
            let outcome = self
                .run_session_action(&owner, package, &action)
                .and_then(|scheduled| {
                    scheduled.map_or(Ok(()), |(key, json)| {
                        self.heap.arm_at(
                            EntryKind::Schedule,
                            key,
                            json,
                            Instant::now(),
                            None,
                            package,
                        );
                        Ok(())
                    })
                });
            if let Err(reason) = outcome {
                lock(&self.sink).log(
                    LogLevel::Error,
                    &format!("{kind} command from '{owner}': {reason}"),
                );
            }
        }
    }

    /// Grant-check one session effect for `package`, then perform it
    /// through the attached session host or, for a read, produce the
    /// result JSON with the timers key it schedules under. Every
    /// refusal names its rule, in the Lua wording where one exists.
    fn run_session_action(
        &mut self,
        owner: &str,
        package: usize,
        action: &SessionAction,
    ) -> Result<Option<(String, String)>, String> {
        let granted = self.packages[package]
            .registration()
            .capabilities
            .contains(&Capability::SessionWrite);
        if stav_sessions::requires_session_write(action) && !granted {
            return Err(stav_sessions::session_write_refusal(action));
        }
        if let Some(key) = read_key(action)
            && !self.packages[package]
                .registration()
                .timers
                .contains_key(key)
        {
            return Err(format!("{}: no timer named '{key}'", action.kind()));
        }
        let Some(performer) = self.performer.as_mut() else {
            return Err("no session host is attached".to_owned());
        };
        let session = self.binding.session();
        match action {
            action @ (SessionAction::ReadSessions { .. }
            | SessionAction::ReadEntries { .. }
            | SessionAction::ReadUsage { .. }) => {
                let json = performer.read(Some(session), owner, action)?;
                if json.len() > PAYLOAD_BYTES {
                    return Err(format!(
                        "{}: the result is over the {PAYLOAD_BYTES}-byte payload cap",
                        action.kind()
                    ));
                }
                Ok(Some((
                    read_key(action).expect("checked above").to_owned(),
                    json,
                )))
            }
            _ => match performer.perform(Some(session), owner, action) {
                SessionOutcome::Ok => Ok(None),
                SessionOutcome::Refused(reason) | SessionOutcome::Fault(reason) => Err(reason),
            },
        }
    }

    /// Stop one stuck delivery on request and drain replies until its
    /// slot frees, or, with no request named, drain one reply so a
    /// stale completion cannot keep the session busy. The dispatcher's
    /// reply channel holds at most eight completions, so draining that
    /// many always clears it. False when no reply came.
    fn free_slot(
        &mut self,
        request: Option<&crate::typed_input::extension::dispatch::Request>,
    ) -> bool {
        if let Some(request) = request {
            self.host.cancel(request);
        }
        for _ in 0..8 {
            let completion = self.host.wait(JOB_WAIT);
            match completion {
                Ok(completion) => {
                    if request.is_none_or(|r| completion.request.same(r)) {
                        return true;
                    }
                }
                Err(_) => return false,
            }
        }
        false
    }

    /// One pass: freeze `now` at the start, then run exactly the
    /// callbacks whose deadline has passed, no matter what gets
    /// requested while the pass runs.
    fn run_pass(&mut self) {
        let now = Instant::now();
        while let Some(entry) = self.heap.pop_due(now) {
            let handler = self.packages[entry.package]
                .registration()
                .timers
                .get(&entry.key)
                .cloned();
            let Some(handler) = handler else {
                self.fail_entry(
                    &entry,
                    &Fault::Raised("the handler is no longer declared".to_owned()),
                );
                continue;
            };
            let packages = Arc::clone(&self.packages);
            let package = entry.package;
            let payload = entry.payload.clone();
            let deadline = Instant::now() + worker_budget();
            let cancel = CancelToken::new();
            let result = self.worker.evaluate(move || {
                packages[package].call_timers(&handler, &payload, deadline, &cancel)
            });
            self.evaluations.fetch_add(1, Ordering::Relaxed);
            let actions = match result {
                Ok(actions) => actions,
                Err(fault) => {
                    self.fail_entry(&entry, &fault);
                    continue;
                }
            };
            let mut refused = None;
            for action in actions {
                match self.perform(action, &entry) {
                    Ok(()) => {}
                    Err(fault) => {
                        refused = Some(fault);
                        break;
                    }
                }
            }
            if let Some(fault) = refused {
                self.fail_entry(&entry, &fault);
                continue;
            }
            // A repeating entry stayed live across its handler call, so
            // a handler that cancelled its own key or re-armed it under
            // the same key removed or replaced this entry: only a still
            // live id reschedules.
            if entry.every.is_some() && self.heap.live.contains_key(&entry.id) {
                self.heap.reschedule(&entry, now);
            }
        }
    }

    /// Perform one decoded effect. A refused request cancels the
    /// raising entry and is logged once, like a raise inside a Lua
    /// callback body.
    fn perform(&mut self, action: TimerAction, entry: &TimerEntry) -> Result<(), Fault> {
        match action {
            TimerAction::Note(text) => {
                record(&self.trace, text.clone());
                lock(&self.sink).notify(&text);
                Ok(())
            }
            TimerAction::Cancel { key } => {
                // A handler reaches only its own package's pending
                // entries; another package's same key is untouched.
                self.heap.cancel(entry.package, &key);
                Ok(())
            }
            TimerAction::Schedule { key, payload } => self.arm_for(
                entry,
                EntryKind::Schedule,
                &key,
                &payload,
                Duration::ZERO,
                None,
            ),
            TimerAction::Defer {
                key,
                payload,
                delay_ms,
            } => {
                let delay = checked_delay(delay_ms);
                self.arm_for(entry, EntryKind::Defer, &key, &payload, delay, None)
            }
            TimerAction::Repeat {
                key,
                payload,
                every_ms,
            } => {
                let every = checked_interval(every_ms);
                self.arm_for(entry, EntryKind::Repeat, &key, &payload, every, Some(every))
            }
            TimerAction::Session(action) => self.perform_session(&action, entry),
            TimerAction::Emit(action) => self.perform_emit(&action, entry),
        }
    }

    /// Perform one emit proposed by the callback of `entry`. A
    /// refusal faults the entry, like a raise inside the callback
    /// body.
    fn perform_emit(
        &mut self,
        action: &crate::emit::EmitAction,
        entry: &TimerEntry,
    ) -> Result<(), Fault> {
        let Some(performer) = self.emit.as_mut() else {
            return Err(Fault::Raised("no emit delivery is attached".to_owned()));
        };
        let owner = self.packages[entry.package].registration().owner.clone();
        match performer.emit(&owner, action) {
            Ok(()) => Ok(()),
            Err(reason) => Err(Fault::Raised(reason)),
        }
    }

    /// Perform one session effect proposed by the callback of `entry`:
    /// grant check, then host, then, for a read, the zero-delay
    /// schedule of the result JSON under the action's own key. A
    /// refusal faults the entry, like a raise inside the callback
    /// body.
    fn perform_session(&mut self, action: &SessionAction, entry: &TimerEntry) -> Result<(), Fault> {
        let owner = self.packages[entry.package].registration().owner.clone();
        match self.run_session_action(&owner, entry.package, action) {
            Ok(None) => Ok(()),
            Ok(Some((key, json))) => self.arm_for(
                entry,
                EntryKind::Schedule,
                &key,
                &json,
                Duration::ZERO,
                None,
            ),
            Err(reason) => Err(Fault::Raised(reason)),
        }
    }

    /// Arm one request from inside a callback. The deadline is the
    /// request time, never the frozen pass time, so a callback
    /// scheduled from a timer waits for the next queued host job. The
    /// key resolves within the handler's own package: an effect naming
    /// a key no entry of that package declares faults the call.
    fn arm_for(
        &mut self,
        entry: &TimerEntry,
        kind: EntryKind,
        key: &str,
        payload: &str,
        delay: Duration,
        every: Option<Duration>,
    ) -> Result<(), Fault> {
        let deadline = checked_deadline(delay, kind)?;
        if !self.packages[entry.package]
            .registration()
            .timers
            .contains_key(key)
        {
            return Err(Fault::Raised(format!(
                "{}: no timer named '{key}'",
                kind.as_str()
            )));
        }
        self.heap.arm_at(
            kind,
            key.to_owned(),
            payload.to_owned(),
            deadline,
            every,
            entry.package,
        );
        Ok(())
    }

    /// Stop a raising entry and log exactly one error, naming the
    /// declaring package the way the Lua origin wording does; a
    /// repeating timer says "and was stopped". A raised fault is
    /// reported by its payload, so the line never doubles "raised".
    fn fail_entry(&mut self, entry: &TimerEntry, fault: &Fault) {
        let stopped = entry.every.is_some();
        self.heap.live.remove(&entry.id);
        let reason = match fault {
            Fault::Raised(reason) => reason.clone(),
            _ => fault.to_string(),
        };
        let owner = self.packages[entry.package].registration().owner.as_str();
        let message = format!(
            "{} callback from '{owner}' raised{}: {reason}",
            entry.kind.as_str(),
            if stopped { " and was stopped" } else { "" },
        );
        lock(&self.sink).log(LogLevel::Error, &message);
    }

    /// The recorded order of host-visible events: job labels and timer
    /// notes, in the order the scheduler performed them.
    #[must_use]
    pub fn traces(&self) -> Vec<String> {
        lock(&self.trace).clone()
    }

    /// How many timer handler evaluations ran, for budget assertions.
    #[must_use]
    pub fn timer_evaluations(&self) -> u64 {
        self.evaluations.load(Ordering::Relaxed)
    }

    /// True when no host job is queued and no timer is pending.
    #[must_use]
    pub fn quiescent(&self) -> bool {
        self.jobs.is_empty() && self.heap.is_empty()
    }

    /// Drive one handler call in delay steps: each invocation either
    /// requests a delay, which the host performs off the worker, or
    /// returns notes, which end the run. Every step's notes go to the
    /// sink and the trace before the host waits, so they survive a
    /// cancellation or a fault during the wait. Cancellation ends the
    /// run at once and no further invocation happens.
    ///
    /// # Errors
    ///
    /// Returns the first fault the steps produced.
    pub fn drive_delay(
        &self,
        package: usize,
        address: &str,
        payload: &str,
        cancel: &CancelToken,
    ) -> Result<Vec<String>, Fault> {
        let mut notes = Vec::new();
        loop {
            if cancel.is_cancelled() {
                return Err(Fault::Raised("delay: cancelled".to_owned()));
            }
            let packages = Arc::clone(&self.packages);
            let address = address.to_owned();
            let payload = payload.to_owned();
            let token = cancel.clone();
            let step = self.worker.evaluate(move || {
                packages[package].call_hook(
                    &address,
                    HookMode::Delay,
                    &payload,
                    Instant::now() + worker_budget(),
                    &token,
                )
            });
            self.evaluations.fetch_add(1, Ordering::Relaxed);
            match step {
                Ok(CallOutput::Delay(duration, step_notes)) => {
                    self.emit_notes(&step_notes);
                    notes.extend(step_notes);
                    wait_delay(duration, cancel)?;
                }
                Ok(CallOutput::Observe {
                    notes: step_notes,
                    session,
                    emits,
                }) => {
                    if !session.is_empty() || !emits.is_empty() {
                        return Err(Fault::Raised(
                            "delay: a delay step carries notes only".to_owned(),
                        ));
                    }
                    self.emit_notes(&step_notes);
                    notes.extend(step_notes);
                    return Ok(notes);
                }
                Ok(_) => return Err(Fault::Raised("delay: unsupported output".to_owned())),
                Err(fault) => return Err(fault),
            }
        }
    }

    /// Notify one batch of step notes to the sink and record them on
    /// the trace, in order, at the moment the step returned them.
    fn emit_notes(&self, notes: &[String]) {
        for note in notes {
            record(&self.trace, note.clone());
            lock(&self.sink).notify(note);
        }
    }
}

/// The timers key one read action delivers to, or `None` for a write.
fn read_key(action: &SessionAction) -> Option<&str> {
    match action {
        SessionAction::ReadSessions { key }
        | SessionAction::ReadEntries { key }
        | SessionAction::ReadUsage { key } => Some(key),
        _ => None,
    }
}

/// Wait out one delay step, polling the cancel token at a fine grain
/// so cancellation ends the wait at once.
fn wait_delay(duration: Duration, cancel: &CancelToken) -> Result<(), Fault> {
    let start = Instant::now();
    loop {
        if cancel.is_cancelled() {
            return Err(Fault::Raised("delay: cancelled".to_owned()));
        }
        let Some(left) = duration.checked_sub(start.elapsed()) else {
            return Ok(());
        };
        thread::sleep(left.min(DELAY_POLL));
    }
}

/// Clamp one deferral: a negative delay runs at once, like `kage.defer`
/// on the Lua side. Every `i64` fits the duration, so an oversized
/// request refuses later, at the deadline.
fn checked_delay(ms: i64) -> Duration {
    Duration::from_millis(u64::try_from(ms).unwrap_or(0))
}

/// One deadline for a request: an overflowing delay refuses with the
/// requesting kind's wording, like `kage.defer` and `kage.timer` on the
/// Lua side.
fn checked_deadline(delay: Duration, kind: EntryKind) -> Result<Instant, Fault> {
    Instant::now()
        .checked_add(delay)
        .ok_or_else(|| Fault::Raised(format!("{}: ms is too large", kind.as_str())))
}

/// Clamp one interval below the floor up to it and negatives to the
/// floor, like `kage.timer` on the Lua side. An oversized request
/// refuses at the deadline with the timer wording.
fn checked_interval(ms: i64) -> Duration {
    Duration::from_millis(u64::try_from(ms).unwrap_or(0).max(MIN_INTERVAL_MS))
}

/// One evaluation worker, the projections pattern: a dedicated thread
/// that runs closures off the caller, catches panics and stays free
/// while the host performs a delay. Dropping the worker closes the
/// channel and joins the thread.
struct Worker {
    tx: Option<Sender<Box<dyn FnOnce() + Send>>>,
    thread: Option<thread::JoinHandle<()>>,
}

impl Worker {
    fn start() -> io::Result<Self> {
        let (tx, rx) = mpsc::channel::<Box<dyn FnOnce() + Send>>();
        let thread = thread::Builder::new()
            .name("stav-timer".to_owned())
            .spawn(move || {
                for job in rx {
                    let _ = catch_unwind(AssertUnwindSafe(job));
                }
            })?;
        Ok(Self {
            tx: Some(tx),
            thread: Some(thread),
        })
    }

    /// Run one closure on the worker and wait for its answer. A panic
    /// becomes a fault, like the projections worker.
    ///
    /// # Errors
    ///
    /// Returns the fault the closure produced, or a raised fault when
    /// the worker is gone.
    fn evaluate<T, F>(&self, job: F) -> Result<T, Fault>
    where
        T: Send + 'static,
        F: FnOnce() -> Result<T, Fault> + Send + 'static,
    {
        let (tx, rx) = mpsc::channel();
        let job = move || {
            let result = catch_unwind(AssertUnwindSafe(job));
            let answer = match result {
                Ok(answer) => answer,
                Err(_) => Err(Fault::Raised("timer evaluation panicked".to_owned())),
            };
            let _ = tx.send(answer);
        };
        let sent = self
            .tx
            .as_ref()
            .is_some_and(|tx| tx.send(Box::new(job)).is_ok());
        if !sent {
            return Err(Fault::Raised("timer worker stopped".to_owned()));
        }
        match rx.recv() {
            Ok(Ok(answer)) => Ok(answer),
            Ok(Err(fault)) => Err(fault),
            Err(_) => Err(Fault::Raised("timer worker dropped the answer".to_owned())),
        }
    }
}

impl Drop for Worker {
    fn drop(&mut self) {
        // Close the channel first: the worker drains its queue and
        // exits, and the join cannot wedge on a live sender.
        self.tx = None;
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

#[cfg(test)]
mod tests;
