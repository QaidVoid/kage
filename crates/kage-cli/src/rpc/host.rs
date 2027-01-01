//! The shared engine and session setup behind every `kage rpc` and
//! `kage serve` connection.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::io::BufRead;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex, OnceLock, RwLock};
use std::thread;
use std::time::Duration;

use kage_acp::acp::SessionConfigSelectOption;
use kage_acp::agent::serve_agent;
use kage_core::ThinkingLevel;
use kage_core::config::files::with_imports;
use kage_core::config::{Config, McpServer as McpSpec};
use kage_core::environment::Environment;
use kage_core::permissions::PermissionMode;
use kage_core::protocol::{
    Command, CommandId, CommandKind, Envelope, Event, HostEvent, PermissionDecision, SessionId,
};
use kage_core::sync::lock;
use kage_core::trust;
use kage_core::{LoopEvent, Role};
use kage_jsonrpc::RpcError;
use kage_loop::{AgentContext, LoopConfig};
use kage_plugin::{
    LogLevel, PluginRuntime, SharedHostLog, default_host_log, session_plugins::SessionPlugins,
};
use kage_provider::ProviderRegistry;

use super::news::News;
use super::options::{Settings, choice};
use super::projects::Projects;
use super::{
    CliAcpAgent,
    live::{AskRef, Live},
};
use crate::engine::{AgentSetup, Background, Engine, SessionSpec, WithMediaTools as _};
use crate::permissions::PermissionGate;

/// How long an ask may hold a host after its last client left.
pub(crate) const ASK_HOLD: Duration = Duration::from_secs(12 * 60 * 60);

/// Builds the engine session for a client session from the providers
/// in effect, its id, working directory, model, the MCP servers the
/// client passed, the environment its processes start with, the
/// session plugins the connection brings, which replace the project's
/// when present, and the client's own system role, which replaces the
/// host's when given. The caller fills in the history and recorder,
/// and applies the rest of the connection's settings.
/// Each open session's renamed tools: advertised name to real name.
pub(super) type SessionAliases = Arc<Mutex<HashMap<SessionId, Arc<BTreeMap<String, String>>>>>;

pub(crate) type SpecBuilder = Box<
    dyn Fn(
            &ProviderRegistry,
            SessionId,
            &str,
            &str,
            BTreeMap<String, McpSpec>,
            &Environment,
            Option<&str>,
        ) -> Result<(SessionSpec, Option<Arc<kage_plugin::PluginRuntime>>), RpcError>
        + Send
        + Sync,
>;

/// A session open in the engine, with what a connection attaching to it
/// needs.
pub(super) struct Open {
    /// What the session's config options last showed.
    pub(super) settings: Settings,
    /// Whether the session records to its file.
    pub(super) recorded: bool,
}

/// How long one native write may wait for a slow client.
#[cfg(unix)]
const NATIVE_WRITE_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(30);

/// Inbound lines as large as the generic transport accepts, with fewer queued
/// so the reader's memory stays within the native peer's budget.
#[cfg(unix)]
const NATIVE_LIMITS: kage_jsonrpc::unix_peer::ReadLimits = kage_jsonrpc::unix_peer::ReadLimits {
    max_line_bytes: 8 * 1024 * 1024,
    inbound_capacity: 2,
};

/// How long serving waits for its last output to reach the client.
#[cfg(unix)]
const NATIVE_DRAIN: std::time::Duration = std::time::Duration::from_secs(5);

/// How long [`Host::wait_closed`] waits.
const CLOSE_WAIT: Duration = Duration::from_secs(5);

/// A writer that reports when the pump is done with it.
#[cfg(unix)]
struct DoneOnDrop<W>(W, Option<std::sync::mpsc::Sender<()>>);

#[cfg(unix)]
impl<W: std::io::Write> std::io::Write for DoneOnDrop<W> {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        self.0.write(bytes)
    }

    fn flush(&mut self) -> std::io::Result<()> {
        self.0.flush()
    }
}

#[cfg(unix)]
impl<W> Drop for DoneOnDrop<W> {
    fn drop(&mut self) {
        if let Some(done) = self.1.take() {
            let _ = done.send(());
        }
    }
}

/// The providers, model choices, and defaults published by one host reload.
#[derive(Clone)]
pub(crate) struct ProviderSnapshot {
    /// The providers available to run models.
    pub(crate) registry: Arc<ProviderRegistry>,
    /// The model choices those providers advertise.
    pub(crate) models: Arc<[SessionConfigSelectOption]>,
    /// The model new sessions use without an explicit choice.
    pub(crate) default_model: String,
    /// The permission mode new sessions start in, without a project's
    /// own.
    pub(crate) mode: PermissionMode,
    /// The thinking level new sessions start with, without a project's
    /// own.
    pub(crate) thinking: Option<ThinkingLevel>,
}

/// One engine with the shared setup of [`CliAcpAgent`], behind every
/// connection served on the host.
pub(crate) struct Host {
    pub(super) engine: Engine,
    pub(super) external: Mutex<HashMap<String, Arc<super::external::External>>>,
    /// Capacity for external agent processes, held until cleanup finishes.
    pub(super) lifecycles: super::external::Lifecycles,
    /// External sessions being restored, so one starts only one process.
    pub(super) restoring: Mutex<std::collections::HashSet<String>>,
    /// The providers in effect, replaced when the config's change.
    providers: RwLock<Arc<ProviderSnapshot>>,
    model_override: Mutex<Option<String>>,
    /// The permission mode the process was started with.
    mode_override: Mutex<Option<PermissionMode>>,
    pub(super) sessions: PathBuf,
    pub(super) spec: SpecBuilder,
    /// The model choices `registry` offers, shared with every
    /// connection so a reload reaches the updates they send.
    models: Arc<RwLock<Arc<[SessionConfigSelectOption]>>>,
    /// Tells every connected kage client what changed.
    pub(super) news: News,
    /// Held across a reload of the providers, so two at once cannot
    /// leave the older build in effect.
    reloading: Mutex<()>,
    /// Advertised name to real name for the tools each open session
    /// renamed, by `tools.rename` in its project or by its plugins,
    /// for the bridges' card titles and kind hints.
    pub(super) aliases: SessionAliases,
    /// Live engine state one subscriber folds envelopes into: the turn
    /// in flight, open asks, the agent tree, prompt owners, and what a
    /// session's attachments allow closing.
    pub(super) live: Arc<Mutex<Live>>,
    /// Signalled after each session [`Self::live`] forgets because the
    /// engine closed it.
    closed: Condvar,
    /// Sessions open in the engine, so a load from another connection
    /// attaches to the live session instead of reopening its file.
    open: Arc<Mutex<HashMap<SessionId, Open>>>,
    /// The workdir of every launched session, so `_kage/fs` can confine
    /// its paths per session.
    pub(super) workdirs: Arc<Mutex<HashMap<SessionId, PathBuf>>>,
    /// The plugin runtime of every launched session that has one, so a
    /// client's plugin command runs where its session's hooks do.
    runtimes: Arc<Mutex<HashMap<SessionId, Arc<kage_plugin::PluginRuntime>>>>,
    /// The id the next connection gets.
    next_connection: AtomicU64,
    /// The id the next command a request waits on gets.
    next_command: AtomicU64,
    /// The launch token of the session each id was last launched as,
    /// so a close report names the exact launch whose bookkeeping it
    /// may drop. Entries are removed when that close is consumed, so
    /// the map only ever holds hosted sessions.
    pub(super) instances: Arc<Mutex<HashMap<SessionId, u64>>>,
    /// The launch token the next launch gets.
    next_instance: AtomicU64,
    /// The plugin runtime of each project, when the host loads plugins.
    projects: OnceLock<Arc<Projects>>,
    /// The system prompt role sessions start with.
    system_role: Mutex<String>,
    sink: SharedHostLog,
}

impl Host {
    /// The host every connection is served on, with the credential and
    /// model checks the subcommand ran before serving. The error is
    /// ready for the caller's `kage: ` line; the caller adds its own
    /// subcommand prefix. With a `mode`, every session starts in it
    /// instead of the configured one.
    pub(crate) fn start(
        model_override: Option<&str>,
        system_role: &str,
        mode: Option<PermissionMode>,
    ) -> Result<Arc<Self>, String> {
        Self::start_with_log(model_override, system_role, mode, default_host_log())
    }

    /// Starts a host whose plugin runtimes and diagnostics use `sink`,
    /// including provider reloads and project sessions.
    ///
    /// # Errors
    ///
    /// Returns an error when providers cannot be configured, the selected
    /// model cannot be resolved, or the sessions directory cannot be found.
    pub(crate) fn start_with_log(
        model_override: Option<&str>,
        system_role: &str,
        mode: Option<PermissionMode>,
        sink: SharedHostLog,
    ) -> Result<Arc<Self>, String> {
        let registry = crate::providers::build_provider_registry_with_log(&sink)?;
        let default_model =
            model_override.map_or_else(|| crate::default_model(&registry), str::to_owned);
        if crate::has_usable_provider(&registry) {
            registry
                .resolve(&default_model)
                .map_err(|e| format!("cannot resolve model {default_model}: {e}"))?;
        } else {
            // A headless entry point starts anyway: a GUI or editor
            // client connects, saves a key through `_kage/auth/set`,
            // and the reloaded providers resolve. Terminal users get
            // the hint here; runs fail with the same hint per prompt.
            lock(&sink).log(
                LogLevel::Warn,
                "no provider credentials found; add one with `kage auth login` or an API-key env var",
            );
        }
        let sessions = crate::sessions_dir()?;
        let registry = Arc::new(registry);
        let projects = Arc::new(Projects::with_log(Arc::clone(&sink)));
        let spec: SpecBuilder = {
            let system_role = system_role.to_owned();
            let projects = Arc::clone(&projects);
            Box::new(
                move |registry: &ProviderRegistry,
                      id,
                      cwd: &str,
                      model: &str,
                      servers,
                      env,
                      client_system| {
                    let (mut spec, runtime) = session_spec(
                        registry,
                        &system_role,
                        id,
                        cwd,
                        model,
                        servers,
                        env,
                        &projects,
                        client_system,
                    )?;
                    if let Some(mode) = mode {
                        spec.gate.start_in(mode);
                    }
                    Ok((spec, runtime))
                },
            )
        };
        let host = Self::new_with_log(registry, default_model, sessions, spec, sink);
        *lock(&host.model_override) = model_override.map(str::to_owned);
        *lock(&host.mode_override) = mode;
        {
            let mut providers = host
                .providers
                .write()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            Arc::make_mut(&mut providers).mode = crate::permissions::starting_mode(mode);
        }
        projects.attach_engine(host.engine.commander());
        let _ = host.projects.set(projects);
        system_role.clone_into(&mut lock(&host.system_role));
        host.watch_config();
        Ok(host)
    }

    /// Follows edits to the user configuration and to the project
    /// configuration of each open session, on a thread that ends with
    /// the host.
    fn watch_config(self: &Arc<Self>) {
        let host = Arc::downgrade(self);
        let mut stamps = crate::config_watch::Stamps::default();
        stamps.changed(&self.config_files());
        let spawned = thread::Builder::new()
            .name("kage-config-watch".to_owned())
            .spawn(move || {
                loop {
                    thread::sleep(crate::config_watch::POLL);
                    let Some(host) = host.upgrade() else {
                        return;
                    };
                    let changed = stamps.changed(&host.config_files());
                    let moved = host.follow_plugins();
                    if !changed.is_empty() {
                        host.config_changed(&changed);
                    }
                    for (id, workdir) in moved {
                        if let Some(servers) = crate::mcp::configured_servers(&workdir) {
                            host.engine.commander().sync_mcp(id, servers);
                        }
                    }
                }
            });
        if let Err(e) = spawned {
            lock(&self.sink).log(
                LogLevel::Warn,
                &format!("cannot watch the configuration: {e}"),
            );
        }
    }

    /// Moves every open session to the plugins its project has now, when
    /// they changed, and tells it which ones do not load any more. The
    /// engine switches between two runs. Returns the sessions it moved,
    /// whose packages may bring other MCP servers now.
    pub(super) fn follow_plugins(&self) -> Vec<(SessionId, PathBuf)> {
        let Some(projects) = self.projects.get() else {
            return Vec::new();
        };
        let mut moved = Vec::new();
        let sessions: Vec<(SessionId, PathBuf)> = lock(&self.workdirs)
            .iter()
            .map(|(id, workdir)| (*id, workdir.clone()))
            .collect();
        for (id, workdir) in sessions {
            let current = projects.get(&workdir);
            let instances = lock(&self.instances);
            if !instances.contains_key(&id) {
                continue;
            }
            let held = self.session_runtime(id);
            if held.as_ref().map(Arc::as_ptr) == current.as_ref().map(Arc::as_ptr) {
                continue;
            }
            let plugins = current.clone().map(|rt| rt as Arc<dyn SessionPlugins>);
            let renames = plugins.as_ref().map(|plugins| plugins.registered_renames());
            self.add_renames(id, &renames.unwrap_or_default());
            let known = held.as_deref().map(package_errors).unwrap_or_default();
            let errors = current.as_deref().map(package_errors).unwrap_or_default();
            match current {
                Some(runtime) => lock(&self.runtimes).insert(id, runtime),
                None => lock(&self.runtimes).remove(&id),
            };
            self.engine.commander().set_plugins(id, plugins);
            for error in errors.into_iter().filter(|error| !known.contains(error)) {
                self.engine.warn(id, error);
            }
            moved.push((id, workdir));
        }
        moved
    }

    /// The user configuration, the trust store, and the project
    /// configuration and the other files to trust in the directory of every
    /// open session.
    fn config_files(&self) -> Vec<PathBuf> {
        let workdirs: BTreeSet<PathBuf> = lock(&self.workdirs).values().cloned().collect();
        let mut files = Config::user_files();
        files.extend(trust::store_path());
        for workdir in workdirs {
            let project = with_imports(&Config::project_path(&workdir));
            for file in project.into_iter().chain(trust::project_files(&workdir)) {
                if !files.contains(&file) {
                    files.push(file);
                }
            }
        }
        files
    }

    /// Applies edited configuration `changed`: an edited user file
    /// reloads the providers, so a model it now names resolves, and each
    /// open session whose configuration or trust changed brings its MCP
    /// servers in line. The clients read their settings again, which tells
    /// them why when a user file is broken.
    fn config_changed(self: &Arc<Self>, changed: &[PathBuf]) {
        let user = Config::user_files()
            .iter()
            .any(|path| changed.contains(path));
        if user {
            match self.reload_providers() {
                Ok(()) => {
                    if Config::load_default_raw().is_ok_and(|config| config.models.auto_refresh) {
                        self.fetch_missing_lists();
                    }
                }
                Err(e) => {
                    self.log(LogLevel::Error, &format!("providers not reloaded: {e}"));
                    self.news.config();
                }
            }
        } else {
            self.news.config();
        }
        let trust = trust::store_path().is_ok_and(|path| changed.contains(&path));
        let sessions: Vec<(SessionId, PathBuf)> = lock(&self.workdirs)
            .iter()
            .map(|(id, workdir)| (*id, workdir.clone()))
            .collect();
        let commander = self.engine.commander();
        for (id, workdir) in sessions {
            let project = with_imports(&Config::project_path(&workdir));
            if !user && !trust && !project.iter().any(|file| changed.contains(file)) {
                continue;
            }
            if let Some(servers) = crate::mcp::configured_servers(&workdir) {
                commander.sync_mcp(id, servers);
            }
        }
    }

    /// The engine and shared setup every connection works through. The
    /// model list follows `registry`.
    #[cfg(test)]
    pub(crate) fn new(
        registry: Arc<ProviderRegistry>,
        default_model: String,
        sessions: PathBuf,
        spec: SpecBuilder,
    ) -> Arc<Self> {
        Self::new_with_log(registry, default_model, sessions, spec, default_host_log())
    }

    fn new_with_log(
        registry: Arc<ProviderRegistry>,
        default_model: String,
        sessions: PathBuf,
        spec: SpecBuilder,
        sink: SharedHostLog,
    ) -> Arc<Self> {
        let models = model_choices(&registry);
        let engine = Engine::start(Arc::clone(&registry));
        let live = Arc::new(Mutex::new(Live::new(engine.commander())));
        let host = Arc::new(Self {
            sink,
            engine,
            external: Mutex::default(),
            lifecycles: super::external::Lifecycles::new(super::external::MAX_SESSIONS),
            restoring: Mutex::default(),
            providers: RwLock::new(Arc::new(ProviderSnapshot {
                registry,
                models: Arc::clone(&models),
                default_model,
                mode: PermissionMode::default(),
                thinking: None,
            })),
            model_override: Mutex::default(),
            mode_override: Mutex::default(),
            sessions,
            spec,
            models: Arc::new(RwLock::new(models)),
            news: News::start(),
            reloading: Mutex::default(),
            aliases: Arc::default(),
            live,
            closed: Condvar::new(),
            open: Arc::default(),
            workdirs: Arc::default(),
            runtimes: Arc::default(),
            next_connection: AtomicU64::new(0),
            next_command: AtomicU64::new(0),
            next_instance: AtomicU64::new(0),
            instances: Arc::default(),
            projects: OnceLock::new(),
            system_role: Mutex::default(),
        });
        let of_host = Arc::downgrade(&host);
        host.engine.subscribe(Box::new(move |envelope| {
            if let Some(host) = of_host.upgrade() {
                host.observe(envelope);
            }
        }));
        let live = Arc::clone(&host.live);
        host.engine
            .subscribe(Box::new(move |envelope| lock(&live).observe(envelope)));
        host.prune_closed_sessions();
        host
    }

    /// Keeps the settings of the open sessions, and tells the clients when
    /// the list of recorded sessions shows something else. Agents are not
    /// in that list.
    fn observe(&self, envelope: &Envelope) {
        let mut open = lock(&self.open);
        let Some(open) = open.get_mut(&envelope.session) else {
            return;
        };
        match &envelope.event {
            Event::Host(HostEvent::StateChanged { state }) => {
                open.settings = Settings::from(state);
            }
            Event::Host(HostEvent::TitleChanged { .. } | HostEvent::RunEnded { .. }) => {
                self.news.sessions();
            }
            Event::Loop(LoopEvent::MessageAppended { message }) if message.role == Role::User => {
                self.news.sessions();
            }
            _ => {}
        }
    }

    /// Drops the bookkeeping of every hosted session the engine closed
    /// and clears its close-in-flight record, so its file may be
    /// deleted and the maps cannot grow with the sessions a long-lived
    /// host served. A report names the launch token its open carried;
    /// a report whose token no longer matches, or that names none, is
    /// stale: a newer launch replaced it, or the engine opened the
    /// session itself. The whole consumption happens under the
    /// instances lock, which [`Host::launch`] holds across its whole
    /// bookkeeping, so the two never interleave and a checked report
    /// can only remove the records of the launch it names. The stream
    /// ends when the engine stops.
    fn prune_closed_sessions(self: &Arc<Self>) {
        let closed = self.engine.closed_sessions();
        let host = Arc::clone(self);
        thread::Builder::new()
            .name("kage-host-prune".to_owned())
            .spawn(move || {
                for (id, instance) in closed {
                    let Some(instance) = instance else {
                        continue;
                    };
                    let mut instances = lock(&host.instances);
                    if instances.get(&id) != Some(&instance) {
                        continue;
                    }
                    instances.remove(&id);
                    lock(&host.open).remove(&id);
                    lock(&host.workdirs).remove(&id);
                    lock(&host.aliases).remove(&id);
                    lock(&host.runtimes).remove(&id);
                    lock(&host.live).closed(id);
                    host.closed.notify_all();
                }
            })
            .expect("the host prune thread");
    }

    /// The sink shared by the host's runtimes and background diagnostics.
    pub(super) fn sink(&self) -> SharedHostLog {
        Arc::clone(&self.sink)
    }

    /// Records a diagnostic through the host's configured sink.
    pub(super) fn log(&self, level: LogLevel, message: &str) {
        lock(&self.sink).log(level, message);
    }

    /// The providers, model choices, and default from the same reload.
    pub(crate) fn providers(&self) -> Arc<ProviderSnapshot> {
        Arc::clone(
            &self
                .providers
                .read()
                .unwrap_or_else(std::sync::PoisonError::into_inner),
        )
    }

    /// The providers in effect.
    pub(super) fn registry(&self) -> Arc<ProviderRegistry> {
        Arc::clone(&self.providers().registry)
    }

    /// The model choices shared with connection event bridges.
    pub(super) fn shared_models(&self) -> Arc<RwLock<Arc<[SessionConfigSelectOption]>>> {
        Arc::clone(&self.models)
    }

    /// The model choices the providers in effect offer.
    pub(super) fn models(&self) -> Arc<[SessionConfigSelectOption]> {
        Arc::clone(&self.providers().models)
    }

    /// Rebuilds the configured providers without fetching model lists.
    pub(crate) fn reload_providers(&self) -> Result<(), String> {
        let _reloading = lock(&self.reloading);
        let registry = crate::providers::build_provider_registry_with_log(&self.sink)?;
        let model_override = lock(&self.model_override);
        let default_model = model_override
            .as_deref()
            .map_or_else(|| crate::default_model(&registry), str::to_owned);
        let snapshot_model = default_model.clone();
        let registry = Arc::new(registry);
        let models = model_choices(&registry);
        let snapshot = Arc::new(ProviderSnapshot {
            registry: Arc::clone(&registry),
            models: Arc::clone(&models),
            default_model,
            mode: crate::permissions::starting_mode(*lock(&self.mode_override)),
            thinking: Config::load_default()
                .ok()
                .and_then(|config| startup_options(&config).1),
        });
        *self
            .providers
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = snapshot;
        *self
            .models
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = models;
        self.engine.commander().set_registry(registry);
        self.give_model(&snapshot_model);
        self.news.models();
        Ok(())
    }

    /// Puts the open sessions that have no model on `model`, as the ones
    /// started before the first provider was added.
    fn give_model(&self, model: &str) {
        if model.is_empty() {
            return;
        }
        let without: Vec<SessionId> = lock(&self.open)
            .iter()
            .filter(|(_, open)| open.settings.model.is_empty())
            .map(|(id, _)| *id)
            .collect();
        for session in without {
            let model = model.to_owned();
            self.engine
                .send(Command::to(session, CommandKind::SetModel { model }));
        }
    }

    /// Fetches, off the caller's thread, the model list of each custom
    /// provider with a `models_url` that has none cached yet, as one
    /// just saved or given its key, and reloads the providers when one
    /// arrived.
    pub(super) fn fetch_missing_lists(self: &Arc<Self>) {
        let host = Arc::downgrade(self);
        let _ = thread::Builder::new()
            .name("kage-fetch-models".to_owned())
            .spawn(move || {
                let Ok(mut config) = Config::load_default_raw() else {
                    return;
                };
                crate::packages::add_providers(&mut config);
                if crate::custom_models::fetch_missing(&config)
                    && let Some(host) = host.upgrade()
                {
                    let _ = host.reload_providers();
                }
            });
    }

    /// Serves one connection: a fresh agent on this host for `reader`
    /// and `writer`, sharing the engine with every other connection.
    pub(crate) fn serve<R, W>(self: Arc<Self>, reader: R, writer: W) -> Result<(), RpcError>
    where
        R: BufRead + Send + 'static,
        W: std::io::Write + Send + 'static,
    {
        self.serve_with(reader, writer, |_| {})
    }

    /// [`Host::serve`] for a client of this user on the local socket,
    /// whose `_kage/environment` the sessions it opens run tools with.
    #[cfg_attr(not(unix), allow(dead_code, reason = "the shared host is unix only"))]
    pub(crate) fn serve_local<R, W>(self: Arc<Self>, reader: R, writer: W) -> Result<(), RpcError>
    where
        R: BufRead + Send + 'static,
        W: std::io::Write + Send + 'static,
    {
        self.serve_with(reader, writer, CliAcpAgent::take_environment)
    }

    /// Serves one connection over the native transport, writing to `writer`
    /// through a pumped pipe.
    #[cfg(all(test, unix))]
    pub(super) fn serve_native<R, W>(self: Arc<Self>, reader: R, writer: W) -> Result<(), RpcError>
    where
        R: BufRead + Send + 'static,
        W: std::io::Write + Send + 'static,
    {
        self.serve_native_with(reader, writer, |_| {})
    }

    // Output still queued when serving ends gets a bounded time to drain.
    // A thread that keeps the peer alive past it must not hold up the caller.
    #[cfg(unix)]
    fn serve_native_with<R, W, P>(
        self: Arc<Self>,
        reader: R,
        writer: W,
        prepare: P,
    ) -> Result<(), RpcError>
    where
        R: BufRead + Send + 'static,
        W: std::io::Write + Send + 'static,
        P: FnOnce(&CliAcpAgent) + Send + 'static,
    {
        let (done, drained) = std::sync::mpsc::channel::<()>();
        let (fd, _pump) = super::native::pumped(DoneOnDrop(writer, Some(done)))
            .map_err(|e| RpcError::internal(format!("start native output: {e}")))?;
        let (peer, inbound, _reader) =
            kage_jsonrpc::unix_peer::connect_ordered_server_with_limits(reader, fd, NATIVE_LIMITS)
                .map_err(|e| RpcError::internal(format!("start native transport: {e}")))?;
        let served = kage_acp::agent::serve_agent_unix_connected(
            peer.clone(),
            &inbound,
            NATIVE_WRITE_TIMEOUT,
            |peer| {
                let agent = CliAcpAgent::new(Arc::clone(&self), peer);
                prepare(&agent);
                agent
            },
        );
        // Prompt workers may still hold the peer. Closing it ends the pump
        // once its queued lines are out.
        peer.shutdown();
        let _ = drained.recv_timeout(NATIVE_DRAIN);
        served
    }

    /// [`Host::serve`] with `prepare` run on the connection's agent
    /// before the first request arrives. The rpc tests open their
    /// standing session there.
    pub(super) fn serve_with<R, W, P>(
        self: Arc<Self>,
        reader: R,
        writer: W,
        prepare: P,
    ) -> Result<(), RpcError>
    where
        R: BufRead + Send + 'static,
        W: std::io::Write + Send + 'static,
        P: FnOnce(&CliAcpAgent) + Send + 'static,
    {
        #[cfg(unix)]
        if super::external::SUPPORTED {
            return self.serve_native_with(reader, writer, prepare);
        }
        serve_agent(reader, writer, |peer| {
            let agent = CliAcpAgent::new(Arc::clone(&self), peer);
            prepare(&agent);
            agent
        })
    }

    /// Hosts `spec` in the engine and records it open with `settings`,
    /// so a later load from another connection attaches to it. The
    /// opening connection counts as the session's first attachment.
    ///
    /// The launch hands the engine a fresh token and holds the
    /// instances lock across every step, the same lock the prune
    /// thread holds across a whole close-report consumption, so a
    /// report of an instance this launch replaced can never remove
    /// this launch's records, and a launch never installs into records
    /// a consumption is still removing. The lock is taken first and
    /// nothing else takes it while holding another, so the two
    /// critical sections share one order.
    pub(super) fn launch(
        &self,
        spec: SessionSpec,
        settings: Settings,
        runtime: Option<Arc<PluginRuntime>>,
        connection: u64,
    ) {
        let instance = self.next_instance.fetch_add(1, Ordering::Relaxed) + 1;
        let mut instances = lock(&self.instances);
        instances.insert(spec.id, instance);
        lock(&self.live).attach(spec.id, true, connection);
        let recorded = spec.recorder.is_some();
        lock(&self.open).insert(spec.id, Open { settings, recorded });
        lock(&self.workdirs).insert(spec.id, spec.cx.workdir.clone());
        let renames = spec
            .plugins
            .as_ref()
            .map(|plugins| plugins.registered_renames())
            .unwrap_or_default();
        self.store_aliases(spec.id, spec.tools.alias_map(), &renames);
        let id = spec.id;
        let errors = runtime.as_deref().map(package_errors);
        if let Some(runtime) = runtime {
            lock(&self.runtimes).insert(id, runtime);
        }
        self.engine.open_with_instance(spec, instance);
        for error in errors.into_iter().flatten() {
            self.engine.warn(id, error);
        }
    }

    /// Records the renamed tools of session `id`: the `config` renames
    /// its registry carries plus its plugins' `renames`.
    fn store_aliases(
        &self,
        id: SessionId,
        mut aliases: BTreeMap<String, String>,
        renames: &[(String, String)],
    ) {
        for (from, to) in renames {
            aliases.insert(to.clone(), from.clone());
        }
        if aliases.is_empty() {
            lock(&self.aliases).remove(&id);
        } else {
            lock(&self.aliases).insert(id, Arc::new(aliases));
        }
    }

    /// Adds the plugin `renames` to the renamed tools of session `id`.
    /// Those of earlier plugins stay, for the calls made under them.
    fn add_renames(&self, id: SessionId, renames: &[(String, String)]) {
        if renames.is_empty() {
            return;
        }
        let mut sessions = lock(&self.aliases);
        let aliases = Arc::make_mut(sessions.entry(id).or_default());
        aliases.extend(renames.iter().map(|(from, to)| (to.clone(), from.clone())));
    }

    /// The plugin runtime of the project at `workdir`, loading it when no
    /// session has.
    pub(super) fn project(&self, workdir: &std::path::Path) -> Option<Arc<PluginRuntime>> {
        self.projects.get()?.get(workdir)
    }

    /// Installs the project registry a test host loads runtimes from.
    #[cfg(test)]
    pub(super) fn set_projects_for_test(&self, projects: Projects) {
        assert!(self.projects.set(Arc::new(projects)).is_ok());
    }

    /// The plugin runtime of the session `id`.
    pub(super) fn session_runtime(&self, id: SessionId) -> Option<Arc<kage_plugin::PluginRuntime>> {
        lock(&self.runtimes).get(&id).cloned()
    }

    /// Drop unused project runtimes and terminated external sessions.
    pub(crate) fn prune_projects(&self) {
        self.prune_external_sessions();
        if let Some(projects) = self.projects.get() {
            projects.prune();
        }
    }

    /// Release host entries whose upstream process has terminated.
    pub(super) fn prune_external_sessions(&self) {
        lock(&self.external).retain(|_, session| !session.is_closed());
    }

    /// A fresh id for a command a request waits on.
    pub(super) fn command_id(&self) -> CommandId {
        CommandId(self.next_command.fetch_add(1, Ordering::Relaxed))
    }

    /// Waits for the engine to finish closing `id`, for a few seconds at
    /// most. A session nobody asked to close is not waited for.
    pub(super) fn wait_closed(&self, id: SessionId) {
        let closing = |live: &mut Live| live.is_closing(id);
        drop(
            self.closed
                .wait_timeout_while(lock(&self.live), CLOSE_WAIT, closing),
        );
    }

    /// The workdir a session was launched with, the root `_kage/fs`
    /// confines its paths to.
    pub(super) fn workdir(&self, id: SessionId) -> Option<PathBuf> {
        lock(&self.workdirs).get(&id).cloned()
    }

    /// The settings of a session another connection has open, so the
    /// caller attaches to it instead of reopening its file. A session
    /// a close was just sent for reads as unopened.
    pub(super) fn open_settings(&self, id: SessionId) -> Option<Settings> {
        if lock(&self.live).is_closing(id) {
            return None;
        }
        lock(&self.open).get(&id).map(|open| open.settings.clone())
    }

    /// Whether the open session `id` records to its file, or `None` when
    /// the host does not run it or is closing it.
    pub(super) fn records(&self, id: SessionId) -> Option<bool> {
        if lock(&self.live).is_closing(id) {
            return None;
        }
        lock(&self.open).get(&id).map(|open| open.recorded)
    }

    /// Counts a connection's attachment to `id`. A fresh open follows
    /// a close of the same session file, so Live drops stale state.
    #[cfg(test)]
    pub(super) fn attach(&self, id: SessionId, fresh: bool, connection: u64) {
        lock(&self.live).attach(id, fresh, connection);
    }

    /// Records that a connection released `id`, closing the session
    /// when it was the last attachment and the session is idle.
    pub(super) fn release(&self, id: SessionId, connection: u64) {
        lock(&self.live).release(id, connection);
    }

    /// Whether some connection still holds `session` or the session its
    /// agent tree hangs under.
    pub(super) fn held(&self, session: SessionId) -> bool {
        lock(&self.live).held(session)
    }

    /// Declines the asks of sessions whose ask-hold window started at
    /// least `cap` ago: a permission ask is denied, a question ask is
    /// answered with no answers. An ask nobody can answer then stops
    /// holding the session and the host after the cap.
    pub(crate) fn decline_expired_asks(&self, cap: Duration) {
        let expired = lock(&self.live).take_expired_asks(cap);
        for ask in expired {
            self.decline(&ask);
        }
    }

    /// Declines every open ask under `root`: a permission ask is
    /// denied, a question ask is answered with no answers. Sent once no
    /// connection is left to answer, so runs parked on an ask go on
    /// instead of waiting for a client that is gone.
    pub(super) fn decline_asks_under(&self, root: SessionId) {
        let asks = lock(&self.live).asks_under(root);
        for ask in asks {
            self.decline(&ask);
        }
    }

    fn decline(&self, ask: &AskRef) {
        let kind = if ask.question {
            CommandKind::AnswerQuestion {
                request_id: ask.request_id,
                answers: None,
            }
        } else {
            CommandKind::ResolvePermission {
                request_id: ask.request_id,
                decision: PermissionDecision::Deny,
            }
        };
        self.engine.send(Command::to(ask.session, kind));
    }

    /// The next connection's id on this host.
    pub(super) fn next_connection(&self) -> u64 {
        self.next_connection.fetch_add(1, Ordering::Relaxed)
    }

    /// Whether a run, an agent, or an ask is in flight, so the shared host
    /// must not exit for being idle.
    #[cfg_attr(not(unix), allow(dead_code, reason = "the shared host is unix only"))]
    pub(crate) fn busy(&self) -> bool {
        lock(&self.live).busy()
    }

    /// Cancels every run. The dispatcher stops once each session is
    /// idle, which closes the session files; the caller gives it a
    /// moment before the process exits.
    pub(crate) fn shutdown(&self) {
        self.engine.send(Command::active(CommandKind::Shutdown));
    }

    /// Records `connection` as the owner of `id`'s running prompt, or
    /// returns false when another connection owns it or an ancestor.
    pub(super) fn claim_prompt(&self, id: SessionId, connection: u64) -> bool {
        lock(&self.live).claim_prompt(id, connection)
    }

    /// Forgets every prompt `connection` owns, after it disconnected.
    pub(super) fn release_prompts_of(&self, connection: u64) {
        lock(&self.live).release_prompts_of(connection);
    }
}

/// The model choices `registry` offers a client.
fn model_choices(registry: &ProviderRegistry) -> Arc<[SessionConfigSelectOption]> {
    crate::tui::available_model_items(registry, "")
        .into_iter()
        .map(|item| choice(&item.value, &item.label, item.group.as_deref()))
        .collect()
}

/// The loop settings and the thinking level `config` gives a session,
/// through the option store's validation, so an out-of-range one keeps its
/// default.
fn startup_options(config: &Config) -> (LoopConfig, Option<ThinkingLevel>) {
    let (store, _) = kage_core::options::OptionStore::from_config(config);
    let (loop_cfg, thinking) = crate::tui::startup_options(&Arc::new(Mutex::new(store)));
    let loop_cfg = LoopConfig {
        parallel_tools: false,
        output: config.tools.output,
        ..loop_cfg
    };
    (loop_cfg, thinking)
}

/// The project this process was started in. A host the clients share runs
/// in `/`, which is no project.
pub(super) fn project_dir() -> Option<PathBuf> {
    std::env::current_dir()
        .ok()
        .filter(|dir| dir.parent().is_some())
}

/// Everything an engine session for `cwd` on `model` runs with, including
/// the client's MCP `servers` and the plugin runtime of its project from
/// `projects`. Its shell commands, stdio servers and plugin processes start
/// with `env`. The caller fills in the history and recorder.
#[expect(
    clippy::too_many_arguments,
    reason = "each is one input of the session the client asked for"
)]
fn session_spec(
    registry: &ProviderRegistry,
    system_role: &str,
    id: SessionId,
    cwd: &str,
    model: &str,
    servers: BTreeMap<String, McpSpec>,
    env: &Environment,
    projects: &Projects,
    client_system: Option<&str>,
) -> Result<(SessionSpec, Option<Arc<PluginRuntime>>), RpcError> {
    let workdir = if cwd.is_empty() {
        project_dir()
            .or_else(std::env::home_dir)
            .unwrap_or_else(|| PathBuf::from("."))
    } else {
        PathBuf::from(cwd)
    };
    let sink = projects.sink();
    crate::trust::warn_if_untrusted_with_log(&workdir, sink);
    let config = Config::load_layered(&workdir).map_err(|e| RpcError::internal(e.to_string()))?;
    let model = model.to_owned();
    // The client's own role replaces the host's; what the host adds to
    // it (skills, context) still follows.
    let system_role = client_system.unwrap_or(system_role);
    let runtime = projects.get(&workdir);
    let session_plugins = runtime.clone().map(|rt| rt as Arc<dyn SessionPlugins>);
    let skills = kage_plugin::Invocation::session(id)
        .scope(|| crate::load_skills_with_log(&workdir, session_plugins.as_deref(), sink));
    let shell = config
        .shell
        .program
        .clone()
        .or_else(|| env.var("SHELL")?.into_string().ok());
    let system_prompt = crate::runtime_env::build_system_prompt(
        system_role,
        &workdir,
        &model,
        &skills,
        shell.as_deref(),
    );
    let tools = kage_tools::configured_registry(&config.tools, &crate::packages::shell(&config))
        .with_media_tools_log(&config, sink);
    let aliases = tools.alias_map();
    let mcp = crate::mcp::unstarted_with(&workdir, servers, env.clone(), sink);
    let (defs, agent_errors) = crate::agents::load(&workdir);
    for err in agent_errors {
        lock(sink).log(LogLevel::Warn, &err);
    }
    let agents = AgentSetup::from_config(defs, &config, Background::Hold);
    config
        .permissions
        .validate()
        .map_err(|e| RpcError::internal(format!("permissions: {e}")))?;
    config
        .shell
        .validate()
        .map_err(|e| RpcError::internal(format!("shell: {e}")))?;
    let mut cx = AgentContext::new(model.clone(), &system_prompt).with_workdir(&workdir);
    cx.env = env.clone();
    cx.model_instructions = Arc::new(config.models.instructions.clone());
    let (loop_cfg, thinking) = startup_options(&config);
    cx.thinking_level = thinking;
    if let Some(window) = crate::runtime_env::context_window_for(registry, &model) {
        cx = cx.with_context_window(window);
    }
    let spec = SessionSpec {
        id,
        model,
        cx,
        initial_usage: None,
        recorder: None,
        tools,
        gate: PermissionGate::of(&config)
            .with_log(Arc::clone(sink))
            .with_aliases(aliases)
            .with_mcp_servers(mcp.server_names().map(str::to_owned).collect()),
        loop_cfg,
        plugins: session_plugins,
        mcp: Some(mcp),
        interactive: true,
        title: Some(crate::title::Style::of(&config.sessions)),
        has_title: false,
        swarm: false,
        agents: Some(agents),
        checkpoints: crate::checkpoints_dir(&config.sessions),
        shell: config.shell.program.clone(),
    };
    Ok((spec, runtime))
}

/// Why packages of `runtime` were left out, one message each.
fn package_errors(runtime: &PluginRuntime) -> Vec<String> {
    let packages = runtime.packages();
    packages.map_or_else(Vec::new, |packages| packages.errors().to_vec())
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use kage_core::permissions::PermissionsConfig;
    use kage_core::protocol::{Envelope, Question, QuestionOption, RequestId};
    use kage_provider::testing::MockProvider;

    use kage_tools::builtin_registry;

    use super::super::options::Settings;
    use super::*;

    const WAIT: Duration = Duration::from_secs(5);

    #[derive(Clone, Default)]
    struct RecordedLog(Arc<Mutex<Vec<(LogLevel, String)>>>);

    impl kage_plugin::HostLog for RecordedLog {
        fn notify(&mut self, message: &str) {
            self.log(LogLevel::Info, message);
        }

        fn log(&mut self, level: LogLevel, message: &str) {
            lock(&self.0).push((level, message.to_owned()));
        }
    }

    impl RecordedLog {
        fn sink(&self) -> SharedHostLog {
            Arc::new(Mutex::new(Box::new(self.clone())))
        }

        fn count(&self, text: &str) -> usize {
            lock(&self.0)
                .iter()
                .filter(|(_, message)| message.contains(text))
                .count()
        }
    }

    fn isolated_log_test(name: &str) -> bool {
        if std::env::var("KAGE_HOST_LOG_TEST").as_deref() == Ok(name) {
            return false;
        }
        let dir = tempfile::tempdir().unwrap();
        let output = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", name, "--nocapture"])
            .env_clear()
            .env("PATH", "/usr/bin:/bin")
            .env("HOME", dir.path())
            .env("XDG_CONFIG_HOME", dir.path().join("config"))
            .env("XDG_DATA_HOME", dir.path().join("data"))
            .env("XDG_STATE_HOME", dir.path().join("state"))
            .env("XDG_CACHE_HOME", dir.path().join("cache"))
            .env("KAGE_HOST_LOG_TEST", name)
            .current_dir(dir.path())
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "child failed:\n{}\n{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr),
        );
        assert!(String::from_utf8_lossy(&output.stdout).contains("1 passed"));
        assert!(
            output.stderr.is_empty(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        true
    }

    #[test]
    fn a_session_started_without_a_provider_works_once_there_is_one() {
        if isolated_log_test(
            "rpc::host::tests::a_session_started_without_a_provider_works_once_there_is_one",
        ) {
            return;
        }
        let log = RecordedLog::default();
        let host = Host::start_with_log(None, "test", None, log.sink()).unwrap();
        let cwd = std::env::current_dir().unwrap();
        let first = super::super::tests::connect(&host);
        let params = serde_json::json!({"cwd": cwd, "mcpServers": []});
        let opened = first.client.request("session/new", params).unwrap();
        let session = opened["sessionId"].as_str().unwrap().to_owned();
        let model = |options: &serde_json::Value| {
            let options = options["configOptions"].as_array().unwrap().iter();
            let mut model = options.filter(|option| option["id"] == "model");
            model.next().unwrap().clone()
        };
        assert_eq!(
            model(&opened)["options"],
            serde_json::json!([]),
            "no empty row"
        );
        let refused = first.client.request(
            "session/prompt",
            serde_json::json!({
                "sessionId": session, "prompt": [{"type": "text", "text": "hello there"}],
            }),
        );
        assert!(refused.unwrap_err().message.contains("No provider"));

        let second = super::super::tests::connect(&host);
        let params = serde_json::json!({"sessionId": session, "cwd": cwd, "mcpServers": []});
        second.client.request("session/load", params).unwrap();
        let shown = second
            .inbox
            .try_iter()
            .map(|inbound| format!("{inbound:?}"));
        let shown = shown.collect::<String>();
        assert!(shown.contains("hello there"), "{shown}");
        assert!(shown.contains("No provider"), "{shown}");

        let config = crate::config_dir().unwrap().join("kage.config.stav");
        std::fs::create_dir_all(config.parent().unwrap()).unwrap();
        std::fs::write(
            &config,
            "providers.custom.local.kind = \"openai\"\n\
             providers.custom.local.base_url = \"http://127.0.0.1:1/v1\"\n\
             providers.custom.local.api_key_env = \"\"\n\
             providers.custom.local.models = [{ id = \"small\" }]\n",
        )
        .unwrap();
        host.reload_providers().unwrap();
        let deadline = std::time::Instant::now() + Duration::from_secs(10);
        loop {
            let left = deadline.saturating_duration_since(std::time::Instant::now());
            let inbound = second.inbox.recv_timeout(left).expect("no model arrived");
            if let kage_jsonrpc::Inbound::Notification { params, .. } = inbound
                && params["update"]["sessionUpdate"] == "config_option_update"
                && model(&params["update"])["currentValue"] == "local/small"
            {
                break;
            }
        }
        host.shutdown();
    }

    #[test]
    fn injected_log_covers_provider_and_project_runtime_reloads() {
        if isolated_log_test(
            "rpc::host::tests::injected_log_covers_provider_and_project_runtime_reloads",
        ) {
            return;
        }
        let config_dir = crate::config_dir().unwrap();
        std::fs::create_dir_all(&config_dir).unwrap();
        let config_path = config_dir.join("kage.config.stav");
        let config = |key: &str| {
            std::fs::write(
                &config_path,
                format!(
                    "loop.max_provider_retries = 100\n\
                 keybindings.bindings.\"<C-g>\" = \"action:{key}\"\n\
                 providers.custom.deepseek.base_url = \"http://127.0.0.1:1/v1\"\n\
                 providers.custom.deepseek.api_key_env = \"\"\n\
                 providers.custom.deepseek.models = [{{ id = \"local\" }}]\n"
                ),
            )
            .unwrap();
        };
        config("no_such_action");
        let log = RecordedLog::default();
        let host = Host::start_with_log(Some("deepseek/local"), "test", None, log.sink()).unwrap();
        assert_eq!(log.count("replaces the catalog provider"), 1);
        host.reload_providers().unwrap();
        assert_eq!(log.count("replaces the catalog provider"), 1);
        let workdir = std::env::current_dir().unwrap();
        let open = || {
            (host.spec)(
                &host.registry(),
                SessionId::new(),
                workdir.to_str().unwrap(),
                "deepseek/local",
                BTreeMap::new(),
                &Environment::inherit(),
                None,
            )
            .unwrap()
        };
        let (_, first) = open();
        let (_, cached) = open();
        assert!(Arc::ptr_eq(
            first.as_ref().unwrap(),
            cached.as_ref().unwrap()
        ));
        assert!(log.count("max_provider_retries") > 0);
        assert_eq!(log.count("no_such_action"), 1);
        config("another_action");
        thread::sleep(Duration::from_millis(1100));
        let (_, fresh) = open();
        assert!(!Arc::ptr_eq(
            first.as_ref().unwrap(),
            fresh.as_ref().unwrap()
        ));
        assert_eq!(log.count("another_action"), 1);
        std::fs::write(&config_path, "[broken").unwrap();
        host.config_changed(&[config_path]);
        assert!(log.count("providers not reloaded") > 0);
        host.shutdown();
    }

    #[test]
    fn injected_log_covers_missing_credentials_and_a_broken_config() {
        if isolated_log_test(
            "rpc::host::tests::injected_log_covers_missing_credentials_and_a_broken_config",
        ) {
            return;
        }
        let log = RecordedLog::default();
        let host = Host::start_with_log(None, "test", None, log.sink()).unwrap();
        assert_eq!(log.count("no provider credentials found"), 1);
        host.shutdown();
        drop(host);
        let config_dir = crate::config_dir().unwrap();
        std::fs::create_dir_all(&config_dir).unwrap();
        std::fs::write(config_dir.join("kage.config.stav"), "[broken").unwrap();
        std::fs::create_dir_all(config_dir.join("plugins/greet")).unwrap();
        let projects = Projects::with_log(log.sink());
        let project = projects.get(&std::env::current_dir().unwrap()).unwrap();
        assert!(Arc::ptr_eq(&project.sink(), projects.sink()));
        assert_eq!(log.count("loading with the defaults"), 1);
    }

    #[test]
    fn an_out_of_range_loop_config_keeps_its_default_without_a_runtime() {
        let mut config = Config::default();
        config.loop_settings.max_provider_retries = 1_000_000;
        assert_eq!(startup_options(&config).0.max_provider_retries, 4);
    }

    #[test]
    fn a_session_starts_at_the_configured_thinking_level() {
        let mut config = Config::default();
        assert_eq!(startup_options(&config).1, None);
        config.ui.thinking_level = Some("low".to_owned());
        assert_eq!(startup_options(&config).1, Some(ThinkingLevel::Low));
    }

    #[test]
    fn an_in_range_loop_config_reaches_the_session_without_a_runtime() {
        let mut config = Config::default();
        config.loop_settings.max_provider_retries = 7;
        assert_eq!(startup_options(&config).0.max_provider_retries, 7);
    }

    #[test]
    fn compaction_reserve_config_reaches_the_session_without_a_runtime() {
        for reserve in [0, 24_000, u32::MAX] {
            let mut config = Config::default();
            config.loop_settings.compaction_reserve_tokens = reserve;
            assert_eq!(
                startup_options(&config).0.compaction_reserve_tokens,
                reserve
            );
        }
    }

    /// A host with no plugins and a plain session spec on the mock.
    fn host_in(dir: &tempfile::TempDir) -> Arc<Host> {
        let registry =
            Arc::new(ProviderRegistry::new().with(Arc::new(MockProvider::sequence(Vec::new()))));
        let spec: SpecBuilder = Box::new(|_, id, cwd, _, _, _, _| {
            Ok((
                SessionSpec {
                    checkpoints: None,
                    id,
                    model: "mock/m".to_owned(),
                    cx: AgentContext::new("mock/m", "").with_workdir(cwd),
                    initial_usage: None,
                    recorder: None,
                    tools: builtin_registry(),
                    gate: PermissionGate::new(PermissionsConfig::default()),
                    loop_cfg: LoopConfig::default(),
                    plugins: None,
                    mcp: None,
                    interactive: true,
                    title: Some(crate::title::Style::default()),
                    has_title: false,
                    swarm: false,
                    agents: None,
                    shell: None,
                },
                None,
            ))
        });
        Host::new(registry, "mock/m".into(), dir.path().to_path_buf(), spec)
    }

    /// A client that attaches while a background agent runs learns it
    /// is one, so its prompts do not wait for that agent.
    #[test]
    fn an_attach_snapshot_keeps_an_agent_in_the_background() {
        let dir = tempfile::tempdir().unwrap();
        let host = host_in(&dir);
        let root = SessionId::new();
        let child = SessionId::new();
        lock(&host.live).observe(&Envelope {
            session: child,
            seq: 0,
            event: HostEvent::AgentSpawned {
                parent: root,
                tool_call_id: kage_core::ToolCallId::new("call-1"),
                agent: "general".to_owned(),
                description: "watch".to_owned(),
                swarm: None,
                background: true,
            }
            .into(),
        });
        let snapshot = lock(&host.live).snapshot(root);
        assert!(matches!(
            snapshot.spawns[0].envelope().event,
            kage_core::protocol::Event::Host(HostEvent::AgentSpawned {
                background: true,
                ..
            })
        ));
    }

    #[test]
    fn one_connection_attaching_twice_holds_one_attachment() {
        let dir = tempfile::tempdir().unwrap();
        let host = host_in(&dir);
        let id = SessionId::new();
        host.attach(id, false, 7);
        host.attach(id, false, 7);
        host.release(id, 7);
        assert!(
            lock(&host.live).is_closing(id),
            "a duplicate attach by one connection is one attachment"
        );
        host.shutdown();
    }

    #[test]
    fn a_release_by_a_connection_that_does_not_hold_the_session_keeps_it_open() {
        let dir = tempfile::tempdir().unwrap();
        let host = host_in(&dir);
        let id = SessionId::new();
        host.attach(id, false, 7);
        host.attach(id, false, 8);
        host.release(id, 7);
        host.release(id, 7);
        assert!(
            !lock(&host.live).is_closing(id),
            "the connection that still holds the session keeps it open"
        );
        host.release(id, 8);
        assert!(lock(&host.live).is_closing(id), "the last owner closes it");
        host.shutdown();
    }

    #[test]
    fn two_connections_hold_a_session_until_both_release_it() {
        let dir = tempfile::tempdir().unwrap();
        let host = host_in(&dir);
        let id = SessionId::new();
        thread::scope(|scope| {
            for owner in [7u64, 8] {
                let host = Arc::clone(&host);
                scope.spawn(move || host.attach(id, false, owner));
            }
        });
        host.release(id, 7);
        assert!(
            !lock(&host.live).is_closing(id),
            "the other connection still holds it"
        );
        host.release(id, 8);
        assert!(
            lock(&host.live).is_closing(id),
            "the last release closes it"
        );
        host.shutdown();
    }

    #[test]
    fn a_released_session_prunes_the_host_bookkeeping() {
        let dir = tempfile::tempdir().unwrap();
        let host = host_in(&dir);
        let id = SessionId::new();
        let (spec, runtime) = (host.spec)(
            &host.registry(),
            id,
            dir.path().to_str().unwrap(),
            "mock/m",
            BTreeMap::new(),
            &Environment::inherit(),
            None,
        )
        .unwrap();
        let settings = Settings::of(&spec, &host.registry());
        host.launch(spec, settings, runtime, 1);

        assert!(host.open_settings(id).is_some());
        assert!(host.workdir(id).is_some());

        host.attach(id, false, 2);
        host.release(id, 2);
        assert!(
            host.open_settings(id).is_some() && host.workdir(id).is_some(),
            "one attachment is left"
        );

        host.release(id, 1);
        let deadline = std::time::Instant::now() + WAIT;
        while std::time::Instant::now() < deadline && host.workdir(id).is_some() {
            std::thread::sleep(Duration::from_millis(10));
        }
        assert!(host.workdir(id).is_none(), "the workdir is pruned");
        assert!(
            host.open_settings(id).is_none(),
            "the open record is pruned"
        );
        host.shutdown();
    }

    /// Launches a mock session in `dir` and folds one event into the
    /// host's live view of it.
    fn launched_with(host: &Host, id: SessionId, dir: &tempfile::TempDir, event: HostEvent) {
        let (spec, runtime) = (host.spec)(
            &host.registry(),
            id,
            dir.path().to_str().unwrap(),
            "mock/m",
            BTreeMap::new(),
            &Environment::inherit(),
            None,
        )
        .unwrap();
        let settings = Settings::of(&spec, &host.registry());
        host.launch(spec, settings, runtime, 1);
        lock(&host.live).observe(&Envelope {
            session: id,
            seq: 1,
            event: Event::Host(event),
        });
    }

    /// A question the engine would wait on, under `request_id`.
    fn question_event(request_id: u64) -> HostEvent {
        HostEvent::QuestionAsked {
            request_id: RequestId(request_id),
            tool_call_id: None,
            questions: vec![Question {
                header: "Auth".to_owned(),
                question: "Which way?".to_owned(),
                options: vec![
                    QuestionOption {
                        label: "key".to_owned(),
                        description: String::new(),
                    },
                    QuestionOption {
                        label: "none".to_owned(),
                        description: String::new(),
                    },
                ],
                multi_select: false,
            }],
        }
    }

    #[test]
    fn an_ask_on_a_clientless_session_expires_after_its_cap() {
        let dir = tempfile::tempdir().unwrap();
        let host = host_in(&dir);
        let id = SessionId::new();
        launched_with(&host, id, &dir, question_event(1));

        // The ask holds the session: releasing it stamps the moment
        // instead of closing, and the stamp counts from release.
        // Launching counts as the first attachment, so this release is
        // the last client leaving.
        host.release(id, 1);
        assert!(host.open_settings(id).is_some(), "the ask holds it open");
        let live = lock(&host.live);
        assert!(live.expired_ask_roots(Duration::ZERO).contains(&id));
        assert!(
            !live
                .expired_ask_roots(Duration::from_secs(3600))
                .contains(&id),
            "a fresh stamp outlives the cap"
        );
        drop(live);

        // A client coming back clears the moment.
        host.attach(id, false, 2);
        assert!(
            lock(&host.live)
                .expired_ask_roots(Duration::ZERO)
                .is_empty()
        );

        // Past the cap the reaper declines the ask and forgets the
        // session.
        host.release(id, 2);
        assert!(
            lock(&host.live)
                .expired_ask_roots(Duration::ZERO)
                .contains(&id)
        );
        host.decline_expired_asks(Duration::ZERO);
        assert!(
            lock(&host.live)
                .expired_ask_roots(Duration::ZERO)
                .is_empty()
        );
        host.shutdown();
    }

    #[test]
    fn a_resolved_ask_stops_expiring_its_session() {
        let dir = tempfile::tempdir().unwrap();
        let host = host_in(&dir);
        let id = SessionId::new();
        launched_with(&host, id, &dir, question_event(2));
        host.release(id, 1);
        assert!(
            lock(&host.live)
                .expired_ask_roots(Duration::ZERO)
                .contains(&id)
        );

        lock(&host.live).observe(&Envelope {
            session: id,
            seq: 2,
            event: Event::Host(HostEvent::QuestionClosed {
                request_id: RequestId(2),
            }),
        });
        // The answered ask lets the session close instead of sitting
        // orphaned: the stamp is gone and nothing holds it open.
        assert!(host.open_settings(id).is_none(), "the session closes");
        assert!(
            lock(&host.live)
                .expired_ask_roots(Duration::ZERO)
                .is_empty()
        );
        host.shutdown();
    }

    #[test]
    fn an_ask_on_a_clientless_session_stamps_a_fresh_window() {
        let dir = tempfile::tempdir().unwrap();
        let host = host_in(&dir);
        let id = SessionId::new();
        // A session released with nothing open closes, so the ask that
        // follows reaches a clientless session with no stamp of its
        // own: only the track_ask stamping can hold it.
        launched_with(&host, id, &dir, HostEvent::RunStarted);
        host.release(id, 1);
        lock(&host.live).observe(&Envelope {
            session: id,
            seq: 2,
            event: Event::Host(question_event(4)),
        });
        assert!(
            lock(&host.live)
                .expired_ask_roots(Duration::ZERO)
                .contains(&id)
        );
        assert!(
            !lock(&host.live)
                .expired_ask_roots(Duration::from_secs(3600))
                .contains(&id),
            "a fresh ask outlives the cap"
        );
        host.shutdown();
    }

    #[test]
    fn a_new_ask_starts_its_own_window() {
        let dir = tempfile::tempdir().unwrap();
        let host = host_in(&dir);
        let id = SessionId::new();
        launched_with(&host, id, &dir, question_event(5));
        host.release(id, 1);
        let released = lock(&host.live).orphan_stamp(id).unwrap();
        std::thread::sleep(Duration::from_millis(5));
        lock(&host.live).observe(&Envelope {
            session: id,
            seq: 2,
            event: Event::Host(question_event(6)),
        });
        let asked = lock(&host.live).orphan_stamp(id).unwrap();
        assert!(asked > released, "the new ask restarted the window");
        host.shutdown();
    }

    #[test]
    fn expired_asks_are_taken_once_and_not_from_a_client_that_came_back() {
        let dir = tempfile::tempdir().unwrap();
        let host = host_in(&dir);
        let id = SessionId::new();
        launched_with(&host, id, &dir, question_event(7));
        host.release(id, 1);

        host.attach(id, false, 2);
        assert!(
            lock(&host.live)
                .take_expired_asks(Duration::ZERO)
                .is_empty(),
            "an attached session keeps its asks"
        );

        host.release(id, 2);
        let first = lock(&host.live).take_expired_asks(Duration::ZERO);
        assert_eq!(first.len(), 1);
        assert_eq!(first[0].session, id);
        // The engine's state lands after the take and orphans the
        // session again, before the decline closes the ask.
        lock(&host.live).observe(&Envelope {
            session: id,
            seq: 9,
            event: Event::Host(HostEvent::StateChanged {
                state: kage_core::protocol::SessionState::default(),
            }),
        });
        assert!(
            lock(&host.live)
                .take_expired_asks(Duration::ZERO)
                .is_empty(),
            "a second housekeeping thread gets nothing"
        );
        host.shutdown();
    }
}
