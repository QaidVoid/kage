//! Runs the packages of one project.
//!
//! [`PackageHost::load`] checks each package against its grants and
//! merges what it declares. Afterwards three things call handlers:
//!
//! - Notifications go to the host's own thread, so a slow handler never
//!   holds up a model turn. Timers run on the same thread.
//! - Transforms, predicates and vetoes run on the caller's thread,
//!   because the engine waits for what they return.
//! - Commands run on the thread that serves the client's request.
//!
//! Handlers are pure. The host performs the [`Effect`]s they return,
//! under the grants of the package that returned them.

use std::collections::{BTreeMap, VecDeque};
use std::path::PathBuf;
use std::sync::atomic::{AtomicI64, Ordering};
use std::sync::{Arc, Condvar, Mutex, PoisonError};
use std::thread;
use std::time::{Duration, Instant};

use kage_core::SessionId;
use kage_core::options::{OPTIONS, OptionSource, lookup, option_to_json};
use kage_core::sync::lock;
use kage_tools::Tool;
use serde_json::Value as Json;
use stav::Value;

use self::tools::PackageTool;
use crate::api::{LogLevel, SharedHostLog};
use crate::effects::{self, Arm, Ask, Effect, Emit, Read};
use crate::error::PluginError;
use crate::events::{SessionOpDecision, carries_context};
use crate::hooks::{self, HookEntry, HookMode, HookRegistry, SharedHookRegistry};
use crate::mcp::SharedMcpRestart;
use crate::options::{self, Options};
use crate::registry::{ArgKind, ArgSpec, Registry, SharedRegistry, parse_args, serialize_args};
use crate::session_effects::{self, SessionAction, SessionPerformer, requires_session_write};
use crate::slots::Slots;
use crate::status::SharedStatus;
use crate::typed_input::api::Capability;
use crate::typed_input::extension::{ConsentV1, Prepared, inspect};

/// How long one handler may run on the host's thread or for a command.
const HANDLER_BUDGET: Duration = Duration::from_secs(1);

/// How long all handlers of one transform, predicate or veto may run,
/// because the engine waits for them.
const CHAIN_BUDGET: Duration = Duration::from_millis(500);

/// How many notifications may wait. Later ones are dropped until the
/// host caught up.
const QUEUE: usize = 1024;

/// How deep handlers may fire events from events.
const EMIT_DEPTH: usize = 16;

/// How many dialogs one command may open.
const DIALOGS: usize = 100;

/// Shows a dialog to the client that ran a command. It takes the kind
/// and the payload that [`ui`](crate::ui) reads, and answers with the
/// dialog's value, or `None` when the user dismissed it. An error ends
/// the command.
pub type ShowDialog<'a> = &'a dyn Fn(&'static str, Json) -> Result<Option<Json>, String>;

/// A package to load.
#[derive(Clone, Debug)]
pub struct PackageSource {
    /// The package name, which is also the name of its directory.
    pub name: String,
    /// The directory.
    pub dir: PathBuf,
    /// What the user granted it.
    pub grants: Vec<Capability>,
}

/// What a command produced for the client that ran it.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct CommandReply {
    /// Text to show.
    pub shown: String,
    /// Text to insert into the prompt draft.
    pub inserted: String,
}

/// The tables of the runtime that packages read and change.
pub(crate) struct Tables {
    pub(crate) registry: SharedRegistry,
    pub(crate) hooks: SharedHookRegistry,
    pub(crate) status: SharedStatus,
    pub(crate) slots: Slots,
    pub(crate) options: Options,
    pub(crate) mcp_restarts: SharedMcpRestart,
}

/// The loaded packages of one project. Dropping it stops its thread and
/// drops every pending timer.
pub struct PackageHost {
    shared: Arc<Shared>,
}

struct Shared {
    packages: Vec<Prepared>,
    skill_dirs: Vec<PathBuf>,
    errors: Vec<String>,
    registry: SharedRegistry,
    hooks: SharedHookRegistry,
    status: SharedStatus,
    slots: Slots,
    options: Options,
    mcp_restarts: SharedMcpRestart,
    sink: SharedHostLog,
    sessions: Mutex<Option<Box<dyn SessionPerformer>>>,
    finished: AtomicI64,
    state: Mutex<State>,
    wake: Condvar,
}

#[derive(Default)]
struct State {
    events: VecDeque<Event>,
    timers: BTreeMap<(usize, String), Timer>,
    armed: u64,
    busy: bool,
    stopped: bool,
    overflowed: bool,
}

struct Event {
    name: String,
    matched: Option<String>,
    payload: Json,
    session: Option<SessionId>,
    emitter: Option<String>,
    depth: usize,
}

#[derive(Clone)]
struct Timer {
    arm: Arm,
    id: u64,
    session: Option<SessionId>,
}

enum Work {
    Event(Event),
    Timer(usize, Timer),
}

/// The tagged input of a `run_event` handler. A field an event does not
/// carry keeps the whole payload under the `host` tag.
fn hook_input(event: &Event, payload: &str) -> Value {
    let text = |text: &str| Value::Str(text.to_owned());
    let matched = text(event.matched.as_deref().unwrap_or_default());
    let field = |name| event.payload.get(name);
    let (tag, fields) = if let Some(emitter) = &event.emitter {
        let fields = vec![
            ("origin", text("package")),
            ("emitter", text(emitter)),
            ("event", text(&event.name)),
            ("matched", matched),
            ("data", text(payload)),
        ];
        ("emitted", fields)
    } else if event.name == "turn_end"
        && let (Some(index), Some(calls)) = (
            field("index").and_then(Json::as_i64),
            field("had_tool_calls").and_then(Json::as_bool),
        )
    {
        let fields = vec![
            ("index", Value::Int(index)),
            ("had_tool_calls", Value::Bool(calls)),
        ];
        ("turn_end", fields)
    } else if event.name == "agent_end"
        && let Some(ok) = field("ok").and_then(Json::as_bool)
    {
        ("agent_end", vec![("ok", Value::Bool(ok))])
    } else {
        let fields = vec![
            ("event", text(&event.name)),
            ("matched", matched),
            ("payload", text(payload)),
        ];
        ("host", fields)
    };
    Value::Variant {
        ty: "HookInput".to_owned(),
        name: tag.to_owned(),
        fields: Some(
            fields
                .into_iter()
                .map(|(name, value)| (name.to_owned(), value))
                .collect(),
        ),
    }
}

/// Whose handler returned an effect, and for which session.
#[derive(Clone, Copy)]
struct Caller {
    package: usize,
    session: Option<SessionId>,
    depth: usize,
}

impl PackageHost {
    /// Load `sources` in order into `registry` and `hooks`. A package
    /// that is invalid, lacks a grant or claims a taken name is logged
    /// and left out. `leader` replaces `<leader>` in its keys.
    ///
    /// # Errors
    ///
    /// Returns an error when the host's thread cannot start.
    pub(crate) fn load(
        sources: &[PackageSource],
        tables: Tables,
        leader: &str,
    ) -> std::io::Result<Self> {
        let Tables {
            registry,
            hooks,
            status,
            slots,
            options,
            mcp_restarts,
        } = tables;
        let sink = Arc::clone(&options.sink);
        let mut packages = Vec::new();
        let mut errors = Vec::new();
        let mut fail = |package: &str, error: &str| {
            log(&sink, package, error);
            errors.push(format!("package `{package}`: {error}"));
        };
        let mut skill_dirs = Vec::new();
        let prepared: Vec<(&PackageSource, Prepared)> = sources
            .iter()
            .filter_map(|source| match prepare(source) {
                Ok(package) => Some((source, package)),
                Err(error) => {
                    fail(&source.name, &error);
                    None
                }
            })
            .collect();
        for (_, package) in &prepared {
            lock(&hooks).declare_events(&package.registration().events);
        }
        for (source, package) in prepared {
            let registration = package.registration();
            let layer = packages.len() as u64 + 1;
            let taken = registration.tools.iter().find(|tool| {
                let declared = packages
                    .iter()
                    .flat_map(|p: &Prepared| &p.registration().tools);
                declared.into_iter().any(|other| other.name == tool.name)
            });
            if let Some(tool) = taken {
                let error = format!("another package has the tool `{}`", tool.name);
                fail(&registration.owner, &error);
                continue;
            }
            match merge(&registry, &hooks, &package, layer, leader) {
                Ok(()) => {
                    let dirs = &registration.resources.skills;
                    skill_dirs.extend(dirs.iter().map(|dir| source.dir.join(dir)));
                    packages.push(package);
                }
                Err(error) => fail(&registration.owner, &error),
            }
        }
        let shared = Arc::new(Shared {
            packages,
            skill_dirs,
            errors,
            registry,
            hooks,
            status,
            slots,
            options,
            mcp_restarts,
            sink,
            sessions: Mutex::new(None),
            finished: AtomicI64::new(0),
            state: Mutex::default(),
            wake: Condvar::new(),
        });
        if !shared.packages.is_empty() {
            let shared = Arc::clone(&shared);
            thread::Builder::new()
                .name("kage-packages".to_owned())
                .spawn(move || {
                    while let Some(work) = shared.next() {
                        shared.run(work);
                    }
                })?;
        }
        Ok(Self { shared })
    }

    /// The loaded packages, in load order.
    #[must_use]
    pub fn packages(&self) -> &[Prepared] {
        &self.shared.packages
    }

    /// Why packages were left out, one message each.
    #[must_use]
    pub fn errors(&self) -> &[String] {
        &self.shared.errors
    }

    /// The tools packages give the model: those that take the place of
    /// kage's tools when `replacing`, and the new ones otherwise.
    #[must_use]
    pub fn tools(&self, replacing: bool) -> Vec<Arc<dyn Tool>> {
        let packages = self.shared.packages.iter().enumerate();
        packages
            .flat_map(|(package, prepared)| {
                let declared = prepared.registration().tools.iter();
                declared.map(move |decl| (package, decl))
            })
            .filter(|(_, decl)| decl.replaces == replacing)
            .map(|(package, decl)| {
                Arc::new(PackageTool {
                    shared: Arc::clone(&self.shared),
                    package,
                    decl: decl.clone(),
                }) as Arc<dyn Tool>
            })
            .collect()
    }

    /// The directories the packages keep skills in: the declared ones,
    /// then the ones their `resources_discover` handlers add.
    #[must_use]
    pub fn skill_dirs(&self) -> Vec<PathBuf> {
        let declared = &self.shared.skill_dirs;
        if self.handler_count("resources_discover") == 0 {
            return declared.clone();
        }
        let found = self.transform(
            "resources_discover",
            serde_json::json!({ "skills": declared }),
        );
        found["skills"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|dir| dir.as_str().map(PathBuf::from))
            .collect()
    }

    /// Perform session effects through `sessions`. Without it they are
    /// refused.
    pub fn attach_sessions(&self, sessions: Box<dyn SessionPerformer>) {
        *lock(&self.shared.sessions) = Some(sessions);
    }

    /// How many handlers take `event`.
    #[must_use]
    pub fn handler_count(&self, event: &str) -> usize {
        let finish = |package: &Prepared| package.registration().on_finish.is_some();
        let finish = if event == "agent_end" {
            self.shared.packages.iter().filter(|p| finish(p)).count()
        } else {
            0
        };
        lock(&self.shared.hooks).count(event) + finish
    }

    /// Queue `event` for its handlers and return at once.
    pub fn notify(&self, event: &str, payload: &Json, session: Option<SessionId>) {
        if self.handler_count(event) == 0 {
            return;
        }
        self.shared.enqueue(Event {
            name: event.to_owned(),
            matched: hooks::match_value(event, payload).map(str::to_owned),
            payload: payload.clone(),
            session,
            emitter: None,
            depth: 0,
        });
    }

    /// Pass `payload` through every handler that transforms `event`. A
    /// handler that fails leaves the payload as it was.
    #[must_use]
    pub fn transform(&self, event: &str, payload: Json) -> Json {
        let shared = &self.shared;
        let deadline = Instant::now() + CHAIN_BUDGET;
        let mut current = payload;
        for entry in shared.entries(event, hooks::match_value(event, &current)) {
            let input = Value::Str(current.to_string());
            let next = shared.call_hook(&entry, input, deadline).and_then(|value| {
                let Value::Str(text) = value else {
                    return Err("the handler did not return text".to_owned());
                };
                serde_json::from_str(&text)
                    .map_err(|error| format!("the handler returned invalid JSON: {error}"))
            });
            match next {
                Ok(next) => current = next,
                Err(error) => shared.log(&entry, &error),
            }
        }
        current
    }

    /// Ask the handlers of the veto or predicate `event` about `target`.
    /// The first that denies or redirects decides. One that fails lets
    /// the action pass.
    #[must_use]
    pub fn decide(&self, event: &str, target: &str) -> SessionOpDecision {
        let shared = &self.shared;
        let deadline = Instant::now() + CHAIN_BUDGET;
        for entry in shared.entries(event, None) {
            let input = Value::Str(target.to_owned());
            let verdict = shared
                .call_hook(&entry, input, deadline)
                .and_then(|value| verdict(&value, &entry.provenance.owner));
            match verdict {
                Ok(SessionOpDecision::Proceed) => {}
                Ok(decision) => return decision,
                Err(error) => shared.log(&entry, &error),
            }
        }
        SessionOpDecision::Proceed
    }

    /// Run the command `name` with the text typed after it, for the
    /// client of `session`. Dialogs it opens go through `show`, and the
    /// call waits for their answers.
    ///
    /// # Errors
    ///
    /// Returns what to show the user: an unknown command, arguments it
    /// does not take, or a failed handler.
    pub fn command(
        &self,
        name: &str,
        typed: &str,
        session: Option<SessionId>,
        show: ShowDialog<'_>,
    ) -> Result<CommandReply, String> {
        let shared = &self.shared;
        let entry = lock(&shared.registry)
            .command(name)
            .cloned()
            .ok_or_else(|| format!("no package has a command `{name}`"))?;
        let owner = &entry.provenance.owner;
        let package = shared
            .package(owner)
            .ok_or_else(|| format!("no package has a command `{name}`"))?;
        let address = entry
            .local_name()
            .and_then(|local| {
                shared.packages[package]
                    .registration()
                    .commands
                    .get(local)
                    .cloned()
            })
            .ok_or_else(|| format!("`{name}` has no handler"))?;
        let input = command_input(&entry.args, &entry.id, typed)?;
        let deadline = Instant::now() + HANDLER_BUDGET;
        let mut effects =
            VecDeque::from(shared.effects(package, &address, Value::Str(input), deadline)?);
        let caller = Caller {
            package,
            session,
            depth: 0,
        };
        let mut reply = CommandReply::default();
        let mut dialogs = 0;
        while let Some(effect) = effects.pop_front() {
            let Effect::Ask(ask) = effect else {
                shared.perform(caller, effect, Some(&mut reply))?;
                continue;
            };
            dialogs += 1;
            if dialogs > DIALOGS {
                return Err(format!("the command opened more than {DIALOGS} dialogs"));
            }
            for effect in shared.ask(package, ask, show)?.into_iter().rev() {
                effects.push_front(effect);
            }
        }
        Ok(reply)
    }

    /// Wait until every queued notification was handled, for at most
    /// `limit`. Timers that are not due yet do not count.
    pub fn settle(&self, limit: Duration) {
        let deadline = Instant::now() + limit;
        let mut state = lock(&self.shared.state);
        while !self.shared.packages.is_empty()
            && (state.busy || !state.events.is_empty() || state.due(Instant::now()).is_some())
        {
            let left = deadline.saturating_duration_since(Instant::now());
            if left.is_zero() {
                return;
            }
            state = self
                .shared
                .wake
                .wait_timeout(state, left)
                .unwrap_or_else(PoisonError::into_inner)
                .0;
        }
    }
}

impl Drop for PackageHost {
    fn drop(&mut self) {
        lock(&self.shared.state).stopped = true;
        self.shared.wake.notify_all();
    }
}

impl State {
    /// The timer that has been due the longest at `now`.
    fn due(&self, now: Instant) -> Option<(usize, String)> {
        self.timers
            .iter()
            .filter(|(_, timer)| timer.arm.due <= now)
            .min_by_key(|(_, timer)| (timer.arm.due, timer.id))
            .map(|(key, _)| key.clone())
    }

    /// Take the due timer under `key`. A repeating one stays armed for
    /// its next run, which skips the runs it missed.
    fn fire(&mut self, key: &(usize, String), now: Instant) -> Option<Timer> {
        let timer = self.timers.remove(key)?;
        if let Some(every) = timer.arm.every {
            let mut next = timer.clone();
            next.arm.due = (timer.arm.due + every).max(now + every / 2);
            self.timers.insert(key.clone(), next);
        }
        Some(timer)
    }
}

impl Shared {
    fn enqueue(&self, event: Event) {
        let mut state = lock(&self.state);
        if let Some(last) = state.events.back_mut()
            && merge_delta(last, &event)
        {
            return;
        }
        if state.events.len() >= QUEUE {
            if !std::mem::replace(&mut state.overflowed, true) {
                lock(&self.sink).log(
                    LogLevel::Warn,
                    "packages: handlers are too slow, dropping events",
                );
            }
            return;
        }
        state.overflowed = false;
        state.events.push_back(event);
        drop(state);
        self.wake.notify_all();
    }

    /// Wait for the next piece of work. `None` once the host is gone.
    fn next(&self) -> Option<Work> {
        let mut state = lock(&self.state);
        state.busy = false;
        self.wake.notify_all();
        loop {
            if state.stopped {
                return None;
            }
            let now = Instant::now();
            if let Some(key) = state.due(now)
                && let Some(timer) = state.fire(&key, now)
            {
                state.busy = true;
                return Some(Work::Timer(key.0, timer));
            }
            if let Some(event) = state.events.pop_front() {
                state.busy = true;
                return Some(Work::Event(event));
            }
            let due = state.timers.values().map(|timer| timer.arm.due).min();
            state = match due {
                Some(due) => {
                    self.wake
                        .wait_timeout(state, due.saturating_duration_since(now))
                        .unwrap_or_else(PoisonError::into_inner)
                        .0
                }
                None => self
                    .wake
                    .wait(state)
                    .unwrap_or_else(PoisonError::into_inner),
            };
        }
    }

    fn run(&self, work: Work) {
        match work {
            Work::Event(event) => self.observe(&event),
            Work::Timer(package, timer) => self.fire(package, &timer),
        }
    }

    fn observe(&self, event: &Event) {
        let payload = match &event.payload {
            Json::String(text) if event.emitter.is_some() => text.clone(),
            other => other.to_string(),
        };
        for entry in self.entries(&event.name, event.matched.as_deref()) {
            let Some(package) = self.package(&entry.provenance.owner) else {
                continue;
            };
            let input = if self.takes_event(package, &entry) {
                hook_input(event, &payload)
            } else {
                Value::Str(payload.clone())
            };
            let caller = Caller {
                package,
                session: event.session,
                depth: event.depth,
            };
            if let Err(error) = self.handle(caller, &entry.handler, input) {
                self.log(&entry, &error);
            }
        }
        if event.name == "agent_end" && event.emitter.is_none() {
            self.finish(event.session);
        }
    }

    /// Tell the `on_finish` handlers how many runs ended so far.
    fn finish(&self, session: Option<SessionId>) {
        let count = self.finished.fetch_add(1, Ordering::Relaxed) + 1;
        for (package, prepared) in self.packages.iter().enumerate() {
            let registration = prepared.registration();
            let Some(address) = &registration.on_finish else {
                continue;
            };
            let caller = Caller {
                package,
                session,
                depth: 0,
            };
            if let Err(error) = self.handle(caller, address, Value::Int(count)) {
                log(&self.sink, &registration.owner, &error);
            }
        }
    }

    /// Run a due timer. One that fails does not run again.
    fn fire(&self, package: usize, timer: &Timer) {
        let registration = self.packages[package].registration();
        let Some(address) = registration.timers.get(&timer.arm.key) else {
            return;
        };
        let caller = Caller {
            package,
            session: timer.session,
            depth: 0,
        };
        let input = Value::Str(timer.arm.payload.clone());
        if let Err(error) = self.handle(caller, address, input) {
            let mut state = lock(&self.state);
            let key = (package, timer.arm.key.clone());
            if state.timers.get(&key).is_some_and(|t| t.id == timer.id) {
                state.timers.remove(&key);
            }
            drop(state);
            let error = format!("timer `{}`: {error}", timer.arm.key);
            log(&self.sink, &registration.owner, &error);
        }
    }

    /// Call one handler and perform what it returns, up to the first
    /// effect that is refused.
    fn handle(&self, caller: Caller, address: &str, input: Value) -> Result<(), String> {
        let deadline = Instant::now() + HANDLER_BUDGET;
        for effect in self.effects(caller.package, address, input, deadline)? {
            self.perform(caller, effect, None)?;
        }
        Ok(())
    }

    fn effects(
        &self,
        package: usize,
        address: &str,
        input: Value,
        deadline: Instant,
    ) -> Result<Vec<Effect>, String> {
        effects::decode(&self.packages[package].call(address, input, deadline)?)
    }

    /// Show a dialog and hand the answer to the function that continues.
    fn ask(&self, package: usize, ask: Ask, show: ShowDialog<'_>) -> Result<Vec<Effect>, String> {
        let answer = match show(ask.kind, ask.payload)? {
            Some(Json::String(text)) => Value::Str(text),
            Some(Json::Bool(true)) => Value::Str("yes".to_owned()),
            _ => Value::None,
        };
        let inputs = vec![Value::Str(ask.state), answer];
        let deadline = Instant::now() + HANDLER_BUDGET;
        effects::decode(&self.packages[package].call_with(&ask.next, inputs, deadline)?)
    }

    fn perform(
        &self,
        caller: Caller,
        effect: Effect,
        reply: Option<&mut CommandReply>,
    ) -> Result<(), String> {
        let registration = self.packages[caller.package].registration();
        match effect {
            Effect::Insert(text) => {
                self.require(caller, "insert", Capability::DraftInsert)?;
                if let Some(reply) = reply {
                    reply.inserted.push_str(&text);
                }
            }
            Effect::Show(text) => {
                if let Some(reply) = reply {
                    if !reply.shown.is_empty() {
                        reply.shown.push('\n');
                    }
                    reply.shown.push_str(&text);
                }
            }
            Effect::Ask(_) => return Err("ask: only a command can open a dialog".to_owned()),
            Effect::Badge(text) => {
                self.require(caller, "badge", Capability::SessionStatus)?;
                let mut status = lock(&self.status);
                if text.is_empty() {
                    status.remove(&registration.owner);
                } else {
                    status.insert(registration.owner.clone(), text);
                }
            }
            Effect::Note(text) => lock(&self.sink).notify(&text),
            Effect::Emit(emit) => self.emit(caller, emit)?,
            Effect::Arm(arm) => self.arm(caller, arm)?,
            Effect::Cancel(key) => {
                lock(&self.state).timers.remove(&(caller.package, key));
            }
            Effect::Session(action) => self.session(caller, &action)?,
            Effect::SetOption { name, value } => self.set_option(caller, &name, &value)?,
            Effect::Highlight { group, spec } => lock(&self.options.highlights)
                .set(&group, spec)
                .map_err(|error| format!("highlight: {error}"))?,
            Effect::Slot { slot, spec } => {
                self.require(caller, "a slot", Capability::SessionStatus)?;
                self.slots.set_package(slot, spec);
            }
            Effect::Read { key, what } => self.arm(caller, Arm::now(key, self.read(&what)))?,
            Effect::RestartMcp(server) => {
                self.require(caller, "restart_mcp", Capability::Exec)?;
                lock(&self.mcp_restarts).push((caller.session, server));
            }
        }
        Ok(())
    }

    fn require(&self, caller: Caller, effect: &str, needed: Capability) -> Result<(), String> {
        let registration = self.packages[caller.package].registration();
        if registration.capabilities.contains(&needed) {
            return Ok(());
        }
        Err(format!("{effect} needs the `{}` capability", needed.name()))
    }

    fn arm(&self, caller: Caller, arm: Arm) -> Result<(), String> {
        let registration = self.packages[caller.package].registration();
        if !registration.timers.contains_key(&arm.key) {
            return Err(format!("the package has no timer `{}`", arm.key));
        }
        let mut state = lock(&self.state);
        state.armed += 1;
        let id = state.armed;
        state.timers.insert(
            (caller.package, arm.key.clone()),
            Timer {
                arm,
                id,
                session: caller.session,
            },
        );
        drop(state);
        self.wake.notify_all();
        Ok(())
    }

    fn emit(&self, caller: Caller, emit: Emit) -> Result<(), String> {
        let event = &emit.event;
        if caller.depth >= EMIT_DEPTH {
            return Err(format!(
                "emit `{event}`: more than {EMIT_DEPTH} events deep"
            ));
        }
        let known = match hooks::point_mode(event) {
            Some(mode) => mode == HookMode::Observe,
            None => lock(&self.hooks).has_event(event),
        };
        if !known {
            return Err(format!("emit: a package cannot fire `{event}`"));
        }
        if carries_context(event) {
            self.require(caller, &format!("emit `{event}`"), Capability::Context)?;
        }
        self.enqueue(Event {
            matched: (!emit.matched.is_empty()).then_some(emit.matched),
            payload: Json::String(emit.payload),
            session: caller.session,
            emitter: Some(self.packages[caller.package].registration().owner.clone()),
            depth: caller.depth + 1,
            name: emit.event,
        });
        Ok(())
    }

    /// Change a session, or read one and hand the result to the timer
    /// the action names.
    fn session(&self, caller: Caller, action: &SessionAction) -> Result<(), String> {
        if requires_session_write(action) {
            self.require(caller, action.kind(), Capability::SessionWrite)?;
        }
        session_effects::validate(action)?;
        let done = {
            let sessions = lock(&self.sessions);
            let (Some(sessions), Some(session)) = (sessions.as_ref(), caller.session) else {
                return Err(format!("{}: no session is open", action.kind()));
            };
            sessions.perform(session, action)?
        };
        let (SessionAction::ReadSessions { key }
        | SessionAction::ReadEntries { key }
        | SessionAction::ReadUsage { key }) = action
        else {
            return Ok(());
        };
        self.arm(caller, Arm::now(key.clone(), done))
    }

    fn set_option(&self, caller: Caller, name: &str, value: &str) -> Result<(), String> {
        if caller.depth >= EMIT_DEPTH {
            return Err(format!("set_option: more than {EMIT_DEPTH} events deep"));
        }
        let change = lookup(name)
            .and_then(|option| option.parse(value))
            .map_err(PluginError::from)
            .and_then(|value| self.options.set(name, value, OptionSource::Package))
            .map_err(|error| format!("set_option: {error}"))?;
        if let Some(change) = change {
            self.enqueue(Event {
                name: "option_set".to_owned(),
                matched: Some(name.to_owned()),
                payload: options::event(&change),
                session: caller.session,
                emitter: None,
                depth: caller.depth + 1,
            });
        }
        Ok(())
    }

    fn read(&self, what: &Read) -> String {
        let json = match what {
            Read::Options => {
                let store = lock(&self.options.store);
                let values = OPTIONS.iter().filter_map(|option| {
                    let value = store.get(option.name)?;
                    Some((option.name.to_owned(), option_to_json(value)))
                });
                Json::Object(values.collect())
            }
            Read::Themes => {
                let themes = self.options.themes.as_ref();
                Json::from(themes.map(|themes| themes.names()).unwrap_or_default())
            }
            Read::Highlight(group) => {
                serde_json::json!(lock(&self.options.highlights).resolve(group))
            }
        };
        json.to_string()
    }

    /// The handlers of `event` in run order, with the ones that run
    /// once taken out of the registry.
    fn entries(&self, event: &str, matched: Option<&str>) -> Vec<HookEntry> {
        lock(&self.hooks).begin(event, matched)
    }

    fn call_hook(
        &self,
        entry: &HookEntry,
        input: Value,
        deadline: Instant,
    ) -> Result<Value, String> {
        let package = self
            .package(&entry.provenance.owner)
            .ok_or("the package is gone")?;
        self.packages[package].call(&entry.handler, input, deadline)
    }

    /// Whether the handler of `entry` takes the tagged event value
    /// rather than the payload text.
    fn takes_event(&self, package: usize, entry: &HookEntry) -> bool {
        let registration = self.packages[package].registration();
        entry
            .id
            .strip_prefix(&format!("{}.", registration.owner))
            .is_some_and(|local| registration.tagged_hooks.contains(local))
    }

    fn package(&self, owner: &str) -> Option<usize> {
        self.packages
            .iter()
            .position(|package| package.registration().owner == owner)
    }

    fn log(&self, entry: &HookEntry, error: &str) {
        log(
            &self.sink,
            &entry.provenance.owner,
            &format!("{}: {error}", entry.event),
        );
    }
}

fn log(sink: &SharedHostLog, package: &str, error: &str) {
    lock(sink).log(LogLevel::Error, &format!("package `{package}`: {error}"));
}

/// Check that a package would load, without running it.
///
/// # Errors
///
/// Returns what is wrong with it, or the grants it lacks.
pub fn check(source: &PackageSource) -> Result<(), String> {
    prepare(source).map(drop)
}

/// Check one package against what it was granted.
fn prepare(source: &PackageSource) -> Result<Prepared, String> {
    let dir = source.dir.canonicalize().map_err(|e| e.to_string())?;
    let (descriptor, revision) = inspect(&dir, &source.name).map_err(|e| e.to_string())?;
    let missing: Vec<&str> = descriptor
        .requests
        .iter()
        .filter(|request| !source.grants.contains(request))
        .map(|request| request.name())
        .collect();
    if !missing.is_empty() {
        return Err(format!(
            "not loaded, because it needs {}. Run `kage plugin grant {}`",
            missing.join(", "),
            source.name
        ));
    }
    let grants: Vec<Capability> = descriptor.requests.iter().copied().collect();
    let consent = ConsentV1 {
        root: &dir,
        owner: &source.name,
        revision,
        grants: &grants,
    };
    Prepared::new(&consent, &[]).map_err(|e| e.to_string())
}

/// Merge what `package` declares, or nothing when any part is refused.
fn merge(
    registry: &SharedRegistry,
    hooks: &SharedHookRegistry,
    package: &Prepared,
    layer: u64,
    leader: &str,
) -> Result<(), String> {
    let registration = package.registration();
    let mut registry = lock(registry);
    let mut hooks = lock(hooks);
    let mut next: (Registry, HookRegistry) = (registry.clone(), hooks.clone());
    next.0
        .merge_package(&registration.declarations, layer, leader)
        .map_err(|e| e.to_string())?;
    next.1
        .merge_layer(&registration.hooks, layer)
        .map_err(|e| e.to_string())?;
    (*registry, *hooks) = next;
    Ok(())
}

/// Append a text delta to a queued one of the same message, so a slow
/// handler sees fewer, longer deltas.
fn merge_delta(last: &mut Event, next: &Event) -> bool {
    if next.name != "message_update"
        || last.name != next.name
        || next.emitter.is_some()
        || last.emitter.is_some()
        || last.session != next.session
        || last.payload.get("id") != next.payload.get("id")
    {
        return false;
    }
    let (Some(Json::String(text)), Some(Json::String(more))) =
        (last.payload.get_mut("delta"), next.payload.get("delta"))
    else {
        return false;
    };
    text.push_str(more);
    true
}

fn verdict(value: &Value, owner: &str) -> Result<SessionOpDecision, String> {
    let Value::Variant { name, fields, .. } = value else {
        return match value {
            Value::None => Ok(SessionOpDecision::Proceed),
            _ => Err("the handler returned no verdict".to_owned()),
        };
    };
    let text = fields
        .iter()
        .flatten()
        .find_map(|(_, value)| match value {
            Value::Str(text) => Some(text.clone()),
            _ => None,
        })
        .unwrap_or_default();
    let owner = Some(owner.to_owned());
    Ok(match name.as_str() {
        "deny" => SessionOpDecision::Cancel {
            reason: text,
            owner,
        },
        _ => SessionOpDecision::Patch {
            target: text,
            owner,
        },
    })
}

/// Turn the text typed after a command into its handler's input: the
/// text itself, or `name=value` for each argument the command declares.
/// The last text argument takes the rest of the line.
fn command_input(specs: &[ArgSpec], command: &str, typed: &str) -> Result<String, String> {
    if specs.is_empty() {
        return Ok(typed.trim().to_owned());
    }
    let mut given: Vec<(&str, &str)> = Vec::new();
    let mut rest = typed.trim();
    let flags: Vec<&ArgSpec> = specs.iter().filter(|s| s.kind == ArgKind::Flag).collect();
    let values: Vec<&ArgSpec> = specs.iter().filter(|s| s.kind != ArgKind::Flag).collect();
    let mut values = values.iter().peekable();
    while !rest.is_empty() {
        let (word, after) = rest.split_once(char::is_whitespace).unwrap_or((rest, ""));
        if let Some(flag) = flags
            .iter()
            .find(|flag| word.strip_prefix("--") == Some(flag.name.as_str()))
        {
            given.push((&flag.name, "yes"));
            rest = after.trim_start();
            continue;
        }
        let Some(spec) = values.next() else {
            return Err(format!("`{command}` does not take `{rest}`"));
        };
        if values.peek().is_none() && spec.kind == ArgKind::Text {
            given.push((&spec.name, rest));
            break;
        }
        given.push((&spec.name, word));
        rest = after.trim_start();
    }
    let parsed = parse_args(specs, command, &given).map_err(|e| e.to_string())?;
    Ok(serialize_args(specs, &parsed))
}

pub(crate) mod tools;

#[cfg(test)]
mod tests;
