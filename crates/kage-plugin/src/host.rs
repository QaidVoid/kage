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
use std::sync::{Arc, Condvar, Mutex, PoisonError, Weak};
use std::thread;
use std::time::{Duration, Instant};

use kage_core::environment::Environment;
use kage_core::options::{OPTIONS, option_to_json};
use kage_core::protocol::TurnField;
use kage_core::sync::lock;
use kage_core::{MessageId, SessionId};
use kage_tools::Tool;
use serde::Serialize;
use serde::de::DeserializeOwned;
use serde_json::Value as Json;
use stav::Value;

use self::handover::{Common, Lasting};
use self::outside::{Outside, failed};
use self::tools::PackageTool;
use crate::api::{LogLevel, SharedHostLog};
use crate::effects::{self, Arm, Effect, Emit, Next, Offer, Request};
use crate::events::{SessionOpDecision, carries_context};
use crate::hooks::{self, HookEntry, HookMode, HookRegistry, SharedHookRegistry};
use crate::invocation::Invocation;
use crate::mcp::SharedMcpRestart;
use crate::numbers::{ModelReply, SessionUsage};
use crate::options::Options;
use crate::registry::{ArgKind, ArgSpec, Registry, SharedRegistry, parse_args, serialize_args};
use crate::session_effects::{self, SessionAction, SessionPerformer, requires_session_write};
use crate::slots::Slots;
use crate::status::SharedStatus;
use crate::typed_input::api::Capability;
use crate::typed_input::api::Descriptor;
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

/// How many answers one handler or command may wait for in a row.
const REQUESTS: usize = 100;

/// How many offers of a completion source are kept.
const OFFERS: usize = 100;

/// How long dropped packages may go on with what already happened, such as
/// the end of the run after which a new version took their place.
const LAST_WORK: Duration = Duration::from_secs(10);

/// How many files, servers and programs may be busy at once for the
/// handlers of a project.
const RUNNING: usize = 16;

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

/// The client that ran a command or asked for completions.
struct Client<'a> {
    reply: CommandReply,
    offers: Vec<Offer>,
    show: ShowDialog<'a>,
}

/// The tables of the runtime that packages read and change.
pub(crate) struct Tables {
    pub(crate) registry: SharedRegistry,
    pub(crate) hooks: SharedHookRegistry,
    pub(crate) status: SharedStatus,
    pub(crate) slots: Slots,
    pub(crate) options: Options,
    pub(crate) mcp_restarts: SharedMcpRestart,
    pub(crate) paths: Paths,
    pub(crate) hidden_env: Vec<String>,
}

/// The directories packages work with.
#[derive(Clone, Debug, Default)]
pub struct Paths {
    /// The project directory. Without it packages reach no files and
    /// start no programs.
    pub project: Option<PathBuf>,
    /// Where each package keeps its values. Without it they keep none.
    pub stores: Option<PathBuf>,
}

/// The loaded packages of one project. Dropping it and every tool of
/// [`Self::tools`] drops every pending timer. The events that happened
/// before are still handled, for at most [`LAST_WORK`], and then its
/// thread stops. A package that a later [`Self::load`] keeps goes on there.
pub struct PackageHost {
    shared: Arc<Shared>,
    running: Arc<Running>,
}

/// Keeps the packages at work while something still uses them.
struct Running(Arc<Shared>);

struct Shared {
    me: Weak<Shared>,
    paths: Paths,
    hidden_env: Vec<String>,
    packages: Vec<Arc<Prepared>>,
    /// What each package shares with the hosts that have the same version.
    common: Vec<Arc<Common>>,
    skill_dirs: Vec<PathBuf>,
    errors: Vec<String>,
    registry: SharedRegistry,
    hooks: SharedHookRegistry,
    status: SharedStatus,
    slots: Slots,
    options: Options,
    mcp_restarts: SharedMcpRestart,
    sink: SharedHostLog,
    sessions: Arc<Mutex<Option<Box<dyn SessionPerformer>>>>,
    lasting: Mutex<Lasting>,
    finished: Arc<AtomicI64>,
    state: Mutex<State>,
    wake: Condvar,
}

#[derive(Default)]
struct State {
    events: VecDeque<Event>,
    answers: VecDeque<Answer>,
    timers: BTreeMap<(usize, String), Timer>,
    armed: u64,
    running: usize,
    busy: bool,
    ran_timer: bool,
    overflowed: bool,
    /// When the packages stop for good, once nothing uses them.
    ends: Option<Instant>,
}

struct Event {
    name: String,
    matched: Option<String>,
    payload: Json,
    session: Option<SessionId>,
    prompt: Option<MessageId>,
    emitter: Option<String>,
    depth: usize,
}

#[derive(Clone)]
struct Timer {
    arm: Arm,
    id: u64,
    session: Option<SessionId>,
    prompt: Option<MessageId>,
}

/// The answer to a request, and what takes it.
struct Answer {
    caller: Caller,
    next: Next,
    value: Value,
}

enum Work {
    Event(Event),
    Answer(Answer),
    Timer(usize, Timer),
}

/// `payload` read as a `T`, as the value a handler takes.
fn typed<T: Serialize + DeserializeOwned>(payload: &Json) -> Option<Value> {
    stav::to_value(&T::deserialize(payload).ok()?).ok()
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
    } else if event.name == "message_end"
        && let Some(reply) = typed::<ModelReply>(&event.payload)
    {
        ("message_end", vec![("reply", reply)])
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

/// Whose handler returned an effect, and for which session and which run
/// of it.
#[derive(Clone, Copy)]
struct Caller {
    package: usize,
    session: Option<SessionId>,
    prompt: Option<MessageId>,
    depth: usize,
}

impl PackageHost {
    /// Load `sources` in order into `registry` and `hooks`. A package
    /// that is invalid, lacks a grant or claims a taken name is logged
    /// and left out. `leader` replaces `<leader>` in its keys.
    ///
    /// When `previous` ran a version of such a package, that version
    /// stays in use, as long as the grants of today cover it. Every
    /// package whose version stays goes on with its timers and what it
    /// shows.
    ///
    /// # Errors
    ///
    /// Returns an error when the host's thread cannot start.
    pub(crate) fn load(
        sources: &[PackageSource],
        tables: Tables,
        leader: &str,
        previous: Option<&Self>,
    ) -> std::io::Result<Self> {
        let Tables {
            registry,
            hooks,
            status,
            slots,
            options,
            mcp_restarts,
            paths,
            hidden_env,
        } = tables;
        let sink = Arc::clone(&options.sink);
        let mut packages = Vec::new();
        let mut errors = Vec::new();
        let mut skill_dirs = Vec::new();
        let candidates: Vec<_> = sources
            .iter()
            .map(|source| {
                let kept = previous.and_then(|host| host.covered_by(source));
                (source, prepare(source, kept.as_ref()), kept)
            })
            .collect();
        for (_, fresh, kept) in &candidates {
            for package in fresh.iter().chain(kept) {
                lock(&hooks).declare_events(&package.registration().events);
            }
        }
        for (source, fresh, kept) in candidates {
            let admit = |package: Arc<Prepared>| {
                admit(&registry, &hooks, &packages, &package, leader).map(|()| package)
            };
            let loaded = fresh.and_then(admit).or_else(|error| {
                let kept = kept.and_then(|package| admit(package).ok());
                let error = match &kept {
                    Some(_) => format!(
                        "the new version does not load, so the one before it stays in use: {error}"
                    ),
                    None => error,
                };
                log(&sink, &source.name, &error);
                errors.push(format!("package `{}`: {error}", source.name));
                kept.ok_or(())
            });
            if let Ok(package) = loaded {
                let dirs = &package.registration().resources.skills;
                skill_dirs.extend(dirs.iter().map(|dir| source.dir.join(dir)));
                packages.push(package);
            }
        }
        let before = previous.map(|host| &host.shared);
        let common = packages
            .iter()
            .map(|package| before.and_then(|host| host.common_of(package)))
            .map(Option::unwrap_or_default)
            .collect();
        let shared = Arc::new_cyclic(|me| Shared {
            me: Weak::clone(me),
            paths,
            hidden_env,
            packages,
            common,
            skill_dirs,
            errors,
            registry,
            hooks,
            status,
            slots,
            options,
            mcp_restarts,
            sink,
            sessions: before
                .map(|host| Arc::clone(&host.sessions))
                .unwrap_or_default(),
            lasting: Mutex::default(),
            finished: before
                .map(|host| Arc::clone(&host.finished))
                .unwrap_or_default(),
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
        shared.start_work();
        if let Some(before) = before {
            before.hand_over(&shared);
        }
        let running = Arc::new(Running(Arc::clone(&shared)));
        Ok(Self { shared, running })
    }

    /// The loaded version of the package `source` names, when the grants
    /// of `source` cover everything that version asks for.
    fn covered_by(&self, source: &PackageSource) -> Option<Arc<Prepared>> {
        let mut packages = self.shared.packages.iter();
        let package = packages.find(|p| p.registration().owner == source.name)?;
        let mut asked = package.registration().capabilities.iter();
        asked
            .all(|capability| source.grants.contains(capability))
            .then(|| Arc::clone(package))
    }

    /// The loaded packages, in load order.
    #[must_use]
    pub fn packages(&self) -> &[Arc<Prepared>] {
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
                    running: Arc::clone(&self.running),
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
        let finish = |package: &Arc<Prepared>| package.registration().on_finish.is_some();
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
            prompt: Invocation::current().prompt,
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
    /// client of `session`. Dialogs it opens go through `show`. The call
    /// waits for the answers to everything the command asks for.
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
        let caller = Caller {
            package,
            session,
            prompt: None,
            depth: 0,
        };
        let mut client = Client {
            reply: CommandReply::default(),
            offers: Vec::new(),
            show,
        };
        shared.handle(caller, &address, Value::Str(input), Some(&mut client))?;
        Ok(client.reply)
    }

    /// Whether a package completes what the user types.
    #[must_use]
    pub fn completes(&self) -> bool {
        let packages = self.shared.packages.iter();
        packages
            .into_iter()
            .any(|package| !package.registration().completions.is_empty())
    }

    /// What could follow `text`, the draft before the cursor, in the
    /// session `session`. The sources of the latest package are asked
    /// first, and the first that offers something wins. A source that
    /// fails is logged and offers nothing.
    #[must_use]
    pub fn complete(&self, text: &str, session: Option<SessionId>) -> Vec<Offer> {
        let shared = &self.shared;
        for (package, loaded) in shared.packages.iter().enumerate().rev() {
            for address in loaded.registration().completions.values().rev() {
                let caller = Caller {
                    package,
                    session,
                    prompt: None,
                    depth: 0,
                };
                let mut client = Client {
                    reply: CommandReply::default(),
                    offers: Vec::new(),
                    show: &|_, _| Ok(None),
                };
                let input = Value::Str(text.to_owned());
                if let Err(error) = shared.handle(caller, address, input, Some(&mut client)) {
                    let owner = &loaded.registration().owner;
                    log(&shared.sink, owner, &format!("{address}: {error}"));
                    continue;
                }
                let mut offers = client.offers;
                offers.retain(|offer| {
                    let replaced = offer.replaces.as_deref().unwrap_or_default();
                    text.ends_with(replaced)
                });
                offers.truncate(OFFERS);
                if !offers.is_empty() {
                    return offers;
                }
            }
        }
        Vec::new()
    }

    /// Wait until every queued notification and the requests of its
    /// handlers were handled, for at most `limit`. Timers that are not
    /// due yet do not count.
    pub fn settle(&self, limit: Duration) {
        let deadline = Instant::now() + limit;
        let mut state = lock(&self.shared.state);
        while !self.shared.packages.is_empty() && state.has_work(Instant::now()) {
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

impl Drop for Running {
    fn drop(&mut self) {
        let mut state = lock(&self.0.state);
        state.timers.clear();
        state.ends = Some(Instant::now() + LAST_WORK);
        drop(state);
        self.0.wake.notify_all();
    }
}

impl State {
    fn has_work(&self, now: Instant) -> bool {
        self.busy
            || self.running > 0
            || !self.events.is_empty()
            || !self.answers.is_empty()
            || self.due(now).is_some()
    }

    /// The next piece of work that is ready. A due timer and an event
    /// take turns, so a timer that always runs again holds up no event.
    fn take(&mut self, now: Instant) -> Option<Work> {
        if let Some(answer) = self.answers.pop_front() {
            return Some(Work::Answer(answer));
        }
        if !self.ran_timer || self.events.is_empty() {
            let due = self.due(now);
            let timer = due.and_then(|key| Some((key.0, self.fire(&key, now)?)));
            self.ran_timer = timer.is_some();
            if let Some((package, timer)) = timer {
                return Some(Work::Timer(package, timer));
            }
        }
        self.ran_timer = false;
        self.events.pop_front().map(Work::Event)
    }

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
            let now = Instant::now();
            if state
                .ends
                .is_some_and(|ends| now >= ends || !state.has_work(now))
            {
                drop(state);
                self.end_work();
                return None;
            }
            if let Some(work) = state.take(now) {
                state.busy = true;
                return Some(work);
            }
            let due = state.timers.values().map(|timer| timer.arm.due);
            let due = due.chain(state.ends).min();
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
            Work::Answer(answer) => self.go_on(answer),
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
                prompt: event.prompt,
                depth: event.depth,
            };
            if let Err(error) = self.handle(caller, &entry.handler, input, None) {
                self.log(&entry, &error);
            }
        }
        if event.name == "agent_end" && event.emitter.is_none() {
            self.finish(event.session, event.prompt);
        }
    }

    /// Tell the `on_finish` handlers how many runs ended so far.
    fn finish(&self, session: Option<SessionId>, prompt: Option<MessageId>) {
        let count = self.finished.fetch_add(1, Ordering::Relaxed) + 1;
        for (package, prepared) in self.packages.iter().enumerate() {
            let registration = prepared.registration();
            let Some(address) = &registration.on_finish else {
                continue;
            };
            let caller = Caller {
                package,
                session,
                prompt,
                depth: 0,
            };
            if let Err(error) = self.handle(caller, address, Value::Int(count), None) {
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
            prompt: timer.prompt,
            depth: 0,
        };
        let input = Value::Str(timer.arm.payload.clone());
        if let Err(error) = self.handle(caller, address, input, None) {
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

    /// Hand an answer that took a while to the function that waits for
    /// it.
    fn go_on(&self, answer: Answer) {
        let Answer {
            caller,
            next,
            value,
        } = answer;
        let result = self
            .resume(caller, &next, value)
            .and_then(|effects| self.carry_out(caller, effects, None));
        if let Err(error) = result {
            let owner = &self.packages[caller.package].registration().owner;
            log(&self.sink, owner, &format!("{}: {error}", next.address));
        }
    }

    /// Call one handler and carry out what it returns.
    fn handle(
        &self,
        caller: Caller,
        address: &str,
        input: Value,
        client: Option<&mut Client<'_>>,
    ) -> Result<(), String> {
        let effects = self.call(caller, address, vec![input])?;
        self.carry_out(caller, effects, client)
    }

    fn call(
        &self,
        caller: Caller,
        address: &str,
        inputs: Vec<Value>,
    ) -> Result<Vec<Effect>, String> {
        let deadline = Instant::now() + HANDLER_BUDGET;
        effects::decode(&self.packages[caller.package].call_with(address, inputs, deadline)?)
    }

    fn resume(&self, caller: Caller, next: &Next, answer: Value) -> Result<Vec<Effect>, String> {
        let state = Value::Str(next.state.clone());
        self.call(caller, &next.address, vec![state, answer])
    }

    /// Perform `effects` in order, up to the first that is refused. What
    /// follows an answer takes the place of its request. A command waits
    /// for every answer. Any other handler leaves the slow ones to
    /// [`Self::start`].
    fn carry_out(
        &self,
        caller: Caller,
        effects: Vec<Effect>,
        mut client: Option<&mut Client<'_>>,
    ) -> Result<(), String> {
        let mut effects = VecDeque::from(effects);
        let mut requests = 0;
        while let Some(effect) = effects.pop_front() {
            let (request, next) = match effect {
                Effect::Request { request, next } => (request, next),
                Effect::Offer(offer) => {
                    if let Some(client) = client.as_deref_mut() {
                        client.offers.push(offer);
                    }
                    continue;
                }
                effect => {
                    let reply = client.as_deref_mut().map(|client| &mut client.reply);
                    self.perform(caller, effect, reply)?;
                    continue;
                }
            };
            self.allow(caller, &request)?;
            if client.is_none() && request.is_slow() {
                self.start(caller, request, next)?;
                continue;
            }
            requests += 1;
            if requests > REQUESTS {
                return Err(format!("it asked for more than {REQUESTS} answers"));
            }
            let answer = match request {
                Request::Dialog { kind, payload } => match client.as_deref() {
                    Some(client) => dialog_answer((client.show)(kind, payload)?),
                    None => return Err("ask: only a command can open a dialog".to_owned()),
                },
                request if request.is_slow() => self.outside(caller)?.answer(request),
                request => self.answer(caller, &request)?,
            };
            for effect in self.resume(caller, &next, answer)?.into_iter().rev() {
                effects.push_front(effect);
            }
        }
        Ok(())
    }

    /// Whether the package may make `request`.
    fn allow(&self, caller: Caller, request: &Request) -> Result<(), String> {
        match request {
            Request::Http(http) => {
                let host = http.url.host_str().unwrap_or_default();
                let granted = &self.packages[caller.package].registration().capabilities;
                if granted.contains(&Capability::Net("*".to_owned())) {
                    return Ok(());
                }
                self.require(caller, "http", &Capability::Net(host.to_owned()))
            }
            Request::Env(name) => self.require(caller, "read_env", &Capability::Env(name.clone())),
            Request::Run(run) => self.require(caller, "run", &Capability::Run(run.program.clone())),
            _ => Ok(()),
        }
    }

    /// Answer a request that takes no time worth mentioning.
    fn answer(&self, caller: Caller, request: &Request) -> Result<Value, String> {
        let json = |json: Json| Value::Str(json.to_string());
        Ok(match request {
            Request::Options => {
                let store = lock(&self.options.store);
                let values = OPTIONS.iter().filter_map(|option| {
                    let value = store.get(option.name)?;
                    Some((option.name.to_owned(), option_to_json(value)))
                });
                json(Json::Object(values.collect()))
            }
            Request::Themes => {
                let themes = self.options.themes.as_ref();
                json(
                    themes
                        .map(|themes| themes.names())
                        .unwrap_or_default()
                        .into(),
                )
            }
            Request::Highlight(group) => {
                let style = lock(&self.options.highlights).resolve(group);
                json(serde_json::json!(style))
            }
            Request::Session(SessionAction::ReadUsage) => {
                let usage = self.session(caller, &SessionAction::ReadUsage)?;
                let usage: SessionUsage =
                    serde_json::from_str(&usage).map_err(|err| err.to_string())?;
                stav::to_value(&usage).map_err(|err| err.to_string())?
            }
            Request::Session(action) => Value::Str(self.session(caller, action)?),
            Request::Env(name) => match self.environment(caller).var(name) {
                Some(value) => Value::Str(value.to_string_lossy().into_owned()),
                None => Value::None,
            },
            Request::Store => texts(store::load(&self.store(caller)?)?),
            Request::SessionStore => {
                let package = self.owner(caller);
                let kept = self.session(caller, &SessionAction::ReadKept { package })?;
                texts(serde_json::from_str(&kept).map_err(|e| e.to_string())?)
            }
            Request::Clock => {
                let now = chrono::Local::now();
                Value::Struct {
                    name: "Clock".to_owned(),
                    fields: vec![
                        ("unix_ms".to_owned(), Value::Int(now.timestamp_millis())),
                        (
                            "local".to_owned(),
                            Value::Str(now.to_rfc3339_opts(chrono::SecondsFormat::Secs, false)),
                        ),
                    ],
                }
            }
            Request::Dialog { .. } | Request::File(_) | Request::Http(_) | Request::Run(_) => {
                return Err("it cannot be answered here".to_owned());
            }
        })
    }

    /// Answer a slow request on a thread of its own, and queue what
    /// comes back.
    fn start(&self, caller: Caller, request: Request, next: Next) -> Result<(), String> {
        let outside = self.outside(caller)?;
        {
            let mut state = lock(&self.state);
            if state.running >= RUNNING {
                return Err(format!(
                    "more than {RUNNING} files, servers and programs are busy"
                ));
            }
            state.running += 1;
        }
        let host = self.me.upgrade().ok_or("the package is gone")?;
        let started = thread::Builder::new()
            .name("kage-package-io".to_owned())
            .spawn(move || {
                let value = outside.answer(request);
                host.answered(Answer {
                    caller,
                    next,
                    value,
                });
            });
        if let Err(error) = started {
            lock(&self.state).running -= 1;
            return Err(error.to_string());
        }
        Ok(())
    }

    fn outside(&self, caller: Caller) -> Result<Outside, String> {
        let workdir = self.paths.project.clone();
        let granted = &self.packages[caller.package].registration().capabilities;
        let kept: Vec<_> = granted
            .iter()
            .filter_map(|capability| match capability {
                Capability::Env(name) => Some(name.as_str()),
                _ => None,
            })
            .collect();
        Ok(Outside {
            workdir: workdir.ok_or("no project is open")?,
            environment: self.environment(caller).without(&self.hidden_env, &kept),
            stop: Arc::clone(&self.common[caller.package].stop),
        })
    }

    /// The environment of the caller's session, or kage's own.
    fn environment(&self, caller: Caller) -> Environment {
        let sessions = lock(&self.sessions);
        match (sessions.as_ref(), caller.session) {
            (Some(sessions), Some(session)) => sessions.environment(session),
            _ => Environment::inherit(),
        }
    }

    /// The file the caller's package keeps its values in.
    fn store(&self, caller: Caller) -> Result<PathBuf, String> {
        let dir = self.paths.stores.as_ref();
        let owner = &self.packages[caller.package].registration().owner;
        dir.map(|dir| dir.join(format!("{owner}.stav")))
            .ok_or_else(|| "packages keep no values here".to_owned())
    }

    fn perform(
        &self,
        caller: Caller,
        effect: Effect,
        reply: Option<&mut CommandReply>,
    ) -> Result<(), String> {
        match effect {
            Effect::Insert(text) => {
                self.require(caller, "insert", &Capability::DraftInsert)?;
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
            Effect::Request { .. } | Effect::Offer(_) => {
                return Err("it has no answer here".to_owned());
            }
            Effect::Badge(_) => {
                self.require(caller, "badge", &Capability::SessionStatus)?;
                self.last(caller, effect)?;
            }
            Effect::Note(_)
            | Effect::Arm(_)
            | Effect::Cancel(_)
            | Effect::SetOption { .. }
            | Effect::Highlight { .. } => self.last(caller, effect)?,
            Effect::Emit(emit) => self.emit(caller, emit)?,
            Effect::Session(action) => {
                self.session(caller, &action)?;
            }
            Effect::Slot { .. } => {
                self.require(caller, "a slot", &Capability::SessionStatus)?;
                self.last(caller, effect)?;
            }
            Effect::Store { name, value } => store::set(&self.store(caller)?, &name, value)?,
            Effect::Keep { name, value } => {
                let package = self.owner(caller);
                let action = SessionAction::Keep {
                    package,
                    name,
                    value,
                };
                self.session(caller, &action)?;
            }
            Effect::TurnField { name, text } => {
                self.require(caller, "turn_field", &Capability::SessionStatus)?;
                let package = self.owner(caller);
                let field = TurnField {
                    package,
                    name,
                    text,
                };
                let prompt = caller.prompt;
                self.session(caller, &SessionAction::TurnField { prompt, field })?;
            }
            Effect::WriteFile { path, text } => {
                self.require(caller, "write_file", &Capability::FsWrite)?;
                self.outside(caller)?.write_file(&path, &text)?;
            }
            Effect::RestartMcp(_) => {
                self.require(caller, "restart_mcp", &Capability::Mcp)?;
                self.last(caller, effect)?;
            }
        }
        Ok(())
    }

    fn require(&self, caller: Caller, effect: &str, needed: &Capability) -> Result<(), String> {
        let registration = self.packages[caller.package].registration();
        if registration.capabilities.contains(needed) {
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
        if state.ends.is_some() {
            return Ok(());
        }
        state.armed += 1;
        let id = state.armed;
        state.timers.insert(
            (caller.package, arm.key.clone()),
            Timer {
                arm,
                id,
                session: caller.session,
                prompt: caller.prompt,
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
            self.require(caller, &format!("emit `{event}`"), &Capability::Context)?;
        }
        self.enqueue(Event {
            matched: (!emit.matched.is_empty()).then_some(emit.matched),
            payload: Json::String(emit.payload),
            session: caller.session,
            prompt: caller.prompt,
            emitter: Some(self.packages[caller.package].registration().owner.clone()),
            depth: caller.depth + 1,
            name: emit.event,
        });
        Ok(())
    }

    /// The name of the caller's package.
    fn owner(&self, caller: Caller) -> String {
        self.packages[caller.package].registration().owner.clone()
    }

    /// Change a session, or read one.
    fn session(&self, caller: Caller, action: &SessionAction) -> Result<String, String> {
        if requires_session_write(action) {
            self.require(caller, action.kind(), &Capability::SessionWrite)?;
        }
        session_effects::validate(action)?;
        let sessions = lock(&self.sessions);
        let (Some(sessions), Some(session)) = (sessions.as_ref(), caller.session) else {
            return Err(format!("{}: no session is open", action.kind()));
        };
        sessions.perform(session, action)
    }

    /// The handlers of `event` in run order, with the ones that run
    /// once taken out of the registry.
    fn entries(&self, event: &str, matched: Option<&str>) -> Vec<HookEntry> {
        let mut entries = lock(&self.hooks).begin(event, matched);
        entries.retain(|entry| {
            let package = || self.package(&entry.provenance.owner);
            !entry.once || package().is_none_or(|package| self.common[package].spend(&entry.id))
        });
        entries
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

impl Request {
    /// Whether the answer may take a while.
    fn is_slow(&self) -> bool {
        matches!(self, Self::File(_) | Self::Http(_) | Self::Run(_))
    }
}

impl Outside {
    fn answer(&self, request: Request) -> Value {
        match request {
            Request::File(path) => self.read_file(&path),
            Request::Http(http) => outside::http(http),
            Request::Run(program) => self.run(program),
            _ => failed("FileReply", "it is not outside kage".to_owned()),
        }
    }
}

/// The texts by name, as a handler receives them.
fn texts(values: BTreeMap<String, String>) -> Value {
    let values = values
        .into_iter()
        .map(|(name, text)| (name, Value::Str(text)));
    Value::Map(values.collect())
}

/// What a dialog's `next` receives.
fn dialog_answer(answer: Option<Json>) -> Value {
    match answer {
        Some(Json::String(text)) => Value::Str(text),
        Some(Json::Bool(true)) => Value::Str("yes".to_owned()),
        _ => Value::None,
    }
}

fn log(sink: &SharedHostLog, package: &str, error: &str) {
    lock(sink).log(LogLevel::Error, &format!("package `{package}`: {error}"));
}

/// What a package declares in `kage.plugin.stav`. `None` until everything
/// it asks for is granted, and when the declaration has a mistake.
#[must_use]
pub fn declared(source: &PackageSource) -> Option<Descriptor> {
    let (descriptor, _) = inspect(&source.dir, &source.name).ok()?;
    let granted = descriptor
        .requests
        .iter()
        .all(|r| source.grants.contains(r));
    granted.then_some(descriptor)
}

/// Check that a package would load, without running it.
///
/// # Errors
///
/// Returns what is wrong with it, or the grants it lacks.
pub fn check(source: &PackageSource) -> Result<(), String> {
    prepare(source, None).map(drop)
}

/// Check one package against what it was granted.
///
/// Returns `before` when it is the version on disk.
fn prepare(
    source: &PackageSource,
    before: Option<&Arc<Prepared>>,
) -> Result<Arc<Prepared>, String> {
    let dir = source.dir.canonicalize().map_err(|e| e.to_string())?;
    let (descriptor, revision) = inspect(&dir, &source.name).map_err(|e| e.to_string())?;
    let missing: Vec<String> = descriptor
        .requests
        .iter()
        .filter(|request| !source.grants.contains(request))
        .map(Capability::name)
        .collect();
    if !missing.is_empty() {
        return Err(format!(
            "not loaded, because it needs {}. Run `kage plugin grant {}`",
            missing.join(", "),
            source.name
        ));
    }
    if let Some(before) = before
        && before.registration().revision == revision
    {
        return Ok(Arc::clone(before));
    }
    let grants: Vec<Capability> = descriptor.requests.iter().cloned().collect();
    let consent = ConsentV1 {
        root: &dir,
        owner: &source.name,
        revision,
        grants: &grants,
    };
    Prepared::new(&consent, &[])
        .map(Arc::new)
        .map_err(|e| e.to_string())
}

/// Merge `package` over the loaded `packages`, or nothing when it takes
/// the name of a tool or any part of it is refused.
fn admit(
    registry: &SharedRegistry,
    hooks: &SharedHookRegistry,
    packages: &[Arc<Prepared>],
    package: &Prepared,
    leader: &str,
) -> Result<(), String> {
    let taken = package.registration().tools.iter().find(|tool| {
        let mut declared = packages.iter().flat_map(|p| &p.registration().tools);
        declared.any(|other| other.name == tool.name)
    });
    if let Some(tool) = taken {
        return Err(format!("another package has the tool `{}`", tool.name));
    }
    merge(registry, hooks, package, packages.len() as u64 + 1, leader)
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

mod handover;
mod outside;
mod process;
mod store;
pub(crate) mod tools;

#[cfg(test)]
mod tests;
