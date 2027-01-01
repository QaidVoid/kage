//! `kage rpc`: a spec-conformant Agent Client Protocol agent.
//!
//! Speaks ACP (newline-delimited JSON-RPC 2.0 over stdio, protocol
//! version 1) so editors that speak ACP can drive kage. Every connection
//! is served on one [`Host`], whose engine it shares with the other
//! connections, and every ACP session is an engine session: prompts
//! become engine commands, and a per-connection bridge turns engine
//! events into `session/update` notifications and
//! `session/request_permission` requests. A session another connection
//! has open is attached to instead of reopened: the attaching client
//! gets the recorded transcript plus the turn in flight, the title and
//! the open permission asks, all under one bus lock so nothing arrives
//! twice. A session no connection holds any more is closed once idle.
//! Recorded sessions can be listed, loaded with a replay of their
//! transcript, released with `session/close`, or resumed. Each session
//! offers its model, thinking level and permission mode as config
//! options, and the prompts of its live MCP servers as slash commands
//! named `<server>:<prompt>`, which the engine expands when they come back
//! as prompt text. The MCP servers a client passes when it opens a session
//! run for that session like the user's own configured servers, and win a
//! name clash with them.
//!
//! Agent sessions started by the `agent` tool are shown as subagent
//! sessions (draft RFD PR #1992) to a client that advertises the
//! `subagents` capability: announced with `subagent_update` on their
//! parent's session, streaming on their own session, and asking there.
//! An announced live child accepts explicit `steer` prompts, subject to
//! its ancestors' prompt ownership. Queued or unmarked child prompts
//! and prompts to finished or read-only children are rejected.
//! For every other client they are not ACP sessions. Their permission
//! requests and progress go to the client session at the root of their
//! tree, on that session's top-level `agent` call.

mod bridge;
pub(crate) mod config_set;
mod content;
mod directory;
#[cfg(test)]
mod display;
// Retained for future transport work, but external session creation is disabled.
#[allow(dead_code)]
mod external;
mod external_host;
mod folders;
mod fs;
pub(crate) mod host;
mod live;
mod mcp;
mod media;
mod models;
#[cfg(unix)]
mod native;
mod news;
mod options;
mod plugin_files;
mod plugin_registry;
pub(crate) mod probe;
pub(crate) mod projects;
mod registry;
mod rewind;
mod sessions;
mod ui;
#[cfg(unix)]
#[allow(dead_code)]
mod unix_stdio;
mod usage;

use std::collections::{BTreeMap, HashMap, HashSet};
use std::io::BufReader;
use std::path::Path;
use std::process::ExitCode;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Arc, Mutex};

use kage_acp::acp::{
    AgentCapabilities, AgentMeta, AuthSetRequest, CloseSessionRequest, CloseSessionResponse,
    ConfigGetRequest, ConfigGetResult, ConfigSetRequest, ConfigTestRequest, ConfigTestResult,
    DirectoryRequest, DirectoryResult, FoldersRequest, FoldersResult, FsRequest, FsResult,
    ImageSaveRequest, Implementation, InitializeRequest, InitializeResponse, InstalledPlugin,
    KageAgentInfo, ListSessionsRequest, ListSessionsResponse, LoadSessionRequest,
    LoadSessionResponse, Marks, MarksSetRequest, McpCapabilities, McpRestartRequest,
    ModelsResponse, NewSessionMeta, NewSessionRequest, NewSessionResponse, OptionSetRequest,
    OptionsResponse, PROTOCOL_VERSION, PluginRemoveRequest, PromptCapabilities, PromptDelivery,
    PromptRequest, PromptResponse, PromptWithdrawn, RegistryInstallRequest, RegistryInstallResult,
    RegistrySearchRequest, RegistrySearchResult, RestoreFilesRequest, RestoreFilesResponse,
    ResumeSessionRequest, ResumeSessionResponse, RunPhase, RunUpdate, SessionBackground,
    SessionCapabilities, SessionConfigOption, SessionExportResponse, SessionForkRequest,
    SessionForkResponse, SessionHistoryRequest, SessionHistoryResponse, SessionOpt,
    SessionPromptsResponse, SessionRenameRequest, SessionRequest, SessionRewindRequest,
    SessionUndoResponse, SessionUsageResponse, SetSessionConfigOptionRequest,
    SetSessionConfigOptionResponse, ShellRequest, StopReason, Supported, SwarmResumeRequest,
    SwarmResumeResponse, ThemesRequest, ThemesResult, WithdrawRequest,
};
use kage_acp::acp::{
    UiAttachRequest, UiCommandRequest, UiCompleteRequest, UiCompletion, UiCompletions, UiOutput,
    UiSnapshot,
};
use kage_acp::agent::{Agent, AgentPeer, OpenReceipt, OpenResult, PromptContext};
use kage_core::config::{Config, McpServer as McpSpec, PluginsConfig};
use kage_core::environment::Environment;
use kage_core::options::OptionValue;

/// How large a client's environment may be when it announces itself in
/// `_kage/environment`. A larger one is not sent, and that client's
/// sessions use the host's own.
pub(crate) const MAX_ENVIRONMENT_BYTES: usize = 1024 * 1024;

/// This process's environment, UTF-8 variables only. Variables that
/// are not UTF-8 are left out.
pub(crate) fn environment_vars() -> BTreeMap<String, String> {
    std::env::vars_os()
        .filter_map(|(name, value)| Some((name.into_string().ok()?, value.into_string().ok()?)))
        .collect()
}
use kage_core::permissions::PermissionMode;
use kage_core::protocol::{
    AgentTree, Command, CommandKind, Delivery, RunOutcome, TurnEnd, TurnField,
};
use kage_core::sync::lock;
use kage_core::{
    Content, LoopError, MessageId, Prompt, SessionId, StopReason as CoreStopReason, ThinkingLevel,
};
use kage_jsonrpc::RpcError;
use kage_plugin::PluginRuntime;

use bridge::{Ask, AskSet, Bridge, HeldUpdates};
use content::{prompt_content, saved_paste};
use host::Host;
use live::Seed;
use mcp::editor_servers;
pub(crate) use options::offered_modes;
use options::{Changed, Settings, Shown, config_options};
use sessions::list_page;

use crate::engine::{AUTO_THINKING, Background, Recorder, SessionSpec, SubscriptionId};

/// What a redacted config value reads as.
const REDACTED: &str = "<redacted>";

/// What the connection asked one session to run with, beyond what the
/// host defaults to: the `session/new` `_meta.kage` settings a kage
/// client sets for itself. Unset fields keep the host's own reading.
#[derive(Clone, Default)]
pub(crate) struct SessionSettings {
    /// The system role the session starts with, replacing the host's.
    /// Skills and context the host adds still follow it.
    system_prompt: Option<String>,
    /// How the session treats a background agent's result while it is
    /// idle.
    background: Option<Background>,
    /// The permission mode the session starts in, instead of the
    /// configured one.
    mode: Option<PermissionMode>,
    /// The session is left unrecorded.
    no_record: bool,
    /// Loop settings and the thinking level, from the client's option
    /// store.
    opt: Option<SessionOpt>,
    /// The most tokens one provider answer may carry.
    max_output_tokens: Option<u32>,
}

impl SessionSettings {
    /// What a `session/new`'s `_meta.kage` asked for, on top of
    /// [`Self::host_defaults`].
    ///
    /// # Errors
    ///
    /// `-32602` when a compaction threshold, reserve, or retry count is
    /// outside its option's bounds, or a thinking level is neither
    /// `auto` nor a known level.
    fn of(meta: Option<&NewSessionMeta>, kage_client: bool) -> Result<Self, RpcError> {
        let kage = meta.and_then(|meta| meta.kage.as_ref());
        let defaults = Self::host_defaults(kage_client);
        let opt = kage.and_then(|kage| kage.opt.clone());
        if let Some(opt) = &opt {
            validate_opt(opt)?;
        }
        let mode = kage
            .and_then(|kage| kage.permission_mode.as_deref())
            .map(PermissionMode::parse)
            .transpose()
            .map_err(|error| RpcError::new(-32602, error))?;
        Ok(Self {
            system_prompt: kage.and_then(|kage| kage.system_prompt.clone()),
            background: kage
                .and_then(|kage| kage.background)
                .map(|background| match background {
                    SessionBackground::Wake => Background::Wake,
                    SessionBackground::Hold => Background::Hold,
                })
                .or(defaults.background),
            mode,
            no_record: kage.is_some_and(|kage| kage.no_record),
            opt,
            max_output_tokens: kage.and_then(|kage| kage.max_output_tokens),
        })
    }

    /// What a session the wire names no settings for runs with: the
    /// host's own defaults, with a kage client's background agents
    /// waking it. The one place the background default is derived.
    fn host_defaults(kage_client: bool) -> Self {
        Self {
            background: Some(if kage_client {
                Background::Wake
            } else {
                Background::Hold
            }),
            ..Self::default()
        }
    }

    /// Applies what acts on the built spec: the background agents, the
    /// permission mode, the loop settings, the thinking level and the
    /// output limit. The system prompt rode along into the spec build.
    fn apply(&self, spec: &mut SessionSpec) {
        if let Some(agents) = spec.agents.as_mut() {
            agents.background = self.background.unwrap_or(Background::Hold);
        }
        if let Some(mode) = self.mode {
            spec.gate.start_in(mode);
        }
        if let Some(opt) = &self.opt {
            if let Some(threshold) = opt.compaction_threshold {
                #[expect(
                    clippy::cast_possible_truncation,
                    reason = "the threshold is a fraction that f32 holds"
                )]
                {
                    spec.loop_cfg.compaction_threshold = threshold as f32;
                }
            }
            if let Some(reserve) = opt.compaction_reserve_tokens {
                spec.loop_cfg.compaction_reserve_tokens = u32::try_from(reserve).unwrap_or(0);
            }
            if let Some(retries) = opt.max_provider_retries {
                spec.loop_cfg.max_provider_retries = u32::try_from(retries).unwrap_or(0);
            }
        }
        if let Some(level) = self.thinking() {
            spec.cx.thinking_level = Some(level);
        }
        if let Some(tokens) = self.max_output_tokens {
            spec.cx.max_output_tokens = Some(tokens);
        }
    }

    /// The thinking level the client asked for.
    fn thinking(&self) -> Option<ThinkingLevel> {
        let level = self.opt.as_ref()?.thinking_level.as_deref()?;
        ThinkingLevel::parse(level)
    }

    /// Settles `spec` after a saved session was restored into it: the
    /// plan mode is the `saved` one, and a mode or a thinking level the
    /// client asked for wins over what was saved.
    fn restore(&self, spec: &mut SessionSpec, saved: Option<bool>) {
        if self.mode.is_none() {
            spec.gate.resume_plan(saved);
        }
        if let Some(level) = self.thinking() {
            spec.cx.thinking_level = Some(level);
        }
    }
}

/// Checks the client's loop settings against the bounds the option
/// store enforces for the same settings.
fn validate_opt(opt: &SessionOpt) -> Result<(), RpcError> {
    let invalid = |detail: String| RpcError::new(-32602, detail);
    if let Some(threshold) = opt.compaction_threshold {
        let def = kage_core::options::lookup("compaction_threshold")
            .map_err(|e| RpcError::internal(e.to_string()))?;
        def.validate(OptionValue::Float(threshold))
            .map_err(|e| invalid(format!("opt.compactionThreshold: {e}")))?;
    }
    if let Some(reserve) = opt.compaction_reserve_tokens {
        let def = kage_core::options::lookup("compaction_reserve_tokens")
            .map_err(|e| RpcError::internal(e.to_string()))?;
        def.validate(OptionValue::Int(reserve))
            .map_err(|e| invalid(format!("opt.compactionReserveTokens: {e}")))?;
    }
    if let Some(retries) = opt.max_provider_retries {
        let def = kage_core::options::lookup("max_provider_retries")
            .map_err(|e| RpcError::internal(e.to_string()))?;
        def.validate(OptionValue::Int(retries))
            .map_err(|e| invalid(format!("opt.maxProviderRetries: {e}")))?;
    }
    if let Some(level) = opt.thinking_level.as_deref()
        && level != "auto"
        && level != AUTO_THINKING
        && ThinkingLevel::parse(level).is_none()
    {
        return Err(invalid(format!(
            "opt.thinkingLevel: unknown level `{level}`"
        )));
    }
    Ok(())
}

/// The packages in `dir`, by name, each marked
/// with whether `plugins` lets it load, what stops it then, its version
/// and whether it came from a registry. A missing or unreadable directory
/// has none.
fn installed_plugins(dir: &Path, plugins: &PluginsConfig) -> Vec<InstalledPlugin> {
    let mut problems: BTreeMap<String, String> =
        crate::packages::sources(dir, plugins, &kage_plugin::default_host_log())
            .iter()
            .filter_map(|package| {
                let problem = kage_plugin::host::check(package).err()?;
                Some((package.name.clone(), problem))
            })
            .collect();
    let mut installed: Vec<InstalledPlugin> = kage_kura::status(dir, None)
        .unwrap_or_default()
        .into_iter()
        .map(|status| InstalledPlugin {
            enabled: plugins.loads(&status.name),
            version: status.version.map(|v| v.to_string()),
            from_registry: status.locked.is_some(),
            linked: dir.join(&status.name).is_symlink(),
            requests: kage_plugin::package::describe(&dir.join(&status.name))
                .map(|found| {
                    found
                        .requests
                        .iter()
                        .map(kage_plugin::Capability::name)
                        .collect()
                })
                .unwrap_or_default(),
            problem: problems.remove(&status.name),
            name: status.name,
        })
        .collect();
    installed.sort_by(|a, b| a.name.cmp(&b.name));
    installed
}

/// Blanks the config values that may carry credentials before they leave
/// the process: provider and MCP header values, MCP environment values
/// and plugin settings. The names stay, so a client can still say what
/// is configured.
pub(crate) fn redact_secrets(config: &mut Config) {
    let blank = |map: &mut BTreeMap<String, String>| {
        for value in map.values_mut() {
            REDACTED.clone_into(value);
        }
    };
    for provider in config.providers.custom.values_mut() {
        blank(&mut provider.headers);
    }
    for provider in config.providers.overrides.values_mut() {
        blank(&mut provider.headers);
    }
    for server in config.mcp.servers.values_mut() {
        blank(&mut server.headers);
        blank(&mut server.env);
    }
    for agent in config.acp.agents.values_mut() {
        blank(&mut agent.env);
    }
}

/// Entry point for the `Rpc` subcommand.
pub(crate) fn run(
    model_override: Option<&str>,
    system_role: &str,
    system_file: Option<&Path>,
    mode: Option<PermissionMode>,
) -> ExitCode {
    let system_role = match resolve_system(system_role, system_file) {
        Ok(system_role) => system_role,
        Err(e) => {
            eprintln!("kage: {e}");
            return ExitCode::from(1);
        }
    };
    kage_core::reaper::start();
    let applied = crate::model_refresh::Applied::now();
    let served = Host::start(model_override, &system_role, mode)
        .map_err(|e| format!("rpc: {e}"))
        .and_then(|host| {
            crate::model_refresh::spawn_host(
                &host,
                Some(Arc::new(|line| eprintln!("kage: {line}"))),
                applied,
            );
            host.serve(BufReader::new(std::io::stdin()), std::io::stdout())
                .map_err(|e| format!("rpc: {e}"))
        });
    match served {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("kage: {e}");
            ExitCode::from(1)
        }
    }
}

/// The system prompt a run starts with: the inline text, with the
/// contents of `file` appended when one was given.
///
/// The file exists so a caller can keep a long or private prompt out of
/// its own command line, which `/proc/<pid>/cmdline` publishes to every
/// user on the host. Reading it once here rather than per session gives
/// the failure one path: a file that cannot be read stops the run,
/// instead of starting sessions that quietly lack their instructions.
fn resolve_system(inline: &str, file: Option<&Path>) -> Result<String, String> {
    let Some(file) = file else {
        return Ok(inline.to_owned());
    };
    let appended = std::fs::read_to_string(file)
        .map_err(|e| format!("cannot read the system prompt at {}: {e}", file.display()))?;
    let appended = appended.trim_end();
    match (inline.trim().is_empty(), appended.is_empty()) {
        (true, _) => Ok(appended.to_owned()),
        (false, true) => Ok(inline.to_owned()),
        (false, false) => Ok(format!("{inline}\n\n{appended}")),
    }
}

/// Maps between the session ids a client uses and engine session ids. A
/// client may load a session by an id prefix, so the two can differ.
#[derive(Default)]
struct Ids {
    by_client: HashMap<String, SessionId>,
    by_engine: HashMap<SessionId, String>,
    /// Announced live subagents, which the client may steer or cancel.
    subagents: HashMap<String, SessionId>,
    /// Sessions the client loaded to read: agent sessions, and ones
    /// another kage process records. The engine never hosts them for
    /// the client, so they take no prompts. A view that follows another
    /// process's file holds the sender its follower stops on when the
    /// entry goes.
    read_only: HashMap<String, Option<crossbeam_channel::Sender<()>>>,
    external: HashSet<String>,
    /// Loads and resumes dispatched and not yet finished, by session, so a
    /// later close can stop them from attaching.
    opening: HashMap<String, Vec<Arc<Opening>>>,
}

/// One load or resume in flight, as the closes dispatched after it see it.
#[derive(Default)]
struct Opening {
    /// Set by a close dispatched after the open.
    closed: AtomicBool,
    /// Set once the open finished, attached or not.
    finished: Mutex<bool>,
    finished_cv: std::sync::Condvar,
}

impl Opening {
    fn wait_finished(&self) {
        let mut finished = lock(&self.finished);
        while !*finished {
            finished = self
                .finished_cv
                .wait(finished)
                .unwrap_or_else(std::sync::PoisonError::into_inner);
        }
    }
}

impl Ids {
    /// Names `engine` `client` on this connection. A session loaded
    /// again under another id keeps only the new one, so the connection
    /// holds one attachment it releases once.
    fn insert(&mut self, client: String, engine: SessionId) {
        if let Some(old) = self.by_engine.insert(engine, client.clone())
            && old != client
        {
            self.by_client.remove(&old);
        }
        self.by_client.insert(client, engine);
    }

    /// Forgets a client session after the connection released it,
    /// returning the engine session it mapped.
    fn remove_client(&mut self, client: &str) -> Option<SessionId> {
        let engine = self.by_client.remove(client)?;
        self.by_engine.remove(&engine);
        Some(engine)
    }
}

/// How a prompt's run ended, handed from the bridge to every waiting
/// prompt. Several prompts can wait on one run: one running and the
/// prompts steering or queuing behind it.
#[derive(Clone)]
pub(super) struct PromptEnd {
    outcome: RunOutcome,
    stop: Option<CoreStopReason>,
    /// The turn the run made.
    turn: Option<TurnEnd>,
    /// Fields set on the turn before this ending went out.
    fields: Vec<TurnField>,
}

impl PromptEnd {
    /// What `session/prompt` answers for this ending.
    fn answer(&self) -> Result<PromptResponse, RpcError> {
        match &self.outcome {
            RunOutcome::Completed => Ok(PromptResponse {
                stop_reason: stop_reason(self.stop),
            }),
            RunOutcome::Cancelled => Ok(PromptResponse {
                stop_reason: StopReason::Cancelled,
            }),
            RunOutcome::Failed {
                error: LoopError::InvalidPrompt { message },
            } => Err(RpcError::new(-32602, message.clone())),
            RunOutcome::Failed { error } => Err(RpcError::internal(error.to_string())),
        }
    }

    /// The `_kage/run` end of this ending, carrying what
    /// [`Self::answer`] says.
    fn run_update(&self) -> RunUpdate {
        let (stop_reason, error) = match self.answer() {
            Ok(response) => (Some(response.stop_reason), None),
            Err(error) => (None, Some(error.message)),
        };
        RunUpdate {
            phase: RunPhase::End,
            stop_reason,
            error,
            turn: self.turn.map(|turn| turn.id.to_string()),
            at: self.turn.map(|turn| turn.at.timestamp()),
            took_ms: self.turn.map(|turn| turn.took_ms),
        }
    }
}

/// Host bookkeeping for one external open. Announcing resolves it after the
/// response is written. Dropping it fails the open, which removes the
/// connection's claim only if that exact attachment was detached.
struct ExternalOpen {
    host: Arc<Host>,
    ids: Arc<Mutex<Ids>>,
    id: String,
    ticket: Option<external::OpenTicket>,
}

impl ExternalOpen {
    fn announce(mut self) {
        if let Some(ticket) = self.ticket.take() {
            ticket.announce();
        }
    }
}

impl Drop for ExternalOpen {
    fn drop(&mut self) {
        let Some(ticket) = self.ticket.take() else {
            return;
        };
        let mut sessions = lock(&self.host.external);
        let mut ids = lock(&self.ids);
        let current = sessions
            .get(&self.id)
            .is_some_and(|session| Arc::ptr_eq(session, ticket.session()));
        let Some(last) = ticket.fail() else {
            return;
        };
        if current {
            ids.external.remove(&self.id);
            if last {
                sessions.remove(&self.id);
            }
        }
    }
}

/// A load or resume dispatched on this connection. A close dispatched after
/// it marks it closed, so it cannot attach to an external session later,
/// and a native close waits for it to finish before closing what it
/// opened.
struct OpenFence {
    ids: Arc<Mutex<Ids>>,
    id: String,
    opening: Arc<Opening>,
}

impl OpenFence {
    fn is_closed(&self) -> bool {
        self.opening.closed.load(Ordering::SeqCst)
    }
}

impl Drop for OpenFence {
    fn drop(&mut self) {
        {
            let mut ids = lock(&self.ids);
            if let Some(fences) = ids.opening.get_mut(&self.id) {
                fences.retain(|fence| !Arc::ptr_eq(fence, &self.opening));
                if fences.is_empty() {
                    ids.opening.remove(&self.id);
                }
            }
        }
        *lock(&self.opening.finished) = true;
        self.opening.finished_cv.notify_all();
    }
}

/// Which close a fenced `session/close` already performed at dispatch.
enum CloseFence {
    External,
    /// A native close, after the opens dispatched before it finish.
    Native(Vec<Arc<Opening>>),
}

struct PreparedExternalPrompt {
    session: Arc<external::External>,
    ticket: external::PromptTicket,
}

/// Per session, the prompts the run in flight answers.
type Waiters = Arc<Mutex<HashMap<SessionId, Vec<PendingPrompt>>>>;

/// A prompt whose request waits for an ending.
pub(super) struct PendingPrompt {
    /// The id a withdrawal or a refusal names it by.
    pub(super) id: MessageId,
    /// Where the prompt request waits for its own run's ending.
    pub(super) done: crossbeam_channel::Sender<PromptEnd>,
}

/// The id a client named a message by, when it is one kage can keep.
fn message_id(named: &str) -> Option<MessageId> {
    named.parse().ok().map(MessageId)
}

/// Per session, the prompts later runs answer, in the order the engine
/// will run them, as interrupts stack up.
type Deferred = Arc<Mutex<HashMap<SessionId, std::collections::VecDeque<PendingPrompt>>>>;

type ShownBySession = Arc<Mutex<HashMap<SessionId, Shown>>>;

/// Updates for client sessions whose opening response is not written
/// yet, capped per session at [`bridge::HELD_CAP`]; later updates are
/// dropped and counted. Sending them earlier would reach the client
/// before it knows the session.
type Held = bridge::HeldMap;

/// Stops the updates of the plugin UI this connection draws, with the
/// highest attachment id it processed: an attach naming an older id
/// belongs to a watcher already replaced, or to one still being
/// resolved, and neither may follow the newest.
struct UiWatch {
    stop: Arc<AtomicBool>,
    high: u64,
}

/// The ACP agent one connection on the host is served through. Holds the
/// per-connection maps; the engine and the session setup live in the
/// host every connection shares.
struct CliAcpAgent {
    host: Arc<Host>,
    /// This connection's id on the host.
    connection: u64,
    disconnecting: AtomicBool,
    ids: Arc<Mutex<Ids>>,
    waiters: Waiters,
    /// Prompts answered by the runs after the one in flight, as
    /// interrupts', which the run they stop must not answer.
    deferred: Deferred,
    shown: ShownBySession,
    subagents: Arc<AtomicBool>,
    /// Whether the client is a kage client, which shows runs it did not
    /// prompt, so an idle session wakes for a background agent's result.
    kage_client: Arc<AtomicBool>,
    /// Whether the client can roll back provisional message attempts.
    attempt_output: Arc<AtomicBool>,
    /// The most transcript items the client shows, `0` for all of them:
    /// see [`sessions::window`].
    history_window: Arc<AtomicU32>,
    /// The timeline the client last saw a page of, so scrolling back does
    /// not read the whole session again for every page.
    paged: Mutex<Option<Arc<kage_session::RecordedTimeline>>>,
    /// The environment the client sent, which sessions it opens from now
    /// on start their processes with. The host's own until it sends one.
    env: Mutex<Environment>,
    /// Whether this connection may send its environment: only a local
    /// client of this user, never a remote one.
    takes_env: AtomicBool,
    /// The plugin UI watcher this connection follows, with the highest
    /// attachment id it accepted. A connection follows one watcher;
    /// attaching again stops the first.
    ui_watch: Mutex<UiWatch>,
    peer: AgentPeer,
    held: Held,
    asks: AskSet,
    subscription: SubscriptionId,
    /// Attaches waiting to be applied by the bridge.
    seeds: Arc<Mutex<Vec<Seed>>>,
    /// Sessions this connection closed, whose bookkeeping the bridge
    /// drops before its next envelope.
    closed: Arc<Mutex<Vec<SessionId>>>,
}

impl CliAcpAgent {
    /// The agent for one connection on `host`.
    fn new(host: Arc<Host>, peer: AgentPeer) -> Self {
        let connection = host.next_connection();
        let ids = Arc::new(Mutex::new(Ids::default()));
        let waiters = Waiters::default();
        let deferred = Deferred::default();
        let shown = ShownBySession::default();
        let subagents = Arc::new(AtomicBool::new(false));
        let kage_client = Arc::new(AtomicBool::new(false));
        let attempt_output = Arc::new(AtomicBool::new(false));
        let history_window = Arc::new(AtomicU32::new(0));
        let held = Held::default();
        let asks = AskSet::default();
        let seeds = Arc::default();
        let closed = Arc::<Mutex<Vec<SessionId>>>::default();
        let mut bridge = Bridge {
            peer: peer.clone(),
            commander: host.engine.commander(),
            connection,
            live: Arc::clone(&host.live),
            ids: Arc::clone(&ids),
            waiters: Arc::clone(&waiters),
            deferred: Arc::clone(&deferred),
            models: host.shared_models(),
            shown: Arc::clone(&shown),
            aliases: Arc::clone(&host.aliases),
            seen: HashMap::new(),
            attempts: HashMap::new(),
            attempt_output: Arc::clone(&attempt_output),
            stops: HashMap::new(),
            asks: Arc::clone(&asks),
            tree: AgentTree::default(),
            subagents: Arc::clone(&subagents),
            kage_client: Arc::clone(&kage_client),
            history_window: Arc::clone(&history_window),
            streaming: HashSet::new(),
            ended: HashMap::new(),
            commands: HashMap::new(),
            modes: HashMap::new(),
            names: HashMap::new(),
            statuses: HashMap::new(),
            fills: HashMap::new(),
            pruned_cost: HashMap::new(),
            compacting: HashMap::new(),
            compacting_started: HashSet::new(),
            paused: HashSet::new(),
            queued: HashSet::new(),
            held: Arc::clone(&held),
            approving: HashMap::new(),
            seeds: Arc::clone(&seeds),
            closed: Arc::clone(&closed),
        };
        let subscription = host
            .engine
            .subscribe(Box::new(move |envelope| bridge.handle(envelope)));
        Self {
            host,
            connection,
            disconnecting: AtomicBool::new(false),
            ids,
            waiters,
            deferred,
            shown,
            subagents,
            kage_client,
            attempt_output,
            history_window,
            paged: Mutex::new(None),
            env: Mutex::new(Environment::inherit()),
            takes_env: AtomicBool::new(false),
            ui_watch: Mutex::new(UiWatch {
                stop: Arc::new(AtomicBool::new(false)),
                high: 0,
            }),
            peer,
            held,
            asks,
            subscription,
            seeds,
            closed,
        }
    }

    /// Accept the client's `_kage/environment` on this connection.
    pub(super) fn take_environment(&self) {
        self.takes_env.store(true, Ordering::SeqCst);
    }

    /// The config options a new session opens with: the default model,
    /// its automatic thinking level and the configured permission mode.
    fn default_options(&self) -> Vec<SessionConfigOption> {
        let providers = self.host.providers();
        let settings = Settings::fresh(&providers);
        config_options(&providers.models, &settings)
    }

    /// What a session of this connection runs with: the host's spec and
    /// the settings its `session/new` asked for.
    /// Agents the session starts inherit its gate.
    fn session_spec(
        &self,
        providers: &host::ProviderSnapshot,
        id: SessionId,
        cwd: &str,
        model: &str,
        servers: BTreeMap<String, McpSpec>,
        settings: &SessionSettings,
    ) -> Result<(SessionSpec, Option<Arc<PluginRuntime>>), RpcError> {
        let env = lock(&self.env).clone();
        let (mut spec, runtime) = (self.host.spec)(
            &providers.registry,
            id,
            cwd,
            model,
            servers,
            &env,
            settings.system_prompt.as_deref(),
        )?;
        settings.apply(&mut spec);
        Ok((spec, runtime))
    }

    /// Opens `spec` as the client session `client_id` and returns its
    /// config options. Updates for it wait for
    /// [`Agent::session_announced`].
    fn open(
        &self,
        providers: &host::ProviderSnapshot,
        client_id: String,
        spec: SessionSpec,
        runtime: Option<Arc<PluginRuntime>>,
    ) -> Vec<SessionConfigOption> {
        let settings = Settings::of(&spec, &providers.registry);
        let options = config_options(&providers.models, &settings);
        let shown = Shown {
            settings: settings.clone(),
            catching_up: false,
            changed: Changed::default(),
            swallowed: 0,
        };
        lock(&self.shown).insert(spec.id, shown);
        lock(&self.held).insert(spec.id, HeldUpdates::default());
        lock(&self.ids).insert(client_id, spec.id);
        self.host.launch(spec, settings, runtime, self.connection);
        options
    }

    /// The layered config for the request's session workdir, or for the
    /// server's directory when the request names no known session.
    /// Read without validation: this serves diagnostics and the
    /// settings pages, so a broken config stays readable and fixable
    /// through the RPC surface.
    fn load_config(&self, req: &ConfigGetRequest) -> Result<Config, RpcError> {
        let workdir = req
            .session_id
            .as_deref()
            .and_then(|client_id| self.engine_id(client_id).ok())
            .and_then(|id| self.host.workdir(id));
        let dir = workdir.unwrap_or_else(|| {
            std::env::current_dir().unwrap_or_else(|_| std::path::PathBuf::from("."))
        });
        Config::load_layered_raw(&dir).map_err(|e| RpcError::internal(e.to_string()))
    }

    /// The runtime that serves the UI of `session`, or of the project at
    /// `cwd` without one, and the engine's id of the session.
    fn ui_runtime(
        &self,
        cwd: &str,
        session: Option<&str>,
    ) -> Result<(Option<Arc<PluginRuntime>>, Option<SessionId>), RpcError> {
        Ok(match session {
            Some(session) => {
                let id = self.engine_id(session)?;
                (self.host.session_runtime(id), Some(id))
            }
            None => (self.host.project(Path::new(cwd)), None),
        })
    }

    fn engine_id(&self, client_id: &str) -> Result<SessionId, RpcError> {
        lock(&self.ids)
            .by_client
            .get(client_id)
            .copied()
            .ok_or_else(|| RpcError::new(-32602, format!("unknown session {client_id}")))
    }

    /// `prompt` with its large pastes saved as files next to the
    /// recorded sessions.
    fn save_pastes(
        &self,
        prompt: Vec<kage_acp::acp::ContentBlock>,
    ) -> Vec<kage_acp::acp::ContentBlock> {
        let store = kage_session::BlobStore::of(&self.host.sessions);
        prompt
            .into_iter()
            .map(|block| saved_paste(block, &store))
            .collect()
    }

    /// Resolves a prompt without granting subagents root-session operations.
    /// Called under the bus lock so child settlement cannot pass admission.
    fn prompt_id(
        &self,
        req: &PromptRequest,
    ) -> Result<(SessionId, Option<Arc<AtomicBool>>), RpcError> {
        let ids = lock(&self.ids);
        if ids.read_only.contains_key(&req.session_id) {
            return Err(read_only_error(&req.session_id));
        }
        if let Some(id) = ids.by_client.get(&req.session_id) {
            return Ok((*id, None));
        }
        let id =
            ids.subagents.get(&req.session_id).copied().ok_or_else(|| {
                RpcError::new(-32602, format!("unknown session {}", req.session_id))
            })?;
        drop(ids);
        if req.delivery != Some(PromptDelivery::Steer) {
            return Err(RpcError::new(
                -32602,
                "live subagents only accept explicit steer delivery",
            ));
        }
        let expired = lock(&self.host.live)
            .steering_lifetime(id)
            .ok_or_else(|| RpcError::new(-32602, "subagent is no longer live"))?;
        Ok((id, Some(expired)))
    }

    fn external_session(&self, id: &str) -> Option<Arc<external::External>> {
        let sessions = lock(&self.host.external);
        if !lock(&self.ids).external.contains(id) {
            return None;
        }
        sessions.get(id).cloned()
    }

    // The config options of this connection's live external session,
    // empty when the session is not one.
    fn external_options(&self, id: &str) -> Vec<SessionConfigOption> {
        self.external_session(id)
            .map(|session| session.config_options())
            .unwrap_or_default()
    }

    /// Registers a load or resume of `id` that a later close can fence.
    fn open_fence(&self, id: &str) -> OpenFence {
        let opening = Arc::new(Opening::default());
        lock(&self.ids)
            .opening
            .entry(id.to_owned())
            .or_default()
            .push(Arc::clone(&opening));
        OpenFence {
            ids: Arc::clone(&self.ids),
            id: id.to_owned(),
            opening,
        }
    }

    fn release_external(&self, id: &str) -> bool {
        // Always acquire the host map before the connection ids, as in attach.
        // Detaching never blocks, so it can run under both locks.
        let mut sessions = lock(&self.host.external);
        let mut ids = lock(&self.ids);
        if !ids.external.remove(id) {
            return false;
        }
        if sessions
            .get(id)
            .is_some_and(|session| session.detach(self.connection))
        {
            sessions.remove(id);
        }
        true
    }

    fn attach_external(
        &self,
        id: &str,
        servers: &[kage_acp::acp::McpServer],
        fence: Option<&OpenFence>,
        history: bool,
    ) -> Result<Option<OpenReceipt>, RpcError> {
        // Declared before the locks so an unwind releases them before the
        // open fails, since failing takes the same locks.
        let mut open = ExternalOpen {
            host: Arc::clone(&self.host),
            ids: Arc::clone(&self.ids),
            id: id.to_owned(),
            ticket: None,
        };
        self.host.prune_external_sessions();
        let sessions = lock(&self.host.external);
        let Some(session) = sessions.get(id) else {
            lock(&self.ids).external.remove(id);
            return Ok(None);
        };
        if !servers.is_empty() {
            return Err(RpcError::new(
                -32602,
                "external sessions do not support downstream MCP servers",
            ));
        }
        let mut ids = lock(&self.ids);
        if self.disconnecting.load(Ordering::SeqCst) {
            return Err(RpcError::internal("client is disconnecting"));
        }
        if fence.is_some_and(OpenFence::is_closed) {
            return Err(RpcError::new(
                -32602,
                "the session was closed before it finished opening",
            ));
        }
        ids.external.retain(|id| sessions.contains_key(id));
        open.ticket = Some(if history {
            session.attach_load(self.connection, self.peer.clone())?
        } else {
            session.attach_open(self.connection, self.peer.clone())?
        });
        ids.external.insert(id.to_owned());
        drop(ids);
        drop(sessions);
        if let Some(ticket) = open.ticket.as_mut() {
            ticket.wait_history()?;
        }
        Ok(Some(Box::new(move || open.announce())))
    }

    /// The connection ended: stop delivering engine events to it, free
    /// what its prompts wait on, withdraw its open asks, and release
    /// every session it held. An ask whose session no other connection
    /// holds is denied, so the run goes on instead of waiting for a
    /// client that may never come back. The engine and its runs keep
    /// going for the connections that stay.
    fn disconnect_external(&self) {
        self.disconnecting.store(true, Ordering::SeqCst);
        let external: Vec<_> = lock(&self.ids).external.iter().cloned().collect();
        for id in external {
            self.release_external(&id);
        }
    }

    /// Releases the caller's native, read-only or unknown session. The
    /// release runs under the event hold, like a prompt's registration,
    /// so a racing prompt either reaches the engine before the close
    /// and its run answers it, or finds the session gone; it never
    /// lands on a closed session and waits forever.
    fn close_native(&self, req: &CloseSessionRequest) -> Result<CloseSessionResponse, RpcError> {
        let id = {
            let mut ids = lock(&self.ids);
            if ids.read_only.remove(&req.session_id).is_some() {
                return Ok(CloseSessionResponse {});
            }
            if ids.subagents.contains_key(&req.session_id) {
                return Err(RpcError::new(
                    -32602,
                    format!("{} is a subagent session", req.session_id),
                ));
            }
            ids.by_client.get(&req.session_id).copied()
        };
        let Some(id) = id else {
            return Err(RpcError::new(
                -32602,
                format!("unknown session {}", req.session_id),
            ));
        };
        let asks = lock(&self.asks).remove(&id).unwrap_or_default();
        for ask in asks {
            ask.stop();
        }
        let released = self.host.engine.hold_events(|| {
            let mut live = lock(&self.host.live);
            let mut ids = lock(&self.ids);
            let released = ids.remove_client(&req.session_id);
            if let Some(released) = released {
                live.release(released, self.connection);
            }
            drop(ids);
            drop(live);
            if let Some(released) = released {
                lock(&self.shown).remove(&released);
                lock(&self.held).remove(&released);
                lock(&self.closed).push(released);
            }
            released
        });
        if let Some(released) = released
            && !self.host.held(released)
        {
            // No connection is left to answer the asks parked under the
            // session, so they are declined and the session closes once
            // idle.
            self.host.decline_asks_under(released);
        }
        Ok(CloseSessionResponse {})
    }

    fn detach(&self) {
        self.host.news.stop_listening(self.connection);
        lock(&self.ui_watch).stop.store(true, Ordering::SeqCst);
        self.disconnect_external();
        self.host.engine.unsubscribe(self.subscription);
        self.host.release_prompts_of(self.connection);
        lock(&self.waiters).clear();
        lock(&self.deferred).clear();
        let asks: Vec<(SessionId, Ask)> = lock(&self.asks)
            .drain()
            .flat_map(|(session, asks)| asks.into_iter().map(move |ask| (session, ask)))
            .collect();
        let withdrawn: Vec<(SessionId, kage_core::protocol::RequestId, bool)> = asks
            .into_iter()
            .map(|(session, ask)| {
                let question = ask.is_question();
                (session, ask.stop(), question)
            })
            .collect();
        let sessions: Vec<SessionId> = lock(&self.ids).by_engine.keys().copied().collect();
        for id in sessions {
            self.host.release(id, self.connection);
        }
        for (session, request_id, question) in withdrawn {
            if self.host.held(session) {
                continue;
            }
            let kind = if question {
                CommandKind::AnswerQuestion {
                    request_id,
                    answers: None,
                }
            } else {
                CommandKind::ResolvePermission {
                    request_id,
                    decision: kage_core::protocol::PermissionDecision::Deny,
                }
            };
            self.host.engine.send(Command::to(session, kind));
        }
    }
}

impl Agent for CliAcpAgent {
    fn initialize(&self, req: InitializeRequest) -> InitializeResponse {
        let kage_client = req
            .client_capabilities
            .meta
            .as_ref()
            .is_some_and(|meta| meta.kage.is_some());
        if kage_client {
            self.host.news.listen(self.connection, self.peer.clone());
        }
        self.subagents.store(
            req.client_capabilities.supports_subagents(),
            Ordering::SeqCst,
        );
        self.kage_client.store(kage_client, Ordering::SeqCst);
        self.attempt_output.store(
            req.client_capabilities.supports_attempt_output(),
            Ordering::SeqCst,
        );
        self.history_window.store(
            req.client_capabilities.history_window().unwrap_or(0),
            Ordering::SeqCst,
        );
        InitializeResponse {
            protocol_version: PROTOCOL_VERSION,
            agent_capabilities: AgentCapabilities {
                load_session: true,
                steer: true,
                prompt_capabilities: PromptCapabilities {
                    image: true,
                    audio: true,
                    embedded_context: true,
                },
                mcp_capabilities: McpCapabilities {
                    http: true,
                    sse: false,
                },
                session_capabilities: SessionCapabilities {
                    list: Some(Supported {}),
                    resume: Some(Supported {}),
                    close: Some(Supported {}),
                },
            },
            agent_info: Some(Implementation {
                name: "kage".to_owned(),
                title: None,
                version: Some(kage_core::build::version().to_owned()),
            }),
            auth_methods: vec![],
            meta: Some(AgentMeta {
                kage: Some(KageAgentInfo {
                    services: None,
                    display: None,
                    cwd: host::project_dir().map(|dir| dir.display().to_string()),
                    config_options: self.default_options(),
                    external_sessions: external::SUPPORTED,
                }),
            }),
        }
    }

    fn new_session_with_receipt(&self, req: NewSessionRequest) -> OpenResult<NewSessionResponse> {
        let external = req
            .meta
            .as_ref()
            .and_then(|meta| meta.kage.as_ref())
            .and_then(|kage| kage.external_agent.clone());
        match external {
            Some(name) => self
                .new_external(&name, &req.cwd, &req.mcp_servers)
                .map(|(response, receipt)| (response, Some(receipt))),
            None => self.new_session(req).map(|response| (response, None)),
        }
    }

    fn new_session(&self, req: NewSessionRequest) -> Result<NewSessionResponse, RpcError> {
        if req
            .meta
            .as_ref()
            .and_then(|meta| meta.kage.as_ref())
            .and_then(|kage| kage.external_agent.as_deref())
            .is_some()
        {
            // External creation needs the receipt-aware callback.
            return Err(RpcError::new(
                -32602,
                "external agent sessions are temporarily unavailable",
            ));
        }
        let servers = editor_servers(&req.mcp_servers)?;
        let providers = self.host.providers();
        let model = match req
            .meta
            .as_ref()
            .and_then(|meta| meta.kage.as_ref())
            .and_then(|kage| kage.model.as_deref())
        {
            Some(model) => {
                providers.registry.resolve(model).map_err(|error| {
                    RpcError::new(
                        -32602,
                        format!("cannot resolve requested model {model}: {error}"),
                    )
                })?;
                model.to_owned()
            }
            None => providers.default_model.clone(),
        };
        let (path, mut header) =
            crate::plan_session_in(&self.host.sessions, Path::new(&req.cwd), &model, "");
        let id = header.session;
        let settings =
            SessionSettings::of(req.meta.as_ref(), self.kage_client.load(Ordering::SeqCst))?;
        let (mut spec, runtime) =
            self.session_spec(&providers, id, &req.cwd, &model, servers, &settings)?;
        header.cwd.clone_from(&spec.cx.workdir);
        header.system_prompt.clone_from(&spec.cx.system_prompt);
        if !settings.no_record {
            spec.recorder = Some(Recorder::planned(path, header, spec.plugins.clone()));
        }
        let config_options = self.open(&providers, id.to_string(), spec, runtime);
        Ok(NewSessionResponse {
            session_id: id.to_string(),
            config_options,
            modes: None,
        })
    }

    fn load_session(
        &self,
        req: LoadSessionRequest,
        ctx: &PromptContext,
    ) -> Result<LoadSessionResponse, RpcError> {
        if lock(&self.host.external).contains_key(&req.session_id) {
            return Err(RpcError::new(
                -32602,
                "external sessions must be opened over the native transport",
            ));
        }
        let config_options = self.open_recorded(
            &req.session_id,
            &req.cwd,
            &req.mcp_servers,
            Some(ctx),
            true,
            req.meta.as_ref(),
        )?;
        self.account_for(&req.session_id, req.meta.as_ref(), ctx)?;
        Ok(LoadSessionResponse {
            config_options,
            modes: None,
        })
    }

    fn list_sessions(&self, req: ListSessionsRequest) -> Result<ListSessionsResponse, RpcError> {
        list_page(&self.host.sessions, &req)
    }

    fn resume_session(
        &self,
        req: ResumeSessionRequest,
        ctx: &PromptContext,
    ) -> Result<ResumeSessionResponse, RpcError> {
        // External opens require the receipt-aware callback to order announcement
        // after the response. This legacy callback only opens native sessions.
        let config_options = self.open_recorded(
            &req.session_id,
            &req.cwd,
            &req.mcp_servers,
            Some(ctx),
            false,
            req.meta.as_ref(),
        )?;
        self.account_for(&req.session_id, req.meta.as_ref(), ctx)?;
        Ok(ResumeSessionResponse {
            config_options,
            modes: None,
        })
    }

    /// Unfenced: closes dispatched earlier cannot stop this resume. The
    /// dispatch loop uses [`Agent::resume_session_prepared`] instead.
    fn resume_session_with_receipt(
        &self,
        req: ResumeSessionRequest,
        ctx: &PromptContext,
    ) -> OpenResult<ResumeSessionResponse> {
        self.resume_session_prepared(req, ctx, None)
    }

    fn prepare_resume(&self, req: &ResumeSessionRequest) -> Option<Box<dyn std::any::Any + Send>> {
        Some(Box::new(self.open_fence(&req.session_id)))
    }

    fn prepare_load(&self, req: &LoadSessionRequest) -> Option<Box<dyn std::any::Any + Send>> {
        Some(Box::new(self.open_fence(&req.session_id)))
    }

    // An external session opened by a load shows its display history first.
    fn load_session_prepared(
        &self,
        req: LoadSessionRequest,
        ctx: &PromptContext,
        prepared: Option<Box<dyn std::any::Any + Send>>,
    ) -> OpenResult<LoadSessionResponse> {
        let fence = prepared.and_then(|prepared| prepared.downcast::<OpenFence>().ok());
        let (id, servers) = (&req.session_id, &req.mcp_servers);
        let receipt = match self.attach_external(id, servers, fence.as_deref(), true)? {
            Some(receipt) => Some(receipt),
            None => self.restore_external(id, servers, fence.as_deref(), true)?,
        };
        if let Some(receipt) = receipt {
            self.account_for(id, req.meta.as_ref(), ctx)?;
            return Ok((
                LoadSessionResponse {
                    config_options: self.external_options(id),
                    modes: None,
                },
                Some(receipt),
            ));
        }
        self.load_session(req, ctx).map(|response| (response, None))
    }

    fn resume_session_prepared(
        &self,
        req: ResumeSessionRequest,
        ctx: &PromptContext,
        prepared: Option<Box<dyn std::any::Any + Send>>,
    ) -> OpenResult<ResumeSessionResponse> {
        let fence = prepared.and_then(|prepared| prepared.downcast::<OpenFence>().ok());
        let (id, servers) = (&req.session_id, &req.mcp_servers);
        let receipt = match self.attach_external(id, servers, fence.as_deref(), false)? {
            Some(receipt) => Some(receipt),
            None => self.restore_external(id, servers, fence.as_deref(), false)?,
        };
        if let Some(receipt) = receipt {
            self.account_for(id, req.meta.as_ref(), ctx)?;
            return Ok((
                ResumeSessionResponse {
                    config_options: self.external_options(id),
                    modes: None,
                },
                Some(receipt),
            ));
        }
        self.resume_session(req, ctx)
            .map(|response| (response, None))
    }

    /// Releases the caller's attachment to `req.session_id`, closing
    /// the session when it was the last one and the session is idle.
    /// A subagent session is not attachable, so closing one answers
    /// invalid params.
    fn close_session(&self, req: CloseSessionRequest) -> Result<CloseSessionResponse, RpcError> {
        if self.release_external(&req.session_id) {
            return Ok(CloseSessionResponse {});
        }
        self.close_native(&req)
    }

    /// Fences resumes dispatched earlier and releases an external
    /// attachment before any later prompt or cancellation is dispatched.
    /// Releasing never blocks. Native sessions still close on the worker.
    fn fence_close(&self, req: &CloseSessionRequest) -> Option<Box<dyn std::any::Any + Send>> {
        let opens = lock(&self.ids)
            .opening
            .get(&req.session_id)
            .cloned()
            .unwrap_or_default();
        for open in &opens {
            open.closed.store(true, Ordering::SeqCst);
        }
        let fenced = !opens.is_empty();
        // A close that stopped a pending resume of an external session
        // took effect, so it answers like a release.
        let fence = if self.release_external(&req.session_id)
            || (fenced
                && (lock(&self.host.external).contains_key(&req.session_id)
                    || lock(&self.host.restoring).contains(&req.session_id)))
        {
            CloseFence::External
        } else {
            CloseFence::Native(opens)
        };
        Some(Box::new(fence))
    }

    fn close_session_fenced(
        &self,
        req: CloseSessionRequest,
        fence: Option<Box<dyn std::any::Any + Send>>,
    ) -> Result<CloseSessionResponse, RpcError> {
        match fence.and_then(|fence| fence.downcast::<CloseFence>().ok()) {
            Some(fence) => match *fence {
                CloseFence::External => Ok(CloseSessionResponse {}),
                CloseFence::Native(opens) => {
                    for open in opens {
                        open.wait_finished();
                    }
                    self.close_native(&req)
                }
            },
            None => self.close_session(req),
        }
    }

    fn set_config_option(
        &self,
        req: SetSessionConfigOptionRequest,
    ) -> Result<SetSessionConfigOptionResponse, RpcError> {
        if let Some(session) = self.external_session(&req.session_id) {
            let config_options =
                session.set_config_option(self.connection, &req.config_id, &req.value)?;
            return Ok(SetSessionConfigOptionResponse {
                config_options: Some(config_options),
            });
        }
        if lock(&self.ids).read_only.contains_key(&req.session_id) {
            return Err(read_only_error(&req.session_id));
        }
        let id = self.engine_id(&req.session_id)?;
        let (commands, config_options) = {
            let mut shown = lock(&self.shown);
            let shown = shown.get_mut(&id).ok_or_else(|| {
                RpcError::new(-32602, format!("unknown session {}", req.session_id))
            })?;
            let providers = self.host.providers();
            let commands = shown.settings.apply(
                &providers.models,
                &providers.registry,
                &req.config_id,
                &req.value,
            )?;
            shown.catching_up = true;
            shown.changed.absorb(&commands);
            shown.swallowed = 0;
            (commands, config_options(&providers.models, &shown.settings))
        };
        for command in commands {
            self.host.engine.send(Command::to(id, command));
        }
        Ok(SetSessionConfigOptionResponse {
            config_options: Some(config_options),
        })
    }

    fn config_get(&self, req: ConfigGetRequest) -> Result<ConfigGetResult, RpcError> {
        let mut config = self.load_config(&req)?;
        let own = Config::load_default_raw().map_err(|e| RpcError::internal(e.to_string()))?;
        let project_servers = config_set::project_servers(own, &config);
        redact_secrets(&mut config);
        let package_agents = crate::packages::add_acp_agents(&mut config.clone());
        let store =
            crate::auth::AuthStore::load().unwrap_or_else(|_| crate::auth::AuthStore::empty());
        let provider_keys = probe::provider_keys(&config, &store);
        let plugin_dir = crate::plugins_dir().ok();
        let installed_plugins = plugin_dir
            .as_deref()
            .map(|dir| installed_plugins(dir, &config.plugins))
            .unwrap_or_default();
        Ok(ConfigGetResult {
            providers: config.providers,
            mcp: config.mcp,
            project_servers,
            permissions: config.permissions,
            plugins: config.plugins,
            ui: config.ui,
            acp: config.acp,
            desktop: config.desktop,
            marks: crate::state::marks(),
            package_agents,
            installed_plugins,
            plugin_dir: plugin_dir.map(|dir| dir.display().to_string()),
            provider_keys,
        })
    }

    /// Writes the entry into the user config and answers with the
    /// snapshot after it. An edited `providers` section and the mode
    /// sessions start in are reloaded at once; MCP servers, other
    /// permissions and plugins apply to sessions opened after the write.
    fn config_set(&self, req: ConfigSetRequest) -> Result<ConfigGetResult, RpcError> {
        let path =
            Config::default_path().ok_or_else(|| RpcError::internal("no user config directory"))?;
        match req.listed {
            Some(on) => {
                let plugins = crate::plugins_dir().map_err(RpcError::internal)?;
                config_set::set_listed(&path, &plugins, &req.path, req.value.as_ref(), on)?;
            }
            None => config_set::set(&path, &req.path, req.value.as_ref())?,
        }
        self.host.news.config();
        let path: Vec<&str> = req.path.iter().map(String::as_str).collect();
        if matches!(
            path[..],
            ["providers" | "acp", ..] | ["permissions", "mode"]
        ) {
            self.host.reload_providers().map_err(RpcError::internal)?;
            self.host.fetch_missing_lists();
        }
        self.config_get(ConfigGetRequest {
            session_id: req.session_id,
        })
    }

    /// Lists the provider's models with the user config and saved keys
    /// filling what the probe leaves out, or connects to the saved MCP
    /// server or ACP agent the request names. Only specs already saved
    /// in the user config are probed: a request's own command line and
    /// environment never run, so a leaked token cannot spawn processes.
    fn config_test(&self, req: ConfigTestRequest) -> Result<ConfigTestResult, RpcError> {
        let config = Config::load_default_raw().map_err(|e| RpcError::internal(e.to_string()))?;
        if let Some(provider) = &req.provider {
            let store =
                crate::auth::AuthStore::load().unwrap_or_else(|_| crate::auth::AuthStore::empty());
            return Ok(probe::probe(provider, &config, &store));
        }
        let path =
            Config::default_path().ok_or_else(|| RpcError::internal("no user config directory"))?;
        if let Some(mcp) = &req.mcp {
            return test_saved_mcp(&path, &mcp.name);
        }
        if let Some(acp) = &req.acp {
            return test_saved_acp(&path, &acp.name);
        }
        Err(RpcError::new(
            -32602,
            "name a provider, MCP server or ACP agent to test",
        ))
    }

    /// Rebuilds providers and choices from local configuration and caches.
    fn providers_reload(&self) -> Result<serde_json::Value, RpcError> {
        self.host.reload_providers().map_err(RpcError::internal)?;
        Ok(serde_json::json!({}))
    }

    fn auth_set(&self, req: AuthSetRequest) -> Result<serde_json::Value, RpcError> {
        if req.provider.is_empty() {
            return Err(RpcError::new(-32602, "name the provider the key is for"));
        }
        let key = req.key.filter(|key| !key.trim().is_empty());
        crate::auth::AuthStore::update(|store| match &key {
            Some(key) => {
                store.set_api_key(&req.provider, key.trim());
            }
            None => {
                store.remove(&req.provider);
            }
        })
        .map_err(RpcError::internal)?;
        self.host.news.config();
        self.host.reload_providers().map_err(RpcError::internal)?;
        self.host.fetch_missing_lists();
        Ok(serde_json::json!({}))
    }

    fn providers_directory(&self, req: DirectoryRequest) -> Result<DirectoryResult, RpcError> {
        directory::directory(&req)
    }

    fn folders(&self, req: FoldersRequest) -> Result<FoldersResult, RpcError> {
        folders::folders(&req, &self.host.sink())
    }

    fn marks_set(&self, req: MarksSetRequest) -> Result<Marks, RpcError> {
        let marks = crate::state::set_marks(&req).map_err(RpcError::internal)?;
        self.host.news.config();
        Ok(marks)
    }

    fn themes(&self, _req: ThemesRequest) -> Result<ThemesResult, RpcError> {
        let config = Config::load_default_raw().unwrap_or_default();
        let mut found = ThemesResult::default();
        for dir in crate::packages::theme_dirs(&config.plugins) {
            let more = kage_tui::theme::user_themes(&dir);
            for theme in more.themes {
                if found.themes.iter().all(|known| known.name != theme.name) {
                    found.themes.push(theme);
                }
            }
            found.skipped.extend(more.skipped);
        }
        found.themes.sort_by(|a, b| a.name.cmp(&b.name));
        Ok(found)
    }

    fn plugin_remove(&self, req: PluginRemoveRequest) -> Result<serde_json::Value, RpcError> {
        let dir = crate::plugins_dir().map_err(RpcError::internal)?;
        let config =
            Config::default_path().ok_or_else(|| RpcError::internal("no user config directory"))?;
        plugin_files::remove(&dir, &config, &req)?;
        self.host.news.config();
        Ok(serde_json::json!({}))
    }

    fn registry_search(
        &self,
        req: RegistrySearchRequest,
    ) -> Result<RegistrySearchResult, RpcError> {
        plugin_registry::search(&req)
    }

    fn registry_install(
        &self,
        req: RegistryInstallRequest,
    ) -> Result<RegistryInstallResult, RpcError> {
        let installed = plugin_registry::install(&req)?;
        self.host.news.config();
        Ok(installed)
    }

    fn session_fork(&self, req: SessionForkRequest) -> Result<SessionForkResponse, RpcError> {
        self.fork_recorded(&req)
    }

    fn session_export(&self, req: SessionRequest) -> Result<SessionExportResponse, RpcError> {
        self.export_recorded(&req.session_id)
    }

    fn session_undo(&self, req: SessionRequest) -> Result<SessionUndoResponse, RpcError> {
        self.undo(&req.session_id)
    }

    fn session_restore(&self, req: RestoreFilesRequest) -> Result<RestoreFilesResponse, RpcError> {
        self.restore_files(&req)
    }

    fn session_rewind(&self, req: SessionRewindRequest) -> Result<SessionUndoResponse, RpcError> {
        self.rewind(req)
    }

    fn session_prompts(&self, req: SessionRequest) -> Result<SessionPromptsResponse, RpcError> {
        self.prompts(&req.session_id)
    }

    fn session_usage(&self, req: SessionRequest) -> Result<SessionUsageResponse, RpcError> {
        self.usage(&req.session_id)
    }

    fn session_history(
        &self,
        req: SessionHistoryRequest,
    ) -> Result<SessionHistoryResponse, RpcError> {
        self.history(&req)
    }

    fn session_delete(&self, req: SessionRequest) -> Result<serde_json::Value, RpcError> {
        self.delete(&req.session_id)
    }

    fn session_shell(&self, req: ShellRequest) -> Result<serde_json::Value, RpcError> {
        let id = self.engine_id(&req.session_id)?;
        let command = CommandKind::Shell {
            command: req.command,
        };
        self.host.engine.send(Command::to(id, command));
        Ok(serde_json::json!({}))
    }

    fn prompt_withdraw(&self, req: WithdrawRequest) -> Result<PromptWithdrawn, RpcError> {
        self.withdraw(&req)
    }

    fn ui_attach(&self, req: UiAttachRequest) -> Result<UiSnapshot, RpcError> {
        // Held across the whole attach, so two attaches of one
        // connection resolve, replace their watchers and answer in the
        // order the host processed them.
        let mut ui_watch = lock(&self.ui_watch);
        if req.attach_id <= ui_watch.high {
            return Err(RpcError::new(
                -32602,
                format!(
                    "attach id {} is not newer than {}",
                    req.attach_id, ui_watch.high
                ),
            ));
        }
        // Counted before the runtime resolves: a failed attach still
        // spent its id, so a retry must name a newer one.
        ui_watch.high = req.attach_id;
        let (runtime, session) = self.ui_runtime(&req.cwd, req.session_id.as_deref())?;
        let (marker, snapshot) = ui::begin(runtime.as_deref());
        let stop = Arc::new(AtomicBool::new(false));
        ui::watch(ui::Watch {
            host: Arc::clone(&self.host),
            cwd: req.cwd,
            session,
            runtime,
            attach_id: req.attach_id,
            marker,
            sent: snapshot.clone(),
            peer: self.peer.clone(),
            stop: Arc::clone(&stop),
        });
        ui_watch.stop.store(true, Ordering::SeqCst);
        ui_watch.stop = stop;
        Ok(snapshot)
    }

    /// Runs a package command for the client. A command that fails
    /// answers with the error to show, not as a failed request.
    fn ui_complete(&self, req: UiCompleteRequest) -> Result<UiCompletions, RpcError> {
        let (runtime, session) = self.ui_runtime(&req.cwd, req.session_id.as_deref())?;
        let packages = runtime.as_deref().and_then(|runtime| runtime.packages());
        let offers = packages.map(|packages| packages.complete(&req.text, session));
        let items = offers.unwrap_or_default().into_iter();
        Ok(UiCompletions {
            items: items
                .map(|offer| UiCompletion {
                    value: offer.value,
                    label: offer.label,
                    detail: offer.detail,
                    replaces: offer.replaces,
                })
                .collect(),
        })
    }

    fn ui_command(&self, req: UiCommandRequest) -> Result<UiOutput, RpcError> {
        let (runtime, session) = self.ui_runtime(&req.cwd, req.session_id.as_deref())?;
        let packages = runtime.as_deref().and_then(|runtime| runtime.packages());
        let Some(packages) = packages else {
            return Err(RpcError::new(-32602, "no packages are loaded"));
        };
        let show = |kind: &'static str, payload| ui::show_dialog(&self.peer, kind, payload);
        Ok(
            match packages.command(&req.name, &req.args, session, &show) {
                Ok(reply) => UiOutput {
                    text: reply.shown,
                    insert: reply.inserted,
                    is_error: false,
                },
                Err(text) => UiOutput {
                    text,
                    is_error: true,
                    ..UiOutput::default()
                },
            },
        )
    }

    fn mcp_restart(&self, req: McpRestartRequest) -> Result<serde_json::Value, RpcError> {
        let id = self.engine_id(&req.session_id)?;
        let command = CommandKind::RestartMcp { server: req.server };
        self.host.engine.send(Command::to(id, command));
        Ok(serde_json::json!({}))
    }

    /// Asks the engine to compact the session now. The result reaches
    /// the client as the compaction's updates.
    fn session_compact(&self, req: SessionRequest) -> Result<serde_json::Value, RpcError> {
        let id = self.engine_id(&req.session_id)?;
        self.host.engine.send(Command::to(id, CommandKind::Compact));
        Ok(serde_json::json!({}))
    }

    fn media_read(
        &self,
        req: kage_acp::acp::MediaReadRequest,
    ) -> Result<kage_acp::acp::MediaReadResponse, RpcError> {
        self.read_media(&req)
    }

    fn models_list(&self) -> Result<ModelsResponse, RpcError> {
        Ok(ModelsResponse {
            providers: models::catalog(&self.host.registry()),
            config_options: self.default_options(),
        })
    }

    fn options_list(&self, req: ConfigGetRequest) -> Result<OptionsResponse, RpcError> {
        Ok(registry::entries(&self.load_config(&req)?))
    }

    /// Writes the option into the user config. A project config that
    /// sets the same key still wins, which the answer shows.
    fn option_set(&self, req: OptionSetRequest) -> Result<OptionsResponse, RpcError> {
        let path =
            Config::default_path().ok_or_else(|| RpcError::internal("no user config directory"))?;
        registry::set(&path, &req)?;
        self.host.news.config();
        self.options_list(ConfigGetRequest::default())
    }

    /// Saves an image or audio clip the model or a tool produced. The
    /// engine reports where it went, or why it could not, as a notice
    /// on the session.
    fn image_save(&self, req: ImageSaveRequest) -> Result<serde_json::Value, RpcError> {
        let id = self.engine_id(&req.session_id)?;
        self.host.engine.send(Command::to(
            id,
            CommandKind::Media {
                action: kage_core::protocol::ImageAction::Save,
                sha256: Some(req.sha256),
                path: req.path.map(std::path::PathBuf::from),
            },
        ));
        Ok(serde_json::json!({}))
    }

    fn session_rename(&self, req: SessionRenameRequest) -> Result<serde_json::Value, RpcError> {
        let id = self.engine_id(&req.session_id)?;
        let title = req.title.trim();
        if title.is_empty() {
            return Err(RpcError::new(-32602, "a title needs text"));
        }
        self.host.engine.send(Command::to(
            id,
            CommandKind::SetTitle {
                title: title.to_owned(),
            },
        ));
        Ok(serde_json::json!({}))
    }

    /// Continues swarm children of the session. Answers once the engine
    /// checked and attached every member: one that is not a swarm child
    /// of the session, or is still working, refuses the whole request.
    /// The members' results reach the session once all have reported.
    fn swarm_resume(&self, req: SwarmResumeRequest) -> Result<SwarmResumeResponse, RpcError> {
        let id = self.engine_id(&req.session_id)?;
        let mut members = BTreeMap::new();
        for (key, prompt) in req.members {
            let child = key
                .parse::<ulid::Ulid>()
                .map(SessionId)
                .map_err(|_| RpcError::new(-32602, format!("{key} is not a session id")))?;
            members.insert(child, prompt);
        }
        let resumed = self
            .host
            .engine
            .resume_swarm(id, members)
            .map_err(|text| RpcError::new(-32602, text))?;
        Ok(SwarmResumeResponse {
            resumed: resumed.iter().map(ToString::to_string).collect(),
        })
    }

    fn fs(&self, req: FsRequest) -> Result<FsResult, RpcError> {
        let id = self.engine_id(&req.session_id)?;
        let workdir = self
            .host
            .workdir(id)
            .ok_or_else(|| RpcError::new(-32602, format!("unknown session {}", req.session_id)))?;
        let permissions = Config::load_layered(&workdir)
            .map_err(|e| RpcError::internal(format!("config: {e}")))?
            .permissions;
        fs::handle(&workdir, &permissions, &req)
    }

    fn prepare_prompt(
        &self,
        req: &PromptRequest,
    ) -> Result<Option<Box<dyn std::any::Any + Send>>, RpcError> {
        let sessions = lock(&self.host.external);
        let ids = lock(&self.ids);
        if !ids.external.contains(&req.session_id) {
            return Ok(None);
        }
        let session = sessions
            .get(&req.session_id)
            .cloned()
            .ok_or_else(|| RpcError::new(-32602, "external session is unavailable"))?;
        let ticket = session.register_prompt(self.connection)?;
        Ok(Some(Box::new(PreparedExternalPrompt { session, ticket })))
    }

    fn prompt_prepared(
        &self,
        mut req: PromptRequest,
        ctx: &PromptContext,
        prepared: Option<Box<dyn std::any::Any + Send>>,
    ) -> Result<PromptResponse, RpcError> {
        let Some(prepared) = prepared else {
            return self.prompt(req, ctx);
        };
        let prepared = prepared
            .downcast::<PreparedExternalPrompt>()
            .map_err(|_| RpcError::internal("invalid prepared external prompt"))?;
        if ctx.start(|| ()).is_none() {
            return Ok(PromptResponse {
                stop_reason: StopReason::Cancelled,
            });
        }
        req.prompt = self.save_pastes(req.prompt);
        let answer = prepared.session.prompt(prepared.ticket, req);
        self.host.news.sessions();
        answer
    }

    fn prompt(&self, req: PromptRequest, ctx: &PromptContext) -> Result<PromptResponse, RpcError> {
        let end = self.host.engine.hold_events(|| {
            let (id, expired) = self.prompt_id(&req)?;
            let blocks = if self.host.records(id) == Some(false) {
                req.prompt
            } else {
                self.save_pastes(req.prompt)
            };
            let content: Vec<Content> = blocks.into_iter().map(prompt_content).collect();
            let named = req.message_id.as_deref().and_then(message_id);
            let unused = |named: &MessageId| lock(&self.host.live).sender_of(id, *named).is_none();
            let prompt = Prompt {
                id: named.filter(unused).unwrap_or_default(),
                content,
            };
            let delivery = match req.delivery {
                Some(PromptDelivery::Steer) => Delivery::Steer,
                Some(PromptDelivery::Interrupt) => Delivery::Interrupt,
                Some(PromptDelivery::Queue) | None => Delivery::Queue,
            };
            Ok::<_, RpcError>(ctx.start(|| {
                if !self.host.claim_prompt(id, self.connection) {
                    return Err(RpcError::new(
                        kage_acp::acp::SESSION_BUSY,
                        "session is busy; wait for the running prompt to finish",
                    ));
                }
                let (done, end) = crossbeam_channel::unbounded();
                let mut waiters = lock(&self.waiters);
                let busy = waiters.get(&id).is_some_and(|pending| !pending.is_empty())
                    || lock(&self.host.live).run_in_flight(id);
                let pending = PendingPrompt {
                    id: prompt.id,
                    done: done.clone(),
                };
                if busy && delivery != Delivery::Steer {
                    drop(waiters);
                    let mut deferred = lock(&self.deferred);
                    let queue = deferred.entry(id).or_default();
                    if delivery == Delivery::Interrupt {
                        queue.push_front(pending);
                    } else {
                        queue.push_back(pending);
                    }
                } else {
                    waiters.entry(id).or_default().push(pending);
                    drop(waiters);
                }
                lock(&self.host.live).prompt_sent(id, prompt.id, self.connection);
                let admission = if let Some(expired) = expired {
                    let sent = prompt.id;
                    let accepted = self
                        .host
                        .engine
                        .steer_child(id, prompt, Arc::clone(&expired));
                    Some((id, sent, expired, done, accepted))
                } else {
                    self.host
                        .engine
                        .send(Command::to(id, CommandKind::Prompt { prompt, delivery }));
                    None
                };
                Ok((end, admission))
            }))
        })?;
        let end = match end {
            Some(result) => result?,
            None => {
                return Ok(PromptResponse {
                    stop_reason: StopReason::Cancelled,
                });
            }
        };
        let (end, admission) = end;
        if let Some((id, sent, expired, done, accepted)) = admission {
            let accepted = accepted.recv();
            if accepted != Ok(true) {
                self.host.engine.hold_events(|| {
                    let mut waiters = lock(&self.waiters);
                    if let Some(pending) = waiters.get_mut(&id) {
                        pending.retain(|waiter| !waiter.done.same_channel(&done));
                        if pending.is_empty() {
                            waiters.remove(&id);
                        }
                    }
                    let mut live = lock(&self.host.live);
                    live.forget_prompt(id, sent);
                    if !waiters.contains_key(&id) {
                        live.release_child_prompt(id, self.connection, &expired);
                    }
                });
                return Err(if accepted.is_err() {
                    RpcError::internal("engine stopped")
                } else {
                    RpcError::new(-32602, "subagent no longer accepts live steering")
                });
            }
        }
        end.recv()
            .map_err(|_| RpcError::internal("engine stopped"))?
            .answer()
    }

    fn cancel(&self, session_id: &str) {
        if let Some(session) = self.external_session(session_id) {
            session.cancel(self.connection);
            return;
        }
        let id = {
            let ids = lock(&self.ids);
            ids.by_client
                .get(session_id)
                .or_else(|| ids.subagents.get(session_id))
                .copied()
        };
        if let Some(id) = id {
            self.host.engine.send(Command::to(id, CommandKind::Cancel));
        }
    }

    fn session_announced(&self, session_id: &str) {
        let Some(id) = lock(&self.ids).by_client.get(session_id).copied() else {
            return;
        };
        let held = lock(&self.held).remove(&id).unwrap_or_default();
        bridge::flush_held(&self.peer, session_id, held);
    }

    fn disconnecting(&self) {
        self.disconnect_external();
    }

    fn detached(&self) {
        self.detach();
    }

    fn environment(&self, vars: BTreeMap<String, String>) {
        if !self.takes_env.load(Ordering::SeqCst) {
            return;
        }
        let vars = vars
            .into_iter()
            .map(|(name, value)| (name.into(), value.into()))
            .collect();
        *lock(&self.env) = Environment::captured(vars);
    }
}

/// Probes the `mcp.servers.<name>` entry saved in the user config at
/// `path`: the request names the server and nothing else, so only what
/// is on file is ever spawned. A name with no saved entry is invalid
/// params.
fn test_saved_mcp(path: &Path, name: &str) -> Result<ConfigTestResult, RpcError> {
    let invalid = |message: String| RpcError::new(-32602, message);
    let saved = saved_entry(path, &["mcp", "servers", name])?
        .ok_or_else(|| invalid(format!("save the server `{name}`, then test it")))?;
    let spec = serde_json::from_value::<McpSpec>(saved).map_err(|e| invalid(e.to_string()))?;
    Ok(probe::probe_mcp(name, &spec))
}

/// Probes the `acp.agents.<name>` entry saved in the user config at
/// `path`, command and environment included, the same way: an unsaved
/// name is refused instead of running a request-supplied command line.
fn test_saved_acp(path: &Path, name: &str) -> Result<ConfigTestResult, RpcError> {
    let invalid = |message: String| RpcError::new(-32602, message);
    let saved = saved_entry(path, &["acp", "agents", name])?
        .ok_or_else(|| invalid(format!("save the agent `{name}`, then test it")))?;
    let agent = serde_json::from_value::<kage_core::config::AcpAgent>(saved)
        .map_err(|e| invalid(e.to_string()))?;
    Ok(probe::probe_acp(&agent))
}

/// The JSON value the user config at `path` holds at `keys`, or `None`
/// when the file or the entry is not there.
fn saved_entry(path: &Path, keys: &[&str]) -> Result<Option<serde_json::Value>, RpcError> {
    let settings = kage_core::config::files::UserFiles::read(path)
        .map_err(|e| RpcError::internal(e.to_string()))?
        .settings();
    let Some((first, rest)) = keys.split_first() else {
        return Ok(None);
    };
    let entry = settings
        .get(*first)
        .and_then(|first| rest.iter().try_fold(first, |entry, key| entry.get(*key)));
    Ok(entry.cloned())
}

/// A completed turn that hit the output-token cap surfaces as `MaxTokens`
/// so editors can warn the reply was cut off; every other ending is an
/// ordinary turn.
fn stop_reason(last: Option<CoreStopReason>) -> StopReason {
    match last {
        Some(CoreStopReason::MaxTokens) => StopReason::MaxTokens,
        _ => StopReason::EndTurn,
    }
}

#[cfg(test)]
mod tests;

/// The error for a prompt or a setting change sent to `session_id`, which
/// this connection only reads.
fn read_only_error(session_id: &str) -> RpcError {
    RpcError::new(
        -32602,
        format!(
            "{session_id} is read-only here: it is an agent's session, or another kage process records it"
        ),
    )
}
