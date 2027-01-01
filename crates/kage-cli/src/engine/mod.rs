//! The session host every frontend drives.
//!
//! Clients send [`Command`]s and observe [`kage_core::protocol::Envelope`]s
//! through subscribers. A dispatcher thread owns the sessions and never
//! blocks on a run: each run executes on its own thread and hands its
//! context back when it ends. MCP restarts and list reloads run off the
//! dispatcher too: at the start of a run on its thread, or on a worker
//! thread for a restart of an idle session. Permission questions travel
//! over the same channels: the engine publishes `PermissionRequested` and
//! a client answers with `ResolvePermission`.

mod agent_tool;
mod agents;
mod bus;
pub(crate) mod checkpoints;
#[cfg_attr(
    not(test),
    expect(
        dead_code,
        reason = "only the reference generators read the catalog until composition goes live"
    )
)]
pub(crate) mod component_catalog;
/// The pure composition layer check. Nothing at startup reads it, so
/// only tests reach it until a later task cuts over.
#[cfg_attr(
    not(test),
    expect(
        dead_code,
        reason = "only tests reach the composition check until composition goes live"
    )
)]
pub(crate) mod composition;
mod cost;
mod edit_image_tool;
mod image_tool;
pub(crate) mod images;
mod mailbox_tool;
mod mcp;
pub(crate) mod media_tool;
mod music_tool;
mod numbers;
mod plan_tool;
mod plugin_tools;
mod question_tool;
mod recorder;
mod runner;
pub(crate) mod session_effects;
pub(crate) mod sessions;
mod shell;
mod speech_tool;
mod swarm_tool;
#[cfg(test)]
pub(crate) mod test_plugins;
mod tool_calls;
mod worktree;

use checkpoints::Turn;

use std::collections::{BTreeMap, BTreeSet, HashMap, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, mpsc};
use std::thread;
use std::time::{Duration, Instant};

use kage_core::agent_report::AgentLimit;
use kage_core::agents::AgentDefs;
use kage_core::config::Config;
use kage_core::environment::Environment;
use kage_core::options::{OptionStore, OptionValue};
use kage_core::permissions::PermissionMode;
use kage_core::protocol::{
    ASK_USER_QUESTION_TOOL, Command, CommandKind, Delivery, EXIT_PLAN_TOOL, HostEvent, NoticeLevel,
    PermissionDecision, RequestId, RunOutcome, SessionState, TurnEnd, Usage,
};
use kage_core::sync::lock;
use kage_core::{
    CancelFlag, Content, LoopError, Message, OutputLimits, Prompt, Role, SessionId, ThinkingLevel,
    TokenUsage, ToolCallId, ToolOutput,
};
use kage_loop::{AgentContext, LoopConfig};
use kage_mcp::{McpError, McpManager};
use kage_plugin::session_plugins::SessionPlugins;
use kage_provider::ProviderRegistry;
use kage_tools::{Tool, ToolRegistry};

use self::swarm_tool::SwarmInfo;

pub(crate) use bus::{Subscriber, SubscriptionId, answering};
pub(crate) use cost::{models_from_replay, usage_from_replay};
pub(crate) use media_tool::WithMediaTools;
pub(crate) use recorder::Recorder;
pub(crate) use sessions::{busy, render_session_markdown, unsaved_refusal};

use agent_tool::{AGENT_TOOL, AgentTool, Spawn};
use agents::{AgentLink, CheckedOut, SwarmResumed, depth_of};
use bus::Bus;
use mailbox_tool::{MAILBOX_TOOL, MailboxTool};
use mcp::{McpDone, restart_failed};
use plan_tool::ExitPlanTool;
use plugin_tools::PluginTools;
use question_tool::{Answers, QuestionTool, Questions};
use runner::{Budget, Charge, Finished, Inbox, Limits, McpLease, Run, Spend, Steering, Work};
use shell::ShellDone;
use swarm_tool::{SWARM_TOOL, SwarmTool};

use crate::permissions::{Asker, PermissionGate, PermissionPrompt};

fn delegation_available(depth: u8, max_depth: u8) -> bool {
    depth < max_depth
}

fn question_available(interactive: bool, child: bool) -> bool {
    interactive && !child
}

pub(crate) use edit_image_tool::EDIT_IMAGE_TOOL;

/// Tools built per run into a copy of the session registry rather than
/// into it, so a `tools.<name>` table for one is not a typo.
const PER_RUN_TOOLS: [&str; 5] = [
    AGENT_TOOL,
    SWARM_TOOL,
    MAILBOX_TOOL,
    ASK_USER_QUESTION_TOOL,
    EXIT_PLAN_TOOL,
];
pub(crate) use image_tool::GENERATE_IMAGE_TOOL;
pub(crate) use music_tool::GENERATE_MUSIC_TOOL;
pub(crate) use speech_tool::GENERATE_SPEECH_TOOL;

/// The tools that only start or message agents, whose own calls pass the
/// permission gate.
pub(crate) const DELEGATION_TOOLS: [&str; 3] = [AGENT_TOOL, SWARM_TOOL, MAILBOX_TOOL];

/// Media tools whose endpoint credentials can be saved by name.
pub(crate) const MEDIA_TOOLS: &[&str] = &[
    GENERATE_IMAGE_TOOL,
    EDIT_IMAGE_TOOL,
    GENERATE_SPEECH_TOOL,
    GENERATE_MUSIC_TOOL,
];

/// A session to host, with the resources its runs use.
pub(crate) struct SessionSpec {
    pub id: SessionId,
    /// Provider-qualified model id.
    pub model: String,
    pub cx: AgentContext,
    /// Billable totals restored from the recording, separate from inherited context.
    pub initial_usage: Option<Usage>,
    pub recorder: Option<Recorder>,
    pub tools: ToolRegistry,
    pub plugins: Option<Arc<dyn SessionPlugins>>,
    pub gate: PermissionGate,
    pub loop_cfg: LoopConfig,
    /// MCP servers whose tools are in `tools`. Restarts and list changes
    /// are applied at the start of each run, on the run thread.
    pub mcp: Option<McpManager>,
    /// Whether a client answers permission requests. Without one, `ask`
    /// verdicts are refused.
    pub interactive: bool,
    /// Program user `!` commands and the shell tool run with, from
    /// `shell.program`. `None` uses the platform default.
    pub shell: Option<String>,
    /// Where the files each turn changes are kept. `None` keeps none.
    pub checkpoints: Option<PathBuf>,
    /// How to title the session's first exchange, until a title is
    /// recorded. `None` generates none.
    pub title: Option<crate::title::Style>,
    /// The recording already carries a title entry, so generation would
    /// only duplicate it. A resumed session without one retries here.
    pub has_title: bool,
    /// Swarm mode is on, as the resumed session left it.
    pub swarm: bool,
    /// Agent definitions and limits. `None` means no `agent` tool.
    pub agents: Option<AgentSetup>,
}

/// What the `agent` and `swarm` tools may start, shared by a whole
/// session tree.
#[derive(Clone)]
pub(crate) struct AgentSetup {
    pub defs: Arc<AgentDefs>,
    /// How deep agents may nest. 0 turns the `agent` tool off.
    pub max_depth: u8,
    /// How many agents run at once. Further agents wait their turn.
    pub max_running: usize,
    /// Most items one `swarm` call may start.
    pub swarm_max_items: usize,
    /// Overall deadline for one `swarm` call, in milliseconds.
    pub swarm_timeout_ms: u64,
    /// Whether the main session may start background agents, and what
    /// it does with their results while idle.
    pub background: Background,
    /// Model agents run when neither the call nor the definition names
    /// one. `None` uses the parent's.
    pub model: Option<String>,
    /// Thinking level agents run with when neither the call nor the
    /// definition names one. `None` uses the parent's.
    pub thinking: Option<ThinkingLevel>,
    /// Turns one agent run may take, unless its definition says. 0
    /// means no limit.
    pub max_turns: u32,
    /// How long one agent run may take, unless its definition says.
    pub timeout: Option<Duration>,
    /// Tokens all agents of one main session may use between two user
    /// prompts. 0 means no limit.
    pub budget: u64,
}

/// What a main session does with a background agent's result that
/// arrives while it is idle.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Background {
    /// No background agents. Print mode, whose process ends with its
    /// run.
    Off,
    /// Keep the result until the next prompt starts a run. Editors
    /// over ACP, which cannot show a run nobody prompted.
    Hold,
    /// Start a run to read the result. The TUI and kage clients.
    Wake,
}

impl AgentSetup {
    /// `defs` with the limits of `config`'s `agents` table, where an
    /// out-of-range value falls back to its default.
    pub(crate) fn from_config(defs: AgentDefs, config: &Config, background: Background) -> Self {
        let (options, _) = OptionStore::from_config(config);
        Self::from_options(defs, &options, background)
    }

    /// `defs` with the agent limits of `options`.
    pub(crate) fn from_options(
        defs: AgentDefs,
        options: &OptionStore,
        background: Background,
    ) -> Self {
        let int = |name: &str| options.get(name).and_then(OptionValue::as_int).unwrap_or(0);
        let text = |name: &str| {
            options
                .get(name)
                .and_then(OptionValue::as_str)
                .filter(|value| *value != "inherit")
        };
        let timeout = u64::try_from(int("agent_timeout")).unwrap_or(0);
        Self {
            defs: Arc::new(defs),
            max_depth: u8::try_from(int("agent_max_depth")).unwrap_or(0),
            max_running: usize::try_from(int("agent_max_running")).unwrap_or(1),
            swarm_max_items: usize::try_from(int("swarm_max_items")).unwrap_or(32),
            swarm_timeout_ms: u64::try_from(int("swarm_timeout_ms")).unwrap_or(7_200_000),
            background,
            model: text("agent_model").map(kage_core::canonical_model),
            thinking: text("agent_thinking").and_then(ThinkingLevel::parse),
            max_turns: u32::try_from(int("agent_max_turns")).unwrap_or(0),
            timeout: (timeout > 0).then(|| Duration::from_secs(timeout)),
            budget: u64::try_from(int("agent_budget")).unwrap_or(0),
        }
    }
}

/// Handle to a running engine. Dropping it shuts the engine down.
pub(crate) struct Engine {
    commander: Commander,
    bus: Arc<Bus>,
    thread: Option<thread::JoinHandle<()>>,
    /// The session ids the engine removed, its closes confirmed, each
    /// with the launch token its host gave it, `None` for sessions the
    /// engine opened itself, so the host can drop the bookkeeping of
    /// the exact instance it will never host again.
    closed_sessions: crossbeam_channel::Receiver<(SessionId, Option<u64>)>,
    /// Test-only clone of the close-report sender, so a test can
    /// inject stale and fresh reports deterministically.
    #[cfg(test)]
    closed_for_test: crossbeam_channel::Sender<(SessionId, Option<u64>)>,
}

/// Cloneable handle for sending commands to an engine.
#[derive(Clone)]
pub(crate) struct Commander(mpsc::Sender<Input>);

impl Commander {
    pub(crate) fn send(&self, command: Command) {
        let _ = self.0.send(Input::Command(command));
    }

    /// Resolve models against `registry` from the next run on.
    pub(crate) fn set_registry(&self, registry: Arc<ProviderRegistry>) {
        let _ = self.0.send(Input::SetRegistry(registry));
    }

    /// Bring session `id`'s configured MCP servers in line with
    /// `servers`, the configuration as it reads now: at once when the
    /// session is idle, else at its next run start, since calls in
    /// flight hold the old connections. Sampling acceptance is revoked
    /// as soon as the dispatcher observes a disabled policy.
    pub(crate) fn sync_mcp(&self, id: SessionId, servers: kage_core::config::McpConfig) {
        let _ = self.0.send(Input::SyncMcp { id, servers });
    }

    /// Give session `id` the `plugins` its project loaded anew: at once
    /// when the session is idle, else once its run ends, so one run never
    /// mixes two versions of a plugin.
    pub(crate) fn set_plugins(&self, id: SessionId, plugins: Option<Arc<dyn SessionPlugins>>) {
        let _ = self.0.send(Input::SetPlugins { id, plugins });
    }
}

enum Input {
    Command(Command),
    /// A steer scoped to one announced child lifetime, never a new idle run.
    SteerChild {
        id: SessionId,
        prompt: Prompt,
        expired: Arc<AtomicBool>,
        reply: mpsc::Sender<bool>,
    },
    Open {
        spec: Box<SessionSpec>,
        /// The host launch token this open carries, so its close
        /// report names the exact instance. `None` for
        /// engine-internal opens.
        instance: Option<u64>,
    },
    Spawn(Box<Spawn>),
    /// A worktree a spawn waited on is made, or failed to be. Sent by
    /// the checkout thread, so the spawn continues on the engine.
    CheckedOut(Box<CheckedOut>),
    /// Check that every id names a swarm child of `parent` before the
    /// caller attaches to any of them. Replies with each child's
    /// marker facts, or the reason the whole call is refused.
    VerifyResume {
        parent: SessionId,
        ids: Vec<SessionId>,
        reply: crossbeam_channel::Sender<Result<Vec<ResumeChild>, String>>,
    },
    Attach(Box<Attach>),
    /// Continue swarm children of `parent` for a client's
    /// `_kage/swarm/resume`. Replies with the accepted ids once every
    /// child is checked and attached, or the reason the whole request
    /// is refused.
    ResumeSwarm {
        parent: SessionId,
        /// Child session id to a follow-up prompt.
        members: BTreeMap<SessionId, String>,
        reply: crossbeam_channel::Sender<Result<Vec<SessionId>, String>>,
    },
    /// Every child a client's resume continued has reported. The
    /// engine tells the parent how they did.
    SwarmResumed(Box<SwarmResumed>),
    /// Drop a message into a live session's mailbox. The engine
    /// resolves the target, wraps the message so the target knows the
    /// sender, and prompts it with [`Delivery::Queue`]. Replies with
    /// an ack or the reason the delivery was refused.
    Deliver {
        from: SessionId,
        /// `None` addresses the sender's parent.
        to: Option<SessionId>,
        message: String,
        reply: crossbeam_channel::Sender<Result<String, String>>,
    },
    /// Re-prompt a swarm child that was rate limited and is waiting
    /// out its backoff. Sent by the backoff timer the engine armed
    /// when the child's run failed.
    RequeueChild {
        id: SessionId,
    },
    Finished(Box<Finished>),
    McpDone(Box<McpDone>),
    /// The MCP servers the configuration of a session names now.
    SyncMcp {
        id: SessionId,
        servers: kage_core::config::McpConfig,
    },
    /// The plugins a session's project loaded anew.
    SetPlugins {
        id: SessionId,
        plugins: Option<Arc<dyn SessionPlugins>>,
    },
    ShellDone(Box<ShellDone>),
    /// A session export finished on its worker thread.
    ExportDone {
        session: SessionId,
        result: Result<PathBuf, String>,
    },
    Title {
        session: SessionId,
        title: String,
        spent: Option<Charge>,
    },
    /// The judge's verdict on whether a session's finished turn met its
    /// goal.
    GoalChecked {
        session: SessionId,
        goal: String,
        verdict: crate::goal::Verdict,
        spent: Option<Charge>,
    },
    SetRegistry(Arc<ProviderRegistry>),
    /// The agents under the main session `root` used the agent budget.
    /// The engine stops them.
    BudgetSpent {
        root: SessionId,
    },
    /// The user approved a session's plan and `exit_plan` turned plan
    /// mode off in the gate. The engine records and announces it.
    PlanApproved(SessionId),
    /// Test-only: report the hosted session ids.
    #[cfg(test)]
    HostedSessions(crossbeam_channel::Sender<Vec<(SessionId, Option<usize>)>>),
    /// Test-only: report the batch id of the cached fork snapshot.
    #[cfg(test)]
    ForkSnapshot(crossbeam_channel::Sender<Option<ToolCallId>>),
    /// Report the environment a session starts programs with.
    SessionEnvironment {
        session: SessionId,
        reply: crossbeam_channel::Sender<Environment>,
    },
    /// Perform one package effect on a session.
    SessionEffect {
        session: SessionId,
        action: kage_plugin::session_effects::SessionAction,
        reply: crossbeam_channel::Sender<Result<String, String>>,
    },
}

/// One verified resume target, from its session marker.
pub(super) struct ResumeChild {
    pub id: SessionId,
    /// The item the child was first spawned for.
    pub item: String,
    /// The agent definition the child runs.
    pub agent: String,
    /// The description its first spawn showed.
    pub description: String,
    /// The `swarm` call that first spawned it.
    pub tool_call_id: ToolCallId,
    /// The batch it was first spawned in.
    pub batch_id: ToolCallId,
    /// Its place in that batch, when its marker records one.
    pub index: Option<usize>,
    /// The size of that batch, when its marker records one.
    pub total: Option<usize>,
}

/// A request from a `swarm` call to re-prompt an existing child
/// session with a follow-up.
pub(super) struct Attach {
    pub parent: SessionId,
    pub id: SessionId,
    /// The agent definition the child originally ran.
    pub agent: String,
    /// The description its first spawn showed.
    pub description: String,
    /// The call the child reports under now: the resuming `swarm`
    /// call, or for a client's resume the call that first spawned it,
    /// so its card stays where it was.
    pub tool_call_id: ToolCallId,
    pub prompt: String,
    pub reply: crossbeam_channel::Sender<ToolOutput>,
    /// Batch membership for the resumed child, so its card keeps its
    /// place in the new batch.
    pub swarm: Option<SwarmInfo>,
}

impl Engine {
    pub(crate) fn start(registry: Arc<ProviderRegistry>) -> Self {
        let (tx, rx) = mpsc::channel();
        let bus = Arc::new(Bus::new());
        let (closed, closed_sessions) = crossbeam_channel::unbounded();
        #[cfg(test)]
        let closed_for_test = closed.clone();
        let dispatcher = Dispatcher::new(registry, Arc::clone(&bus), tx.clone(), closed);
        let thread = thread::spawn(move || dispatcher.run(&rx));
        Self {
            commander: Commander(tx),
            bus,
            thread: Some(thread),
            closed_sessions,
            #[cfg(test)]
            closed_for_test,
        }
    }

    /// Deliver every event published from now on to `subscriber`, and
    /// return the id [`Engine::unsubscribe`] takes.
    pub(crate) fn subscribe(&self, subscriber: Subscriber) -> SubscriptionId {
        self.bus.subscribe(subscriber)
    }

    /// Stop delivering events to the subscription `id`. Must not be
    /// called from inside a subscriber: `publish` holds the bus lock
    /// while it runs subscribers, so that deadlocks.
    pub(crate) fn unsubscribe(&self, id: SubscriptionId) {
        self.bus.unsubscribe(id);
    }

    /// Run `f` while the bus is locked, so no envelope is published
    /// during it: a publish from another thread waits until `f`
    /// returns. Like a subscriber, `f` must not publish, subscribe, or
    /// unsubscribe, or it deadlocks on the same lock.
    pub(crate) fn hold_events<R>(&self, f: impl FnOnce() -> R) -> R {
        self.bus.hold(f)
    }

    /// The sessions the engine removed, its closes confirmed, each
    /// with the launch token its host gave it and `None` for sessions
    /// the engine opened itself, so the host can drop the bookkeeping
    /// of sessions it will never host again and tell a stale
    /// notification of a since-reopened id apart. The stream ends when
    /// the engine stops.
    pub(crate) fn closed_sessions(&self) -> crossbeam_channel::Receiver<(SessionId, Option<u64>)> {
        self.closed_sessions.clone()
    }

    pub(crate) fn commander(&self) -> Commander {
        self.commander.clone()
    }

    /// Host `spec`. The first session opened becomes the active one.
    /// The engine treats it as its own open: its close report carries
    /// no launch token, so a host never prunes its bookkeeping for it.
    pub(crate) fn open(&self, spec: SessionSpec) {
        let _ = self.commander.0.send(Input::Open {
            spec: Box::new(spec),
            instance: None,
        });
    }

    /// Host `spec` as the launch `token` names, so its close report
    /// lets the host drop the bookkeeping of exactly this instance and
    /// skip a report that arrives after a newer launch of the same id.
    pub(crate) fn open_with_instance(&self, spec: SessionSpec, token: u64) {
        let _ = self.commander.0.send(Input::Open {
            spec: Box::new(spec),
            instance: Some(token),
        });
    }

    /// Test-only: inject a close report into the host prune stream the
    /// way the engine would.
    #[cfg(test)]
    pub(crate) fn report_closed_for_test(&self, id: SessionId, instance: Option<u64>) {
        let _ = self.closed_for_test.send((id, instance));
    }

    pub(crate) fn send(&self, command: Command) {
        self.commander.send(command);
    }

    /// Show a warning in a session, on every client that has it open.
    pub(crate) fn warn(&self, id: SessionId, text: String) {
        notice(&self.bus, id, NoticeLevel::Warning, text);
    }

    /// Enqueues steering only while this announced child lifetime is live.
    /// The caller must release the event bus before waiting for acceptance.
    pub(crate) fn steer_child(
        &self,
        id: SessionId,
        prompt: Prompt,
        expired: Arc<AtomicBool>,
    ) -> mpsc::Receiver<bool> {
        let (reply, accepted) = mpsc::channel();
        let _ = self.commander.0.send(Input::SteerChild {
            id,
            prompt,
            expired,
            reply,
        });
        accepted
    }

    /// Continue swarm children of `parent` with their follow-up
    /// prompts, the answer to a client's `_kage/swarm/resume`. Returns
    /// the accepted children once each is checked and attached, or the
    /// reason the whole request is refused. Their results reach
    /// `parent` once every one has reported.
    pub(crate) fn resume_swarm(
        &self,
        parent: SessionId,
        members: BTreeMap<SessionId, String>,
    ) -> Result<Vec<SessionId>, String> {
        let (reply, answer) = crossbeam_channel::bounded(1);
        self.commander
            .0
            .send(Input::ResumeSwarm {
                parent,
                members,
                reply,
            })
            .map_err(|_| "the engine stopped".to_owned())?;
        answer
            .recv_timeout(Duration::from_secs(10))
            .map_err(|_| "the engine did not answer the resume".to_owned())?
    }

    /// Test-only: the hosted sessions with the length of each idle
    /// context history, `None` while a run owns the context.
    #[cfg(test)]
    pub(crate) fn hosted_sessions(&self) -> Vec<(SessionId, Option<usize>)> {
        self.request_hosted_sessions()
            .recv_timeout(Duration::from_secs(5))
            .unwrap_or_default()
    }

    /// Test-only: queue the same dispatcher query, so a fixture can wait
    /// within a deadline it shares with other operations.
    #[cfg(test)]
    pub(crate) fn request_hosted_sessions(
        &self,
    ) -> crossbeam_channel::Receiver<Vec<(SessionId, Option<usize>)>> {
        let (tx, rx) = crossbeam_channel::bounded(1);
        let _ = self.commander.0.send(Input::HostedSessions(tx));
        rx
    }

    /// Cancel every run and wait for the engine to stop.
    pub(crate) fn shutdown(mut self) {
        self.stop();
    }

    fn stop(&mut self) {
        let Some(thread) = self.thread.take() else {
            return;
        };
        self.send(Command::active(CommandKind::Shutdown));
        let _ = thread.join();
    }
}

impl Drop for Engine {
    fn drop(&mut self) {
        self.stop();
    }
}

/// What a session's project loaded anew: its plugins, or that it has none
/// any more.
struct NextPlugins(Option<Arc<dyn SessionPlugins>>);

#[expect(
    clippy::struct_excessive_bools,
    reason = "independent per-session flags"
)]
struct Session {
    idle: Option<Idle>,
    state: SessionState,
    /// A thinking level chosen during a run, recorded at the next run
    /// start.
    thinking_changed: bool,
    /// A model switched to during a run, recorded at the next run start.
    model_changed: bool,
    usage: Usage,
    /// What plugins read, shared with the run in flight.
    numbers: numbers::SharedNumbers,
    /// Time spent in this host's runs of the session, summed across
    /// runs, as an agent's report records it.
    run_time: Duration,
    cancel: CancelFlag,
    steering: Steering,
    /// Reports and messages from agents, read at the next turn
    /// boundary after the user's steering.
    inbox: Inbox,
    queued: VecDeque<Prompt>,
    checkpoints: Option<PathBuf>,
    tools: ToolRegistry,
    plugins: Option<Arc<dyn SessionPlugins>>,
    /// The plugins to switch to once the session is idle.
    next_plugins: Option<NextPlugins>,
    gate: PermissionGate,
    loop_cfg: LoopConfig,
    /// `None` while a run start, an idle restart or the first bring-up
    /// of unstarted servers holds it.
    mcp: Option<McpManager>,
    /// `RestartMcp` names that wait for the next run start.
    mcp_restarts: Vec<String>,
    /// The MCP servers the configuration names now, waiting like the
    /// restarts to be brought in line with.
    mcp_specs: Option<kage_core::config::McpConfig>,
    /// Shared with connections even while maintenance holds the manager.
    mcp_sampling: Option<kage_mcp::SamplingPolicy>,
    interactive: bool,
    /// Session file, when the session is recorded.
    path: Option<PathBuf>,
    /// Set once writing to that file failed, so it misses what followed.
    unsaved: Arc<AtomicBool>,
    workdir: PathBuf,
    /// Messages to add to history once the session is idle, such as
    /// shell output that arrived while a run was in flight.
    pending_history: Vec<Message>,
    /// Entries to append once the recorder is back, so a mode toggle or
    /// a package's entry during a run is still persisted.
    pending_entries: Vec<kage_session::SessionEntry>,
    /// The user shell commands still running, by command line.
    shells: Vec<String>,
    /// Program shell commands run with (`shell.program`).
    shell: Option<String>,
    title: Option<crate::title::Style>,
    title_pending: bool,
    /// Whether the latest check found the goal met; met is announced
    /// once, and a later check that finds it unmet reopens the goal.
    goal_met: bool,
    /// Turns the engine started on its own toward the goal since the
    /// user last prompted or set it.
    goal_turns: u32,
    /// A generated title that arrived while a run or an idle restart held
    /// the recorder, written when the recorder comes back.
    late_title: Option<String>,
    /// What requests the engine made for the session used while a run or an
    /// idle restart held the recorder, settled when the recorder comes back.
    late_charges: Vec<Charge>,
    plugin_tools: PluginTools,
    agents: Option<AgentSetup>,
    /// Present on sessions an `agent` call started.
    link: Option<AgentLink>,
    /// What the agents of this session's tree used since the main
    /// session's last user prompt. Shared by the whole tree.
    spend: Arc<Spend>,
    /// The limit that ended this agent's run, for its report.
    limit: Option<AgentLimit>,
    /// Where a worktree agent's work is after its run, for its report.
    note: Option<String>,
    /// Read at spawn, while the context is out with a run.
    confine_paths: bool,
    /// The environment the session's processes start with, read at
    /// spawn like `confine_paths`.
    env: Environment,
    /// What the settings tell models, for the agents the session starts.
    model_instructions: Arc<BTreeMap<String, String>>,
    /// The host launch token this open carried, which its close report
    /// names, so the host prunes the bookkeeping of exactly this
    /// instance. `None` for engine-internal opens, such as agent
    /// children and reseated sessions.
    instance: Option<u64>,
    /// Whether the session delegates repeated work through `swarm`.
    /// Drives the workflow block injected once per state change.
    swarm_mode: bool,
    /// What packages set on its turns and keep with it.
    packages: session_effects::PackageState,
    /// An output cap the opener set that differs from the model's own.
    /// It outlives model switches and run starts, which refit the
    /// context to the model.
    output_cap: Option<u32>,
}

impl Session {
    /// Copy the permission and swarm modes and the background shell
    /// count into the state snapshot clients see, right before one is
    /// published.
    fn sync_state(&mut self) {
        self.state.swarm = self.swarm_mode;
        self.state.permission_mode = Some(self.gate.mode());
        self.state.plan = self.gate.plan();
        self.state.shells = u32::try_from(self.shells.len()).unwrap_or(u32::MAX);
    }

    /// The folder that keeps whole tool outputs, when the session is
    /// recorded.
    fn output_dir(&self) -> Option<PathBuf> {
        self.path.as_deref().map(kage_session::layout::output_dir)
    }
}

/// What a session holds while no run owns it.
struct Idle {
    cx: AgentContext,
    recorder: Option<Recorder>,
}

/// Open permission requests with the session that asked.
type Asks =
    Arc<Mutex<HashMap<RequestId, (SessionId, crossbeam_channel::Sender<PermissionDecision>)>>>;

struct Dispatcher {
    bus: Arc<Bus>,
    registry: Arc<ProviderRegistry>,
    sessions: HashMap<SessionId, Session>,
    active: Option<SessionId>,
    tx: mpsc::Sender<Input>,
    asks: Asks,
    next_request: Arc<AtomicU64>,
    /// Open `ask_user_question` requests, numbered from `next_request`
    /// like permission asks.
    questions: Questions,
    /// Agents over the running limit, in spawn order.
    waiting: VecDeque<SessionId>,
    shutting_down: bool,
    /// Shared with the swarm timeout watchdogs so they stop polling
    /// once the engine is shutting down.
    engine_shutdown: Arc<AtomicBool>,
    /// Per running swarm member, the flag its watchdog polls. Set
    /// false when the run ends, so a late fire cannot cancel the
    /// member's next run.
    watchdogs: HashMap<SessionId, Arc<AtomicBool>>,
    /// Swarm children requeued after a rate limit: attempts so far
    /// and when their shared timeout budget started.
    swarm_requeues: HashMap<SessionId, RequeueState>,
    /// The parent conversation a forking swarm call copies into each of
    /// its children, read once per call and dropped once every child
    /// of the call is handled.
    fork_snapshot: Option<(ToolCallId, kage_session::Snapshot)>,
    /// Per forking swarm call still spawning, how many of its children
    /// the engine has handled. Releases [`Self::fork_snapshot`] once
    /// all are.
    forks_handled: HashMap<ToolCallId, usize>,
    /// Children whose worktree is being made, by the id they will get,
    /// with the flag that stops the checkout: a cancel sent to a child
    /// before it exists reaches its checkout.
    checkouts: HashMap<SessionId, CancelFlag>,
    /// Reports every session the dispatcher removed, so the host can
    /// prune the bookkeeping of sessions it will never host again.
    closed: crossbeam_channel::Sender<(SessionId, Option<u64>)>,
}

impl Dispatcher {
    /// A dispatcher that hosts no session yet.
    fn new(
        registry: Arc<ProviderRegistry>,
        bus: Arc<Bus>,
        tx: mpsc::Sender<Input>,
        closed: crossbeam_channel::Sender<(SessionId, Option<u64>)>,
    ) -> Self {
        Self {
            bus,
            registry,
            sessions: HashMap::new(),
            active: None,
            tx,
            asks: Arc::default(),
            next_request: Arc::default(),
            questions: Arc::default(),
            waiting: VecDeque::new(),
            shutting_down: false,
            engine_shutdown: Arc::new(AtomicBool::new(false)),
            watchdogs: HashMap::new(),
            swarm_requeues: HashMap::new(),
            fork_snapshot: None,
            forks_handled: HashMap::new(),
            checkouts: HashMap::new(),
            closed,
        }
    }

    fn run(mut self, rx: &mpsc::Receiver<Input>) {
        while let Ok(input) = rx.recv() {
            match input {
                Input::Command(command) => self.command(command),
                Input::SteerChild {
                    id,
                    prompt,
                    expired,
                    reply,
                } => {
                    let _ = reply.send(self.steer_child(id, prompt, &expired));
                }
                Input::Open { spec, instance } => {
                    self.open(*spec, CancelFlag::new(), None, instance);
                }
                Input::Spawn(spawn) => self.spawn(*spawn),
                Input::CheckedOut(done) => self.checked_out(*done),
                Input::VerifyResume { parent, ids, reply } => {
                    let _ = reply.send(self.verify_resume(parent, &ids));
                }
                Input::Attach(attach) => self.attach(*attach),
                Input::ResumeSwarm {
                    parent,
                    members,
                    reply,
                } => {
                    let _ = reply.send(self.resume_members(parent, &members));
                }
                Input::SwarmResumed(resumed) => self.swarm_resumed(*resumed),
                Input::Deliver {
                    from,
                    to,
                    message,
                    reply,
                } => {
                    let _ = reply.send(self.deliver_message(from, to, &message));
                }
                Input::Finished(finished) => self.finish(*finished),
                Input::RequeueChild { id } => self.requeue_child(id),
                #[cfg(test)]
                Input::HostedSessions(reply) => {
                    let _ = reply.send(
                        self.sessions
                            .iter()
                            .map(|(id, s)| (*id, s.idle.as_ref().map(|idle| idle.cx.history.len())))
                            .collect(),
                    );
                }
                #[cfg(test)]
                Input::ForkSnapshot(reply) => {
                    let _ = reply.send(self.fork_snapshot.as_ref().map(|(batch, _)| batch.clone()));
                }
                Input::SessionEnvironment { session, reply } => {
                    let session = self.sessions.get(&session);
                    let _ = reply.send(session.map(|s| s.env.clone()).unwrap_or_default());
                }
                Input::SessionEffect {
                    session,
                    action,
                    reply,
                } => {
                    let _ = reply.send(self.session_effect(session, &action));
                }
                Input::McpDone(done) => self.mcp_done(*done),
                Input::SyncMcp { id, servers } => self.sync_mcp(id, servers),
                Input::SetPlugins { id, plugins } => self.set_plugins(id, plugins),
                Input::ShellDone(done) => self.shell_done(*done),
                Input::ExportDone { session, result } => match result {
                    Ok(out) => self.info(session, format!("Exported to {}", out.display())),
                    Err(err) => self.error(session, format!("Could not export the session: {err}")),
                },
                Input::Title {
                    session,
                    title,
                    spent,
                } => self.titled(session, title, spent),
                Input::GoalChecked {
                    session,
                    goal,
                    verdict,
                    spent,
                } => {
                    self.charge(session, spent);
                    self.goal_checked(session, &goal, verdict);
                }
                Input::SetRegistry(registry) => self.registry = registry,
                Input::PlanApproved(id) => self.plan_mode_changed(id, false, false),
                Input::BudgetSpent { root } => self.budget_spent(root),
            }
            self.switch_idle_plugins();
            if self.shutting_down
                && self
                    .sessions
                    .values()
                    .all(|s| s.idle.is_some() && s.shells.is_empty())
            {
                return;
            }
        }
    }

    /// The state a session opens with, fitted to its model, published
    /// for the clients.
    fn opening_state(
        &self,
        id: SessionId,
        model: &str,
        cx: &AgentContext,
        gate: &PermissionGate,
        swarm: bool,
    ) -> SessionState {
        let mut state = SessionState {
            model: kage_core::canonical_model(model),
            thinking: cx.thinking_level,
            permission_mode: Some(gate.mode()),
            plan: gate.plan(),
            swarm,
            ..SessionState::default()
        };
        fit_to_model(&mut state, &self.registry);
        self.bus.publish(
            id,
            HostEvent::StateChanged {
                state: state.clone(),
            },
        );
        state
    }

    fn open(
        &mut self,
        spec: SessionSpec,
        cancel: CancelFlag,
        link: Option<AgentLink>,
        instance: Option<u64>,
    ) {
        let SessionSpec {
            id,
            model,
            cx,
            initial_usage,
            recorder,
            tools,
            plugins,
            gate,
            loop_cfg,
            mcp,
            interactive,
            title,
            has_title,
            swarm,
            agents,
            shell,
            checkpoints,
        } = spec;
        let mut usage = initial_usage.unwrap_or_else(|| usage_of(&cx));
        usage.context_window = cx.context_window;
        let output_cap = pinned_output_cap(&cx, &self.registry, &model);
        let state = self.opening_state(id, &model, &cx, &gate, swarm);
        self.bus.publish(id, HostEvent::UsageUpdated { usage });
        if link.is_none() {
            let servers = mcp.as_ref().map(McpManager::catalog).unwrap_or_default();
            self.bus.publish(id, HostEvent::McpServers { servers });
        }
        let path = recorder.as_ref().map(|r| r.path().to_path_buf());
        let unsaved = recorder.as_ref().map(Recorder::failure).unwrap_or_default();
        let workdir = cx.workdir.clone();
        let env = cx.env.clone();
        let model_instructions = Arc::clone(&cx.model_instructions);
        let title_pending = title.is_some() && !has_title;
        let starting_mcp = mcp
            .as_ref()
            .is_some_and(|m| m.starting_names().next().is_some());
        let spend = link
            .as_ref()
            .and_then(|l| self.sessions.get(&l.parent))
            .map_or_else(Arc::default, |parent| Arc::clone(&parent.spend));
        self.sessions.insert(
            id,
            Session {
                confine_paths: cx.confine_paths,
                idle: Some(Idle { cx, recorder }),
                state,
                thinking_changed: false,
                model_changed: false,
                usage,
                numbers: numbers::SharedNumbers::default(),
                run_time: Duration::ZERO,
                cancel,
                steering: Arc::default(),
                inbox: Arc::default(),
                queued: VecDeque::new(),
                tools,
                plugins,
                next_plugins: None,
                gate,
                loop_cfg,
                mcp_sampling: mcp.as_ref().map(McpManager::sampling_policy),
                mcp,
                mcp_restarts: Vec::new(),
                mcp_specs: None,
                interactive,
                shell,
                checkpoints,
                path,
                unsaved,
                workdir,
                pending_history: Vec::new(),
                pending_entries: Vec::new(),
                shells: Vec::new(),
                title,
                title_pending,
                goal_met: false,
                goal_turns: 0,
                late_title: None,
                late_charges: Vec::new(),
                plugin_tools: PluginTools::default(),
                agents,
                link,
                spend,
                limit: None,
                note: None,
                env,
                model_instructions,
                instance,
                swarm_mode: swarm,
                packages: session_effects::PackageState::default(),
                output_cap,
            },
        );
        self.active.get_or_insert(id);
        self.apply_plugin_tools(id);
        self.warn_unmatched_tools(id);
        if starting_mcp {
            self.start_mcp(id);
        }
    }

    /// Report `tools.<name>` tables that name no tool this session can
    /// hold: a typo, the wrong case, or a `tools.rename` target would
    /// otherwise sit in the config doing nothing, and a disable meant for
    /// safety would silently not apply.
    ///
    /// The delegation, question and plan tools are built per run into a
    /// copy of the registry, so they never reach `register` here; seeding
    /// them stops every table for one from looking like a typo. So does
    /// seeding `mcp_resource`, which MCP registers only once a server is
    /// up. A sub-agent's registry is a copy of its parent's, so only a
    /// root session reports, once.
    fn warn_unmatched_tools(&mut self, id: SessionId) {
        let bus = Arc::clone(&self.bus);
        let Some(session) = self.sessions.get_mut(&id) else {
            return;
        };
        if session.link.is_some() {
            return;
        }
        session.tools.note_known(&PER_RUN_TOOLS);
        session.tools.note_known(&[kage_mcp::RESOURCE_TOOL]);
        warn_unmatched(&bus, id, session.tools.unmatched_overrides());
    }

    /// Register the session's plugin tools, replacing earlier ones.
    fn apply_plugin_tools(&mut self, id: SessionId) {
        let Some(session) = self.sessions.get_mut(&id) else {
            return;
        };
        let plugins = session.plugins.as_deref();
        for problem in session.plugin_tools.apply(&mut session.tools, plugins) {
            notice(&self.bus, id, NoticeLevel::Warning, problem.to_string());
        }
    }

    /// Switch the session to `plugins`, now or once its run ends.
    fn set_plugins(&mut self, id: SessionId, plugins: Option<Arc<dyn SessionPlugins>>) {
        if let Some(session) = self.sessions.get_mut(&id) {
            session.next_plugins = Some(NextPlugins(plugins));
        }
    }

    /// Switch every session that waits for plugins and became idle.
    fn switch_idle_plugins(&mut self) {
        let waiting = |(id, session): (&SessionId, &Session)| {
            (session.next_plugins.is_some() && session.idle.is_some()).then_some(*id)
        };
        let waiting: Vec<SessionId> = self.sessions.iter().filter_map(waiting).collect();
        for id in waiting {
            self.switch_plugins(id);
        }
    }

    /// Switch an idle session to the plugins that wait for it. What the
    /// old ones queued for the session carries over.
    fn switch_plugins(&mut self, id: SessionId) {
        let Some(session) = self.sessions.get_mut(&id) else {
            return;
        };
        let Some(idle) = session.idle.as_mut() else {
            return;
        };
        let Some(NextPlugins(next)) = session.next_plugins.take() else {
            return;
        };
        kage_plugin::Invocation::session(id).scope(|| {
            if let Some(recorder) = idle.recorder.as_mut() {
                report_write(&self.bus, id, recorder.switch_plugins(next.clone()));
            }
            if let Some(old) = &session.plugins {
                session.mcp_restarts.extend(old.take_mcp_restarts());
                let messages = old.take_pending_messages();
                if let Some(next) = &next {
                    for message in messages {
                        next.queue_message(id, message);
                    }
                }
            }
        });
        session.plugins = next;
        self.apply_plugin_tools(id);
    }

    #[expect(
        clippy::too_many_lines,
        reason = "a flat dispatch over every engine command"
    )]
    fn command(&mut self, command: Command) {
        let _answering = bus::Answering::enter(command.id);
        match command.kind {
            CommandKind::Shutdown => {
                self.shutting_down = true;
                self.engine_shutdown.store(true, Ordering::Relaxed);
                for session in self.sessions.values() {
                    session.cancel.cancel();
                }
                while let Some(&id) = self.waiting.front() {
                    self.end_waiting(id);
                }
                return;
            }
            CommandKind::ResolvePermission {
                request_id,
                decision,
            } => {
                self.resolve_permission(request_id, decision);
                return;
            }
            CommandKind::AnswerQuestion {
                request_id,
                answers,
            } => {
                self.answer_question(request_id, answers);
                return;
            }
            _ => {}
        }
        let Some(id) = command.session.or(self.active) else {
            return;
        };
        if !self.sessions.contains_key(&id) {
            // A child still waiting on its worktree has no session yet.
            if let (CommandKind::Cancel, Some(cancel)) = (&command.kind, self.checkouts.get(&id)) {
                cancel.cancel();
                return;
            }
            notice(
                &self.bus,
                id,
                NoticeLevel::Error,
                format!("There is no session {id}."),
            );
            return;
        }
        match command.kind {
            CommandKind::Prompt { prompt, delivery } => {
                let session = self.sessions.get_mut(&id).expect("session checked");
                session.goal_turns = 0;
                if session.link.is_none() {
                    session.spend.reset();
                }
                self.prompt(id, prompt, delivery);
            }
            CommandKind::WithdrawPrompt { delivery } => self.withdraw_prompt(id, delivery),
            CommandKind::Cancel => self.cancel(id),
            CommandKind::Compact => {
                if self.ensure_idle(id, "compact") {
                    self.start_run(id, Work::Compact);
                }
            }
            CommandKind::SetTitle { title } => {
                let session = self.sessions.get_mut(&id).expect("session checked");
                session.title = None;
                session.title_pending = false;
                self.record_title(id, title);
            }
            CommandKind::Shell { command } => self.shell(id, command),
            CommandKind::NewSession => self.new_session(id),
            CommandKind::LoadSession { path } => {
                let _ = self.load_session(id, &path);
            }
            CommandKind::Fork { at, switch } => self.fork(id, at.as_deref(), switch),
            CommandKind::Undo => self.undo(id),
            CommandKind::ListPrompts => self.list_prompts(id),
            CommandKind::Rewind { at } => self.rewind(id, &at),
            CommandKind::ForkFile { path } => self.fork_file(id, &path),
            CommandKind::Clone => self.clone_session(id),
            CommandKind::DeleteSession { path } => self.delete_session(id, &path),
            CommandKind::Export { path } => self.export(id, path),
            CommandKind::Image {
                action,
                sha256,
                path,
            } => self.image(id, action, sha256.as_deref(), path.as_deref()),
            CommandKind::Media {
                action,
                sha256,
                path,
            } => self.media(id, action, sha256.as_deref(), path.as_deref()),
            CommandKind::SetModel { model } => self.set_model(id, &model),
            CommandKind::SetThinking { level } => self.set_thinking(id, level),
            CommandKind::SetPermissionMode { mode } => self.set_permission_mode(id, mode),
            CommandKind::RestartMcp { server } => self.restart_mcp(id, server),
            CommandKind::Close => self.close(id),
            CommandKind::SwarmMode { on } => self.set_swarm_mode(id, on),
            CommandKind::SetGoal { goal } => self.set_goal(id, goal),
            CommandKind::Shutdown
            | CommandKind::ResolvePermission { .. }
            | CommandKind::AnswerQuestion { .. } => {}
        }
    }

    /// Record and apply a thinking level now when idle, or at the next
    /// run start otherwise. `None` returns to the automatic level.
    fn set_thinking(&mut self, id: SessionId, level: Option<ThinkingLevel>) {
        let session = self.sessions.get_mut(&id).expect("session checked");
        session.state.thinking = level;
        fit_to_model(&mut session.state, &self.registry);
        match session.idle.as_mut() {
            Some(idle) => {
                idle.cx.thinking_level = level;
                if let Some(recorder) = idle.recorder.as_mut() {
                    report_write(&self.bus, id, recorder.append(&thinking_entry(level)));
                }
            }
            None => session.thinking_changed = true,
        }
        let state = session.state.clone();
        self.bus.publish(id, HostEvent::StateChanged { state });
    }

    /// Switch models and record the switch now when idle, or at the next
    /// run start otherwise.
    fn set_model(&mut self, id: SessionId, model: &str) {
        let model = kage_core::canonical_model(model);
        let session = self.sessions.get_mut(&id).expect("session checked");
        if session.state.model != model {
            session.state.model = model;
            fit_to_model(&mut session.state, &self.registry);
            match session.idle.as_mut() {
                Some(idle) => {
                    if let Some(recorder) = idle.recorder.as_mut() {
                        report_write(&self.bus, id, recorder.set_model(&session.state.model));
                    }
                    fit_context(
                        &mut idle.cx,
                        &self.registry,
                        &session.state.model,
                        session.output_cap,
                    );
                    show_window(&self.bus, id, &mut session.usage, idle.cx.context_window);
                }
                None => session.model_changed = true,
            }
        }
        let state = session.state.clone();
        self.bus.publish(id, HostEvent::StateChanged { state });
    }

    /// Turn the session's swarm mode on or off. Only a change injects
    /// the workflow block or the exit note, as a user message that
    /// lands in the history like shell output does, plus a custom
    /// entry that persists the state across restarts.
    fn set_swarm_mode(&mut self, id: SessionId, on: bool) {
        let session = self.sessions.get_mut(&id).expect("session checked");
        if session.swarm_mode == on {
            return;
        }
        session.swarm_mode = on;
        session.sync_state();
        let state = session.state.clone();
        self.bus.publish(id, HostEvent::StateChanged { state });
        let text = if on {
            swarm_tool::SWARM_MODE_ON.to_owned()
        } else {
            swarm_tool::SWARM_MODE_OFF.to_owned()
        };
        session
            .pending_history
            .push(Message::new(Role::User, vec![Content::Text { text }], None));
        record_mode(
            &self.bus,
            id,
            session,
            kage_session::list::SWARM_MODE_ENTRY_KIND,
            on,
        );
        notice(
            &self.bus,
            id,
            NoticeLevel::Info,
            format!("Swarm mode {}", if on { "on" } else { "off" }),
        );
    }

    /// Set the goal the session works toward, or clear it. Setting
    /// one delivers it to the session as a prompt, which starts a turn
    /// now when idle or queues behind the current one, and every
    /// completed turn is then judged against it.
    fn set_goal(&mut self, id: SessionId, goal: Option<String>) {
        let goal = goal.filter(|g| !g.trim().is_empty());
        self.update_state(id, |s| {
            s.state.goal.clone_from(&goal);
            s.goal_met = false;
            s.goal_turns = 0;
        });
        let Some(goal) = goal else {
            return;
        };
        let text = format!(
            "{}{goal}. Keep working toward it until it is met, then stop.",
            crate::goal::GOAL_INTRO_PREFIX
        );
        self.prompt(id, vec![Content::Text { text }].into(), Delivery::Queue);
    }

    /// Act on the judge's verdict for `goal` on session `id`. A verdict
    /// for a goal that changed since is dropped. A met goal is
    /// announced once and re-armed when a later check finds it unmet
    /// again; an unmet one keeps the session working: a turn toward it
    /// starts while the session is idle with nothing queued, up to
    /// [`MAX_GOAL_TURNS`] in a row. A check without a verdict says so
    /// and stops there.
    fn goal_checked(&mut self, id: SessionId, goal: &str, verdict: crate::goal::Verdict) {
        let Some(session) = self.sessions.get_mut(&id) else {
            return;
        };
        if session.state.goal.as_deref() != Some(goal) {
            return;
        }
        let missing = match verdict {
            crate::goal::Verdict::Met => {
                if session.goal_met {
                    return;
                }
                session.goal_met = true;
                session.goal_turns = 0;
                notice(
                    &self.bus,
                    id,
                    NoticeLevel::Success,
                    format!("Goal met: {goal}"),
                );
                return;
            }
            crate::goal::Verdict::Unknown(why) => {
                notice(
                    &self.bus,
                    id,
                    NoticeLevel::Warning,
                    format!("Could not check the goal ({why}). Send a prompt to keep going."),
                );
                return;
            }
            crate::goal::Verdict::NotMet(missing) => {
                session.goal_met = false;
                missing
            }
        };
        let busy =
            session.idle.is_none() || !session.queued.is_empty() || self.waiting.contains(&id);
        if busy {
            return;
        }
        if session.goal_turns >= MAX_GOAL_TURNS {
            notice(
                &self.bus,
                id,
                NoticeLevel::Warning,
                format!(
                    "The goal is not met after {MAX_GOAL_TURNS} more turns. Send a prompt to \
                     keep going."
                ),
            );
            return;
        }
        session.goal_turns += 1;
        let turn = session.goal_turns;
        let (said, still) = if missing.is_empty() {
            (String::new(), String::new())
        } else {
            (format!(": {missing}"), format!(" Still missing: {missing}"))
        };
        notice(
            &self.bus,
            id,
            NoticeLevel::Info,
            format!("The goal is not met yet{said}. Continuing ({turn}/{MAX_GOAL_TURNS})"),
        );
        let text = format!(
            "[goal] The goal is not met yet: {goal}.{still} Keep working toward it. If it \
             cannot be met, say why and stop."
        );
        let prompt = Message::new(Role::User, vec![Content::Text { text }], None);
        self.start_run(id, Work::Prompt(prompt));
    }

    /// Apply a permission mode, which turns plan mode on or off as well.
    fn set_permission_mode(&mut self, id: SessionId, mode: PermissionMode) {
        let session = self.sessions.get_mut(&id).expect("session checked");
        let planned = session.gate.plan();
        session.gate.set_mode(mode);
        let plans = session.gate.plan();
        if plans == planned {
            self.update_state(id, Session::sync_state);
        } else {
            self.plan_mode_changed(id, plans, true);
        }
    }

    /// Announce and persist a plan mode change the gate already holds.
    /// `remind` injects the reminder for the model as a user message;
    /// an approved plan skips it, since `exit_plan`'s result tells the
    /// model instead.
    fn plan_mode_changed(&mut self, id: SessionId, on: bool, remind: bool) {
        let Some(session) = self.sessions.get_mut(&id) else {
            return;
        };
        session.sync_state();
        let state = session.state.clone();
        self.bus.publish(id, HostEvent::StateChanged { state });
        if remind {
            let text = if on {
                plan_tool::PLAN_MODE_ON
            } else {
                plan_tool::PLAN_MODE_OFF
            };
            session.pending_history.push(Message::new(
                Role::User,
                vec![Content::Text {
                    text: text.to_owned(),
                }],
                None,
            ));
        }
        record_mode(
            &self.bus,
            id,
            session,
            kage_session::list::PLAN_MODE_ENTRY_KIND,
            on,
        );
        let text = match (on, remind) {
            (true, _) => "Plan mode is on. Nothing changes until you approve a plan.",
            (false, true) => "Plan mode is off.",
            (false, false) => "Plan approved. Plan mode is off.",
        };
        notice(&self.bus, id, NoticeLevel::Info, text.to_owned());
    }

    /// Adds what a request of the engine used to the totals of session `id`.
    fn charge(&mut self, id: SessionId, spent: Option<Charge>) {
        if let Some(session) = self.sessions.get_mut(&id) {
            session.late_charges.extend(spent);
            settle_charges(&self.bus, id, session);
        }
    }

    /// Takes the title generated for session `id` and what asking for it used.
    fn titled(&mut self, id: SessionId, title: String, spent: Option<Charge>) {
        self.charge(id, spent);
        if let Some(session) = self.sessions.get_mut(&id)
            && session.title.is_some()
        {
            session.title_pending = false;
            self.record_title(id, title);
        }
    }

    fn record_title(&mut self, id: SessionId, title: String) {
        let Some(session) = self.sessions.get_mut(&id) else {
            return;
        };
        match session.idle.as_mut() {
            Some(idle) => {
                if let Some(recorder) = idle.recorder.as_mut() {
                    report_write(&self.bus, id, recorder.append(&title_entry(title.clone())));
                }
            }
            None => session.late_title = Some(title.clone()),
        }
        self.bus.publish(id, HostEvent::TitleChanged { title });
    }

    fn resolve_permission(&self, request_id: RequestId, decision: PermissionDecision) {
        let Some(asker) = lock(&self.asks).remove(&request_id).map(|(asker, reply)| {
            let _ = reply.send(decision);
            asker
        }) else {
            return;
        };
        self.bus
            .publish(asker, HostEvent::PermissionResolved { request_id });
    }

    /// The `ask_user_question` tool of session `id`, when it may ask:
    /// a main session a client answers for.
    fn question_tool(&self, id: SessionId) -> Option<Arc<QuestionTool>> {
        let session = self.sessions.get(&id)?;
        question_available(session.interactive, session.link.is_some()).then(|| {
            Arc::new(QuestionTool::new(
                id,
                Arc::clone(&self.bus),
                Arc::clone(&self.questions),
                Arc::clone(&self.next_request),
            ))
        })
    }

    /// Hand `answers` to the `ask_user_question` call waiting on
    /// `request_id` and tell clients the question is closed.
    fn answer_question(&self, request_id: RequestId, answers: Answers) {
        let Some((asker, reply)) = lock(&self.questions).remove(&request_id) else {
            return;
        };
        let _ = reply.send(answers);
        self.bus
            .publish(asker, HostEvent::QuestionClosed { request_id });
    }

    fn update_state(&mut self, id: SessionId, apply: impl FnOnce(&mut Session)) {
        let session = self.sessions.get_mut(&id).expect("session checked");
        apply(session);
        let state = session.state.clone();
        self.bus.publish(id, HostEvent::StateChanged { state });
    }

    /// Accepts a steer without reopening a child that has already reported.
    fn steer_child(&mut self, id: SessionId, prompt: Prompt, expired: &AtomicBool) -> bool {
        if expired.load(Ordering::SeqCst) || self.shutting_down {
            return false;
        }
        let Some(session) = self.sessions.get_mut(&id) else {
            return false;
        };
        let pending = session
            .link
            .as_ref()
            .is_some_and(|link| link.report.is_some());
        let live = session.idle.is_none()
            || self.waiting.contains(&id)
            || self.swarm_requeues.contains_key(&id);
        if !(pending && live) {
            return false;
        }
        session.goal_turns = 0;
        lock(&session.steering).push_back(prompt);
        true
    }

    fn prompt(&mut self, id: SessionId, mut prompt: Prompt, delivery: Delivery) {
        let content = &mut prompt.content;
        let session = self.sessions.get_mut(&id).expect("session checked");
        let idle = session.idle.is_some() && !self.waiting.contains(&id);
        let is_image = |c: &Content| matches!(c, Content::Image { .. });
        if session.state.input.lacks(kage_core::Modality::Image) && content.iter().any(is_image) {
            let model = &session.state.model;
            if !idle && content.iter().all(is_image) {
                let message =
                    format!("{model} does not accept images, so there was nothing to send.");
                let refused = HostEvent::PromptRefused {
                    id: prompt.id,
                    message,
                };
                self.bus.publish(id, refused);
                return;
            }
            content.retain(|c| !is_image(c));
            let text = if content.is_empty() {
                format!("{model} does not accept images, so there was nothing to send.")
            } else {
                format!("{model} does not accept images, so the prompt was sent without them.")
            };
            notice(&self.bus, id, NoticeLevel::Warning, text.clone());
            if content.is_empty() {
                self.bus.publish(
                    id,
                    HostEvent::RunEnded {
                        outcome: RunOutcome::Failed {
                            error: LoopError::InvalidPrompt { message: text },
                        },
                        turn: None,
                    },
                );
                return;
            }
        }
        if idle {
            self.start_run(id, Work::Prompt(prompt.into_message(None)));
            return;
        }
        match delivery {
            Delivery::Steer => lock(&session.steering).push_back(prompt),
            Delivery::Queue => session.queued.push_back(prompt),
            // First in the queue, then the stop: the run's end starts it
            // before anything else could.
            Delivery::Interrupt => {
                session.queued.push_front(prompt);
                self.cancel(id);
            }
        }
    }

    /// Stop what `id` runs: the wait on its agents, its run or shell
    /// command in flight, else a pause. An idle session's flag would stay
    /// set and cancel every run its agents start, so only a run or a
    /// shell command in flight takes it.
    fn cancel(&mut self, id: SessionId) {
        if self.waiting.contains(&id) {
            self.end_waiting(id);
        } else if self.sessions[&id].idle.is_none() || !self.sessions[&id].shells.is_empty() {
            self.sessions[&id].cancel.cancel();
        } else {
            self.end_paused(id);
        }
    }

    /// Take the newest pending prompt for `delivery` back out of `id`'s
    /// queues and report it, so the sender can edit and resubmit it.
    /// `content` is `None` when that queue held nothing.
    fn withdraw_prompt(&mut self, id: SessionId, delivery: Delivery) {
        let session = self.sessions.get_mut(&id).expect("session checked");
        let prompt = match delivery {
            Delivery::Steer => lock(&session.steering).pop_back(),
            Delivery::Queue => session.queued.pop_back(),
            Delivery::Interrupt => session.queued.pop_front(),
        };
        self.bus.publish(id, withdrawn(delivery, prompt));
    }

    /// Fire title generation at run start for an interactive session
    /// that still lacks a recorded title. `title_pending` stays set
    /// until a title records, so a failed attempt retries on the next
    /// run.
    fn kick_title(&mut self, id: SessionId, prompt: &Message) {
        let (user, reply, workdir, env, model) = {
            let Some(session) = self.sessions.get(&id) else {
                return;
            };
            if !session.title_pending || !session.interactive {
                return;
            }
            let Some(idle) = session.idle.as_ref() else {
                return;
            };
            let user = if idle.cx.history.is_empty() {
                crate::cli_loop_run::first_user_text(prompt)
            } else {
                crate::title::source_text(&idle.cx.history)
            };
            if user.trim().is_empty() {
                return;
            }
            let reply = idle
                .cx
                .history
                .iter()
                .find(|m| m.role == Role::Assistant)
                .map(|m| crate::cli_loop_run::first_user_text(m))
                .unwrap_or_default();
            (
                user,
                reply,
                idle.cx.workdir.clone(),
                idle.cx.env.clone(),
                session.state.model.clone(),
            )
        };
        self.generate_title(id, &user, &reply, &workdir, &env, &model);
    }

    fn start_run(&mut self, id: SessionId, work: Work) {
        if self.over_budget(id) {
            return;
        }
        if let Work::Prompt(prompt) = &work {
            self.kick_title(id, prompt);
        }
        self.switch_plugins(id);
        let question = self.question_tool(id);
        let root = self.root_of(id);
        let session = self.sessions.get_mut(&id).expect("session checked");
        let model = session.state.model.clone();
        let (provider, bare_model) = match self.registry.resolve(&model) {
            Ok(resolved) => (Arc::clone(resolved.provider), resolved.model),
            Err(err) => {
                let message = unresolvable_model_message(&self.registry, &model, err);
                self.fail_start(id, work, message);
                return;
            }
        };
        flush_pending(&self.bus, id, session);
        let Some(Idle {
            mut cx,
            mut recorder,
        }) = session.idle.take()
        else {
            return;
        };
        if session.unsaved.load(Ordering::Relaxed) {
            notice(&self.bus, id, NoticeLevel::Warning, UNSAVED.to_owned());
        }
        apply_forked_snapshot(&self.bus, id, session, &mut cx);
        cx.model = bare_model;
        cx.session = Some(id);
        cx.output_dir = session.output_dir();
        fit_context(&mut cx, &self.registry, &model, session.output_cap);
        if std::mem::take(&mut session.thinking_changed) {
            cx.thinking_level = session.state.thinking;
            if let Some(recorder) = recorder.as_mut() {
                report_write(
                    &self.bus,
                    id,
                    recorder.append(&thinking_entry(cx.thinking_level)),
                );
            }
        }
        if std::mem::take(&mut session.model_changed)
            && let Some(recorder) = recorder.as_mut()
        {
            report_write(&self.bus, id, recorder.set_model(&model));
        }
        let mcp = mcp_lease(&self.bus, id, session);
        session.limit = None;

        show_window(&self.bus, id, &mut session.usage, cx.context_window);
        session.cancel.reset();
        session.state.working = true;
        let mut gate = session.gate.clone().with_cancel(session.cancel.clone());
        gate = gate.with_workdir(cx.workdir.clone(), cx.confine_paths);
        if session.interactive {
            gate = gate.with_asker(asker(&self.bus, &self.asks, &self.next_request, id));
        }
        let work = match work {
            Work::Prompt(prompt) => Work::Prompt(Message {
                parent: cx.history.last().map(|m| m.id),
                ..prompt
            }),
            Work::Compact => Work::Compact,
        };
        session.packages.prompt = work.prompt();
        let tools = run_tools(session, id, &self.tx, question);
        let worktree = session.link.as_ref().and_then(|l| l.worktree.clone());
        let checkpoint = checkpoint(id, session, &work, &cx);
        let run = Run {
            session: id,
            work,
            provider,
            tools,
            cx,
            recorder,
            usage: session.usage,
            numbers: Arc::clone(&session.numbers),
            loop_cfg: session.loop_cfg,
            cancel: session.cancel.clone(),
            gate,
            steering: Arc::clone(&session.steering),
            inbox: Arc::clone(&session.inbox),
            plugins: session.plugins.clone(),
            mcp,
            bus: Arc::clone(&self.bus),
            limits: run_limits(session, root),
            worktree,
            checkpoint,
        };
        let state = session.state.clone();
        self.bus.publish(id, HostEvent::StateChanged { state });
        self.arm_swarm_watchdog(id);
        run.spawn(self.tx.clone());
    }

    /// Report that `id`'s model could not be resolved, fail `work` and every
    /// prompt already queued behind it, and let the session schedule its
    /// next work instead of stranding the queue. The prompts stay in the
    /// conversation, so they are there once the session has a model.
    fn fail_start(&mut self, id: SessionId, mut work: Work, message: String) {
        notice(&self.bus, id, NoticeLevel::Error, message.clone());
        let outcome = RunOutcome::Failed {
            error: LoopError::Provider { message },
        };
        loop {
            if let Work::Prompt(prompt) = work
                && let Some(session) = self.sessions.get_mut(&id)
            {
                session.pending_history.push(prompt);
                flush_pending(&self.bus, id, session);
                self.record_stop(id, &outcome);
            }
            self.bus.publish(
                id,
                HostEvent::RunEnded {
                    outcome: outcome.clone(),
                    turn: None,
                },
            );
            self.deliver(id, &outcome, &[], Usage::default(), Duration::ZERO);
            let next = if self.shutting_down {
                None
            } else {
                self.sessions
                    .get_mut(&id)
                    .and_then(|session| session.queued.pop_front())
            };
            let Some(next) = next else {
                break;
            };
            work = Work::Prompt(next.into_message(None));
        }
        self.wake(id);
        self.end_orphans(id);
        self.start_waiting();
        self.reap_agent(id);
    }

    /// Cancel a running swarm member when its per-run deadline of
    /// `swarm_timeout_ms` passes. Armed at run start and disarmed at
    /// run end, so children queued behind the running limit burn none
    /// of their budget and a late fire cannot cancel the member's next
    /// run. Deadline and user cancellation both surface as
    /// `Cancelled`.
    fn arm_swarm_watchdog(&mut self, id: SessionId) {
        let Some(session) = self.sessions.get(&id) else {
            return;
        };
        let is_swarm_member = session
            .link
            .as_ref()
            .is_some_and(|link| link.batch_id.is_some());
        let timeout = if is_swarm_member {
            session.agents.as_ref().map(|setup| {
                let budget = Duration::from_millis(setup.swarm_timeout_ms);
                self.swarm_requeues
                    .get(&id)
                    .map_or(budget, |state| budget.saturating_sub(state.since.elapsed()))
            })
        } else {
            None
        };
        let Some(timeout) = timeout else {
            return;
        };
        let armed = Arc::new(AtomicBool::new(true));
        if let Some(previous) = self.watchdogs.insert(id, Arc::clone(&armed)) {
            previous.store(false, Ordering::Relaxed);
        }
        let cancel = session.cancel.clone();
        let shutdown = Arc::clone(&self.engine_shutdown);
        thread::spawn(move || {
            let mut elapsed = Duration::ZERO;
            while elapsed < timeout {
                if shutdown.load(Ordering::Relaxed) || !armed.load(Ordering::Relaxed) {
                    return;
                }
                let step = timeout
                    .checked_sub(elapsed)
                    .map_or(WATCHDOG_SLICE, |rest| WATCHDOG_SLICE.min(rest));
                thread::sleep(step);
                elapsed += step;
            }
            if armed.load(Ordering::Relaxed) && !shutdown.load(Ordering::Relaxed) {
                cancel.cancel();
            }
        });
    }

    fn finish(&mut self, finished: Finished) {
        let Finished {
            session: id,
            mut cx,
            mut recorder,
            usage,
            outcome,
            run_time,
            limit,
            note,
        } = finished;
        if let Some(armed) = self.watchdogs.remove(&id) {
            armed.store(false, Ordering::Relaxed);
        }
        // Read before the session borrow goes out for the bookkeeping
        // below; the check itself runs after it.
        let goal = (outcome == RunOutcome::Completed)
            .then(|| {
                self.sessions
                    .get(&id)
                    .and_then(|s| s.state.goal.clone())
                    .filter(|g| !g.trim().is_empty())
            })
            .flatten();
        let Some(session) = self.sessions.get_mut(&id) else {
            return;
        };
        session.limit = session.limit.or(limit);
        session.note = note;
        session.run_time += run_time;
        let turn = session.packages.end_of(&cx.history, run_time);
        let run_time = session.run_time;
        append_history(
            &self.bus,
            id,
            &mut cx,
            recorder.as_mut(),
            session.pending_history.drain(..),
        );
        flush_entries(
            &self.bus,
            id,
            recorder.as_mut(),
            session.pending_entries.drain(..),
        );
        if !session.interactive && session.title_pending {
            session.title_pending = false;
            self.headless_title(id, &cx);
        }
        if let Some(goal) = goal {
            let model = self.sessions[&id].state.model.clone();
            self.check_goal(id, &cx, &model, &goal);
        }
        let requeued = self.requeue_rate_limited(id, &outcome);
        let reply = if requeued || self.unread_mail(id, &outcome) {
            None
        } else {
            // The runner's totals carry the price-adjusted cost and
            // the context fill, unlike the budget's raw counters.
            self.take_report(id, &outcome, &cx.history, usage, run_time)
        };
        let paused = if outcome == RunOutcome::Cancelled {
            self.cancel_children(id)
        } else {
            Vec::new()
        };
        let Some(session) = self.sessions.get_mut(&id) else {
            return;
        };
        session.usage = usage;
        let idle = Idle { cx, recorder };
        let state = come_to_rest(&self.bus, &self.registry, id, session, idle);
        if !requeued {
            self.record_stop(id, &outcome);
        }
        self.publish_run_end(id, outcome, turn, requeued);
        self.settle_turn(id, turn);
        let next = if self.shutting_down {
            None
        } else {
            self.sessions
                .get_mut(&id)
                .and_then(|session| session.queued.pop_front())
        };
        self.deny_asks_of(id);
        self.bus.publish(id, HostEvent::StateChanged { state });
        if let Some(taken) = reply {
            self.send_report(taken);
        }
        match next {
            Some(prompt) => self.start_run(id, Work::Prompt(prompt.into_message(None))),
            None => {
                self.wake(id);
            }
        }
        self.end_orphans(id);
        for child in paused {
            self.end_paused(child);
        }
        self.start_waiting();
        self.reap_agent(id);
    }

    /// Settles pending steering and publishes a run's end in client order.
    /// Child withdrawals precede settlement; retrying children retain steering.
    fn publish_run_end(
        &mut self,
        id: SessionId,
        outcome: RunOutcome,
        turn: Option<TurnEnd>,
        requeued: bool,
    ) {
        let (child, withdrawn) = self.sessions.get_mut(&id).map_or_else(
            || (false, Vec::new()),
            |session| {
                let child = session.link.is_some();
                let withdrawn = if requeued {
                    Vec::new()
                } else {
                    settle_steering(session, child || outcome == RunOutcome::Cancelled)
                };
                (child, withdrawn)
            },
        );
        if child {
            hand_back_steers(&self.bus, id, withdrawn);
            self.bus.publish(id, HostEvent::RunEnded { outcome, turn });
        } else {
            self.bus.publish(id, HostEvent::RunEnded { outcome, turn });
            hand_back_steers(&self.bus, id, withdrawn);
        }
    }

    /// Stop every agent under `root`, whose agents used their budget,
    /// and tell the user. Spawns are refused until the next user prompt
    /// resets the count.
    fn budget_spent(&mut self, root: SessionId) {
        let budget = self
            .sessions
            .get(&root)
            .and_then(|s| s.agents.as_ref())
            .map_or(0, |setup| setup.budget);
        let under: Vec<SessionId> = self
            .sessions
            .keys()
            .copied()
            .filter(|id| self.descends_from(*id, root))
            .collect();
        for id in under {
            let waiting = self.waiting.contains(&id);
            let session = self.sessions.get_mut(&id).expect("listed above");
            if waiting {
                session.limit = Some(AgentLimit::Budget);
                self.end_waiting(id);
            } else if session.idle.is_none() {
                session.limit = Some(AgentLimit::Budget);
                session.cancel.cancel();
            } else if session
                .link
                .as_ref()
                .is_some_and(|link| link.report.is_some())
            {
                session.limit = Some(AgentLimit::Budget);
                self.end_paused(id);
            }
        }
        notice(
            &self.bus,
            root,
            NoticeLevel::Warning,
            format!(
                "The agents were stopped, because they used their budget of {budget} tokens \
                 since your last prompt."
            ),
        );
    }

    /// End a run of the agent `id` before it starts when its tree used
    /// the agent budget, and report that.
    fn over_budget(&mut self, id: SessionId) -> bool {
        let Some(session) = self.sessions.get_mut(&id) else {
            return false;
        };
        let budgeted = session.agents.as_ref().is_some_and(|s| s.budget > 0);
        if session.link.is_none() || !budgeted || !session.spend.is_spent() {
            return false;
        }
        session.limit = Some(AgentLimit::Budget);
        self.publish_run_end(id, RunOutcome::Cancelled, None, false);
        self.deliver(
            id,
            &RunOutcome::Cancelled,
            &[],
            Usage::default(),
            Duration::ZERO,
        );
        true
    }

    /// Whether the agent `id`, whose run completed, has messages it has
    /// not read yet. It runs again to read them before it reports, so
    /// the sender's words reach its result.
    fn unread_mail(&self, id: SessionId, outcome: &RunOutcome) -> bool {
        *outcome == RunOutcome::Completed
            && !self.shutting_down
            && self
                .sessions
                .get(&id)
                .is_some_and(|s| s.link.is_some() && !lock(&s.inbox).is_empty())
    }

    /// End the foreground agents of `id` still waiting for a slot: the
    /// run that waited on them is over.
    fn end_orphans(&mut self, id: SessionId) {
        let orphans: Vec<SessionId> = self
            .waiting
            .iter()
            .copied()
            .filter(|w| {
                self.sessions[w]
                    .link
                    .as_ref()
                    .is_some_and(|l| l.parent == id && !l.background)
            })
            .collect();
        for orphan in orphans {
            self.end_waiting(orphan);
        }
    }

    /// Cancel the running children of `id`, whose run was cancelled,
    /// and return its idle ones for the caller to end once `id` is
    /// idle. Children may not have seen the cancel yet, and `id`'s own
    /// flag resets when it goes idle, so they get their own. Background
    /// children keep running.
    fn cancel_children(&self, id: SessionId) -> Vec<SessionId> {
        let mut idle = Vec::new();
        for (child_id, child) in &self.sessions {
            if child
                .link
                .as_ref()
                .is_some_and(|l| l.parent == id && !l.background)
            {
                match child.idle {
                    None => child.cancel.cancel(),
                    Some(_) => idle.push(*child_id),
                }
            }
        }
        idle
    }

    /// Deny every permission ask the ended run of `session` still has
    /// parked. A run that ends mid-ask, such as a cancelled child,
    /// otherwise leaves the ask and its reply channel in `asks`
    /// forever, because only [`Self::resolve_permission`] removes
    /// entries.
    fn deny_asks_of(&self, session: SessionId) {
        let stale: Vec<RequestId> = lock(&self.asks)
            .iter()
            .filter_map(|(id, (asker, _))| (*asker == session).then_some(*id))
            .collect();
        for request_id in stale {
            self.resolve_permission(request_id, PermissionDecision::Deny);
        }
    }

    /// Drop a finished agent whose result was already delivered.
    ///
    /// The agent's transcript stays in its session file, and a later
    /// prompt, message or `swarm resume` reopens it from there
    /// (`reopen_agent`), so hosting the idle session would only pin its
    /// whole history in RAM for the engine's life. An agent without a
    /// file, or with one that misses messages, stays hosted, since nothing
    /// could bring it back.
    fn reap_agent(&mut self, id: SessionId) {
        let Some(session) = self.sessions.get(&id) else {
            return;
        };
        let delivered = session.path.is_some()
            && !session.unsaved.load(Ordering::Relaxed)
            && session
                .link
                .as_ref()
                .is_some_and(|link| link.report.is_none());
        let quiet = session.idle.is_some()
            && session.queued.is_empty()
            && session.pending_history.is_empty()
            && session.pending_entries.is_empty()
            && session.shells.is_empty()
            && session.late_title.is_none()
            && !self.swarm_requeues.contains_key(&id)
            && !self.waiting.contains(&id)
            && !self
                .sessions
                .values()
                .any(|s| s.idle.is_none() && s.link.as_ref().is_some_and(|l| l.parent == id));
        if !(delivered && quiet) {
            return;
        }
        self.deny_asks_of(id);
        self.watchdogs.remove(&id);
        self.swarm_requeues.remove(&id);
        let instance = session.instance;
        self.sessions.remove(&id);
        if self.active == Some(id) {
            self.active = None;
        }
        self.bus.forget(id);
        self.report_closed(id, instance);
    }

    /// Report a session the dispatcher removed, so the host can prune
    /// its bookkeeping. The report names the launch token the open
    /// carried, so the host drops the closed instance's records and
    /// never those of a since-reopened one; engine-internal opens
    /// carry none, and the host skips their reports. The engine
    /// outliving every listener is fine.
    fn report_closed(&self, id: SessionId, instance: Option<u64>) {
        let _ = self.closed.send((id, instance));
    }

    /// Re-prompt a swarm child whose run failed on a rate limit, or
    /// report why not. The child's reply stays pending, so the swarm
    /// call keeps waiting; a timer re-prompts it after a backoff.
    /// Returns false when the child is out of requeues or out of
    /// budget, leaving `finish` to deliver the failure.
    fn requeue_rate_limited(&mut self, id: SessionId, outcome: &RunOutcome) -> bool {
        let RunOutcome::Failed {
            error: LoopError::RateLimited {
                retry_after_secs, ..
            },
        } = outcome
        else {
            return false;
        };
        if self.shutting_down {
            return false;
        }
        let Some(session) = self.sessions.get(&id) else {
            return false;
        };
        let is_pending_swarm_child = session
            .link
            .as_ref()
            .is_some_and(|link| link.batch_id.is_some() && link.report.is_some());
        if !is_pending_swarm_child {
            return false;
        }
        let budget = session.agents.as_ref().map_or(Duration::ZERO, |setup| {
            Duration::from_millis(setup.swarm_timeout_ms)
        });
        let attempts = self
            .swarm_requeues
            .get(&id)
            .map_or(0, |state| state.attempts);
        let since = self
            .swarm_requeues
            .get(&id)
            .map_or(Instant::now(), |state| state.since);
        let Some(backoff) = requeue_backoff(attempts, since.elapsed(), budget, *retry_after_secs)
        else {
            return false;
        };
        self.swarm_requeues.insert(
            id,
            RequeueState {
                attempts: attempts + 1,
                since,
            },
        );
        let reason = format!(
            "Rate limited. Trying again in {}s (attempt {} of {MAX_REQUEUES})",
            backoff.as_secs().max(1),
            attempts + 1
        );
        notice(&self.bus, id, NoticeLevel::Warning, reason.clone());
        self.bus.publish(id, HostEvent::AgentPaused { reason });
        let engine = self.tx.clone();
        let shutdown = Arc::clone(&self.engine_shutdown);
        thread::spawn(move || {
            let mut left = backoff;
            while !left.is_zero() {
                if shutdown.load(Ordering::Relaxed) {
                    return;
                }
                let step = WATCHDOG_SLICE.min(left);
                thread::sleep(step);
                left = left.saturating_sub(step);
            }
            let _ = engine.send(Input::RequeueChild { id });
        });
        true
    }

    /// Answer a requeue timer: prompt the child to continue its task.
    /// If the child is busy or has queued work, the prompt waits in
    /// line like any other.
    fn requeue_child(&mut self, id: SessionId) {
        if self.shutting_down {
            return;
        }
        let pending = self
            .sessions
            .get(&id)
            .and_then(|s| s.link.as_ref())
            .is_some_and(|link| link.batch_id.is_some() && link.report.is_some());
        if !pending {
            self.swarm_requeues.remove(&id);
            return;
        }
        let Some(session) = self.sessions.get_mut(&id) else {
            return;
        };
        let idle = session.idle.is_some() && session.queued.is_empty();
        let prompt = Prompt::from(vec![Content::Text {
            text: CONTINUE_PROMPT.to_owned(),
        }]);
        if idle {
            self.start_run(id, Work::Prompt(prompt.into_message(None)));
        } else {
            session.queued.push_back(prompt);
        }
    }

    /// Title a headless session from its finished history: the process
    /// exits after this run, so the ask happens inline at [`Self::finish`].
    fn headless_title(&mut self, id: SessionId, cx: &AgentContext) {
        let model = self.sessions[&id].state.model.clone();
        let user = crate::title::source_text(&cx.history);
        let reply = cx
            .history
            .iter()
            .find(|m| m.role == Role::Assistant)
            .map(|m| crate::cli_loop_run::first_user_text(m))
            .unwrap_or_default();
        self.generate_title(id, &user, &reply, &cx.workdir, &cx.env, &model);
    }

    /// Ask the model for a short title for the session's first
    /// exchange. Interactive sessions ask off the dispatcher thread, at
    /// run start so the title is ready before the run finishes; a
    /// headless run exits right after this one, so its title is asked
    /// for inline, before the process shuts down.
    fn generate_title(
        &mut self,
        id: SessionId,
        user: &str,
        reply: &str,
        workdir: &Path,
        env: &Environment,
        model: &str,
    ) {
        let Ok(resolved) = self.registry.resolve(model) else {
            return;
        };
        let Some(style) = self.sessions.get(&id).and_then(|s| s.title.clone()) else {
            return;
        };
        let user = user.to_string();
        let reply = reply.to_string();
        let workdir = workdir.to_path_buf();
        let env = env.clone();
        if self.sessions.get(&id).is_some_and(|s| !s.interactive) {
            let (title, spent) = kage_plugin::Invocation::session(id).scope(|| {
                crate::title::generate(
                    &style,
                    resolved.provider.as_ref(),
                    &resolved.model,
                    &user,
                    &reply,
                    &workdir,
                    &env,
                )
            });
            let spent =
                spent.map(|used| Charge::new(resolved.provider.as_ref(), &resolved.model, used));
            self.charge(id, spent);
            self.record_title(id, title);
            return;
        }
        let provider = Arc::clone(resolved.provider);
        let bare_model = resolved.model;
        let tx = self.tx.clone();
        thread::spawn(move || {
            let (title, spent) = kage_plugin::Invocation::session(id).scope(|| {
                crate::title::generate(
                    &style,
                    provider.as_ref(),
                    &bare_model,
                    &user,
                    &reply,
                    &workdir,
                    &env,
                )
            });
            let spent = spent.map(|used| Charge::new(provider.as_ref(), &bare_model, used));
            let _ = tx.send(Input::Title {
                session: id,
                title,
                spent,
            });
        });
    }

    /// Ask the model, off the run thread, whether the work since the
    /// user's last prompt met the session's goal; the verdict comes
    /// back as [`Input::GoalChecked`].
    fn check_goal(&self, id: SessionId, cx: &AgentContext, model: &str, goal: &str) {
        let tx = self.tx.clone();
        let goal = goal.to_owned();
        let resolved = self
            .registry
            .resolve(model)
            .map(|resolved| (Arc::clone(resolved.provider), resolved.model.clone()));
        let history = cx.history.clone();
        let workdir = cx.workdir.clone();
        let env = cx.env.clone();
        thread::spawn(move || {
            let (verdict, spent) = match &resolved {
                Ok((provider, bare_model)) => {
                    let (verdict, used) = kage_plugin::Invocation::session(id).scope(|| {
                        crate::goal::judge(
                            provider.as_ref(),
                            bare_model,
                            &goal,
                            &history,
                            &workdir,
                            &env,
                            &CancelFlag::new(),
                        )
                    });
                    let charge = |used| Charge::new(provider.as_ref(), bare_model, used);
                    (verdict, used.map(charge))
                }
                Err(e) => (crate::goal::Verdict::Unknown(e.to_string()), None),
            };
            let _ = tx.send(Input::GoalChecked {
                session: id,
                goal,
                verdict,
                spent,
            });
        });
    }
}

/// The tools of one run: the session's own and the ones
/// [`per_run_tools`] adds. The gate learns their risks.
fn run_tools(
    session: &Session,
    id: SessionId,
    tx: &mpsc::Sender<Input>,
    question: Option<Arc<QuestionTool>>,
) -> ToolRegistry {
    let mut tools = session.tools.clone();
    for tool in per_run_tools(session, id, tx, question) {
        tools.register(tool);
    }
    session.gate.set_risks(tools.risks());
    tools
}

/// The tools built for one run of `session`: `question` when the
/// session may ask its user, the delegation and mailbox tools its agent
/// setup allows, and `exit_plan` in plan mode.
fn per_run_tools(
    session: &Session,
    id: SessionId,
    tx: &mpsc::Sender<Input>,
    question: Option<Arc<QuestionTool>>,
) -> Vec<Arc<dyn Tool>> {
    let mut tools: Vec<Arc<dyn Tool>> = Vec::new();
    if let Some(question) = question {
        tools.push(question);
    }
    if let Some(setup) = &session.agents {
        let allows = |name: &str| session.link.as_ref().is_none_or(|l| l.allows(name));
        if delegation_available(depth_of(session), setup.max_depth) {
            let background = session.link.is_none() && setup.background != Background::Off;
            push_delegation_tools(&mut tools, id, tx, setup, background, allows);
        }
        // Mailboxing does not nest, so every agent-enabled session
        // gets it whatever its depth.
        if allows(MAILBOX_TOOL) {
            tools.push(Arc::new(MailboxTool::new(id, tx.clone())));
        }
    }
    if session.gate.plan() {
        tools.push(Arc::new(ExitPlanTool::new(
            id,
            tx.clone(),
            session.gate.clone(),
        )));
    }
    tools
}

/// Starts keeping the files of a recorded session's turn, so that the
/// turn can be taken back.
fn checkpoint(
    id: SessionId,
    session: &Session,
    work: &Work,
    cx: &AgentContext,
) -> Option<Arc<Turn>> {
    let Work::Prompt(prompt) = work else {
        return None;
    };
    let dir = session.checkpoints.as_deref()?;
    session.path.as_ref()?;
    let cancel = session.cancel.clone();
    Turn::begin(dir, &cx.workdir, &cx.env, id, prompt.id, cancel).map(Arc::new)
}

/// The bounds of an agent run of `session`, under the main session
/// `root`: its definition's turn limit and timeout over the setup's,
/// and the tree's budget. A main session's runs have none.
fn run_limits(session: &Session, root: SessionId) -> Limits {
    let (Some(link), Some(setup)) = (&session.link, &session.agents) else {
        return Limits::default();
    };
    let def = setup.defs.get(&link.agent);
    let max_turns = (setup.max_turns > 0).then_some(setup.max_turns);
    Limits {
        max_turns: def.and_then(|d| d.max_turns).or(max_turns),
        timeout: def.and_then(|d| d.timeout).or(setup.timeout),
        budget: (setup.budget > 0).then(|| Budget {
            spend: Arc::clone(&session.spend),
            tokens: setup.budget,
            root,
        }),
    }
}

/// Lend the session's MCP servers to its next run with the restarts
/// waiting for it. Without servers, the restarts fail at once.
fn mcp_lease(bus: &Bus, id: SessionId, session: &mut Session) -> Option<McpLease> {
    let Some(manager) = session.mcp.take() else {
        for name in session.mcp_restarts.drain(..) {
            restart_failed(bus, id, &name, &McpError::Unknown(name.clone()));
        }
        return None;
    };
    let mut restarts = session
        .plugins
        .as_ref()
        .map(|rt| kage_plugin::Invocation::session(id).scope(|| rt.take_mcp_restarts()))
        .unwrap_or_default();
    restarts.append(&mut session.mcp_restarts);
    Some(McpLease {
        manager,
        restarts,
        specs: session.mcp_specs.take(),
    })
}

/// Add the delegation tools a session may call while its depth
/// is under the limit: the single `agent` tool, taking `background`
/// when asked, and the `swarm` tool, each when the session's agent
/// definition `allows` it.
fn push_delegation_tools(
    tools: &mut Vec<Arc<dyn Tool>>,
    id: SessionId,
    tx: &mpsc::Sender<Input>,
    setup: &AgentSetup,
    background: bool,
    allows: impl Fn(&str) -> bool,
) {
    if allows(AGENT_TOOL) {
        tools.push(Arc::new(AgentTool::new(
            id,
            tx.clone(),
            &setup.defs,
            background,
        )));
    }
    if allows(SWARM_TOOL) {
        tools.push(Arc::new(SwarmTool::new(
            id,
            tx.clone(),
            &setup.defs,
            setup.swarm_max_items,
            Duration::from_millis(setup.swarm_timeout_ms),
        )));
    }
}

/// Route a run's permission questions onto the bus. The answer arrives
/// through [`CommandKind::ResolvePermission`].
fn asker(bus: &Arc<Bus>, asks: &Asks, next: &Arc<AtomicU64>, session: SessionId) -> Asker {
    let bus = Arc::clone(bus);
    let asks = Arc::clone(asks);
    let next = Arc::clone(next);
    Arc::new(move |prompt: PermissionPrompt| {
        let request_id = RequestId(next.fetch_add(1, Ordering::Relaxed));
        let (reply, answer) = crossbeam_channel::bounded(1);
        lock(&asks).insert(request_id, (session, reply));
        bus.publish(
            session,
            HostEvent::PermissionRequested {
                request_id,
                tool_call_id: Some(prompt.call_id),
                tool: prompt.tool,
                subject: prompt.subject,
                input: prompt.input,
                grant: prompt.grant,
                change: prompt.change,
            },
        );
        Some(answer)
    })
}

/// Load a forked child's copied conversation into `cx` at its first
/// run start. The snapshot sits in the child's own session file from
/// spawn on, so a child queued behind the running limit holds
/// kilobytes instead of the whole parent transcript.
fn apply_forked_snapshot(bus: &Bus, id: SessionId, session: &mut Session, cx: &mut AgentContext) {
    let Some(link) = session.link.as_mut() else {
        return;
    };
    let Some(path) = link.lazy_history.take() else {
        return;
    };
    match kage_session::replay(&path) {
        Ok(replay) => {
            cx.history = recorded_history(replay.history, session.loop_cfg.output);
            cx.budget = kage_loop::TokenBudget {
                used_input: replay.usage_total.input,
                used_output: replay.usage_total.output,
                used_cache_read: replay.usage_total.cache_read,
                used_cache_write: replay.usage_total.cache_write,
                current_context: replay.usage_total.last_context,
            };
        }
        Err(err) => notice(
            bus,
            id,
            NoticeLevel::Warning,
            format!("Could not load the forked conversation: {err}"),
        ),
    }
    link.inherited_until = cx.history.last().map(|m| m.id);
}

/// What each prompt says once kage stopped saving its session.
/// What a user is told of a session kage stopped saving.
pub(crate) const UNSAVED: &str = "This session is no longer saved, because writing to its file failed. \
     Start a new session to save again.";

/// Tell the user when writing to the session file failed. The first
/// failure stops the recorder, so the writes it refuses after that say
/// nothing more.
fn report_write(bus: &Bus, id: SessionId, result: Result<(), kage_session::SessionError>) {
    let Err(err) = result else {
        return;
    };
    if matches!(err, kage_session::SessionError::Poisoned { .. }) {
        return;
    }
    notice(
        bus,
        id,
        NoticeLevel::Error,
        format!("Could not save to the session: {err}"),
    );
    bus.publish(id, HostEvent::SavingStopped);
}

/// What the user is told when a session recorded on `wanted` goes on with
/// `used`. One that never had a model lost none.
fn model_fallback(wanted: &str, used: &str) -> Option<String> {
    (!wanted.is_empty()).then(|| {
        format!("The model of this session, {wanted}, is not available. Using {used} instead.")
    })
}

/// The run-failure message for a model the registry cannot resolve:
/// it names the credentials when none are registered, so a headless
/// start points at the fix instead of the model.
fn unresolvable_model_message(
    registry: &ProviderRegistry,
    model: &str,
    err: impl std::fmt::Display,
) -> String {
    if crate::has_usable_provider(registry) {
        format!("The model {model} is not available: {err}")
    } else {
        "No provider credentials were found. Add them with `kage auth login`, an environment \
         variable or the provider settings."
            .to_owned()
    }
}

/// Warn once a session's registry is built about `tools.<name>`
/// tables that name no tool: a typo or the wrong case would otherwise
/// sit in the config doing nothing, and a disable meant for safety would
/// silently not apply.
fn warn_unmatched(bus: &Bus, id: SessionId, names: BTreeSet<String>) {
    for name in names {
        notice(
            bus,
            id,
            NoticeLevel::Warning,
            format!("tools.{name} matches no tool, so it is ignored. Check the name and its case."),
        );
    }
}

fn notice(bus: &Bus, id: SessionId, level: NoticeLevel, text: String) {
    bus.publish(
        id,
        HostEvent::Notice {
            level,
            text,
            transient: false,
        },
    );
}

/// Give `session` back what its run held, and return the state it is in
/// then. A model chosen during the run applies from here on.
///
/// The cancel flag is cleared, because a set flag on an idle session would
/// cancel any run its agents start, through the tree.
fn come_to_rest(
    bus: &Bus,
    registry: &ProviderRegistry,
    id: SessionId,
    session: &mut Session,
    mut idle: Idle,
) -> SessionState {
    if session.model_changed {
        let model = &session.state.model;
        fit_context(&mut idle.cx, registry, model, session.output_cap);
        show_window(bus, id, &mut session.usage, idle.cx.context_window);
    }
    session.idle = Some(idle);
    record_late_title(bus, id, session);
    settle_charges(bus, id, session);
    session.state.working = !session.shells.is_empty();
    session.cancel.reset();
    session.sync_state();
    session.state.clone()
}

/// Put `window` on `usage` and tell clients when it changed, so the
/// footer follows a model switch before the next turn reports usage.
fn show_window(bus: &Bus, id: SessionId, usage: &mut Usage, window: u64) {
    if usage.context_window != window {
        usage.context_window = window;
        bus.publish(id, HostEvent::UsageUpdated { usage: *usage });
    }
}

/// Usage totals carried by a context's token budget.
fn usage_of(cx: &AgentContext) -> Usage {
    Usage {
        total: TokenUsage {
            input: cx.budget.used_input,
            output: cx.budget.used_output,
            cache_read: cx.budget.used_cache_read,
            cache_write: cx.budget.used_cache_write,
        },
        context_used: cx.budget.current_context,
        context_window: cx.context_window,
        cost: 0.0,
        cost_status: kage_core::CostStatus::default(),
        context_estimated: false,
    }
}

/// Clone `cx` with an empty history, for commands that replace the
/// conversation wholesale right after.
fn clone_shallow(cx: &AgentContext) -> AgentContext {
    AgentContext {
        history: Vec::new(),
        model: cx.model.clone(),
        system_prompt: cx.system_prompt.clone(),
        model_instructions: Arc::clone(&cx.model_instructions),
        workdir: cx.workdir.clone(),
        context_window: cx.context_window,
        max_output_tokens: cx.max_output_tokens,
        thinking_level: cx.thinking_level,
        reasoning: cx.reasoning,
        produces: cx.produces,
        accepts: cx.accepts,
        confine_paths: cx.confine_paths,
        env: cx.env.clone(),
        budget: cx.budget,
        session: None,
        output_dir: None,
    }
}

/// A recorded conversation as the model reads it again, with the results of
/// tools cut to `limits`.
fn recorded_history(history: Vec<Arc<Message>>, limits: OutputLimits) -> Vec<Arc<Message>> {
    let cut = |message| kage_core::message::within_limits(message, limits);
    history.into_iter().map(cut).collect()
}

/// Restores the conversation, token totals and thinking level a replay
/// saved, and returns the plan mode the session ended in, or `None` when it
/// kept the one it started with. A session that never changed its thinking
/// level keeps the one of `cx`. Every way to open a saved session uses this,
/// so each restores the same. The conversation moves out of `replay`, its
/// tool results within `limits`.
pub(crate) fn restore_replay(
    cx: &mut AgentContext,
    replay: &mut kage_session::ReplayResult,
    limits: OutputLimits,
) -> Option<bool> {
    cx.history = recorded_history(std::mem::take(&mut replay.history), limits);
    cx.budget = kage_loop::TokenBudget {
        used_input: replay.usage_total.input,
        used_output: replay.usage_total.output,
        used_cache_read: replay.usage_total.cache_read,
        used_cache_write: replay.usage_total.cache_write,
        current_context: replay.usage_total.last_context,
    };
    if let Some(level) = &replay.thinking_level {
        cx.thinking_level = ThinkingLevel::parse(level);
    }
    replay.plan_mode
}

fn title_entry(title: String) -> kage_session::SessionEntry {
    kage_session::SessionEntry::Title(kage_session::SessionTitle {
        id: kage_session::EntryId::new(),
        ts: chrono::Utc::now(),
        title,
    })
}

/// Move the steers `session`'s run never took to the front of its
/// queue, or, when they must be `withdrawn`, take them out and return
/// them, oldest first.
///
/// A steer was meant for the run it arrived during. Running it after a
/// cancel would undo the cancel, and over RPC its prompt has already
/// been answered, so nobody would be waiting on that run. A live-only
/// child's leftovers also return instead of starting another run.
fn settle_steering(session: &mut Session, withdrawn: bool) -> Vec<Prompt> {
    let leftover: Vec<Prompt> = lock(&session.steering).drain(..).collect();
    if withdrawn {
        return leftover;
    }
    for prompt in leftover.into_iter().rev() {
        session.queued.push_front(prompt);
    }
    Vec::new()
}

/// Report each of `steers` as withdrawn, newest first, so a client can
/// put them back where they were typed.
fn hand_back_steers(bus: &Bus, id: SessionId, steers: Vec<Prompt>) {
    for prompt in steers.into_iter().rev() {
        bus.publish(id, withdrawn(Delivery::Steer, Some(prompt)));
    }
}

/// The report that `prompt` left the queue of `delivery`.
fn withdrawn(delivery: Delivery, prompt: Option<Prompt>) -> HostEvent {
    let (id, content) = prompt.map(|prompt| (prompt.id, prompt.content)).unzip();
    HostEvent::PromptWithdrawn {
        delivery,
        id,
        content,
    }
}

/// Write the title that arrived while `session` was busy, now that its
/// recorder is back.
fn record_late_title(bus: &Bus, id: SessionId, session: &mut Session) {
    let Some(title) = session.late_title.take() else {
        return;
    };
    if let Some(recorder) = session.idle.as_mut().and_then(|i| i.recorder.as_mut()) {
        report_write(bus, id, recorder.append(&title_entry(title)));
    }
}

/// Adds what the engine's own requests used to the totals of `session`, once
/// its recorder is there to keep them.
fn settle_charges(bus: &Bus, id: SessionId, session: &mut Session) {
    let Some(idle) = session.idle.as_mut() else {
        return;
    };
    if session.late_charges.is_empty() {
        return;
    }
    for charge in session.late_charges.drain(..) {
        let recorder = idle.recorder.as_mut();
        let settled = charge.settle(&mut session.usage, &session.numbers, recorder);
        report_write(bus, id, settled);
    }
    let usage = session.usage;
    bus.publish(id, HostEvent::UsageUpdated { usage });
}

/// Append `messages` to `cx`'s history, each after the one before, and
/// record them.
fn append_history(
    bus: &Bus,
    id: SessionId,
    cx: &mut AgentContext,
    mut recorder: Option<&mut Recorder>,
    messages: impl IntoIterator<Item = Message>,
) {
    for message in messages {
        let message = Message {
            parent: cx.history.last().map(|m| m.id),
            ..message
        };
        if let Some(recorder) = recorder.as_deref_mut() {
            report_write(bus, id, recorder.message(&message));
        }
        cx.history.push(Arc::new(message));
    }
}

/// Append the entries that queued while the session was busy. Callers hold the recorder.
fn flush_entries(
    bus: &Bus,
    id: SessionId,
    recorder: Option<&mut Recorder>,
    entries: impl IntoIterator<Item = kage_session::SessionEntry>,
) {
    let Some(recorder) = recorder else {
        return;
    };
    for entry in entries {
        report_write(bus, id, recorder.append(&entry));
    }
}

/// Persist a session mode toggle as a `kind` custom entry: now when
/// the recorder is idle, else once the run hands it back.
fn record_mode(bus: &Bus, id: SessionId, session: &mut Session, kind: &str, on: bool) {
    let entry = kage_session::SessionEntry::Custom(kage_session::Custom {
        id: kage_session::EntryId::new(),
        ts: chrono::Utc::now(),
        kind: kind.to_owned(),
        data: serde_json::json!({ "on": on }),
    });
    match session
        .idle
        .as_mut()
        .and_then(|idle| idle.recorder.as_mut())
    {
        Some(recorder) => report_write(bus, id, recorder.append(&entry)),
        None => session.pending_entries.push(entry),
    }
}

/// Move the messages that arrived while `session` was busy into its
/// history, once it is idle.
fn flush_pending(bus: &Bus, id: SessionId, session: &mut Session) {
    if let Some(Idle { cx, recorder }) = session.idle.as_mut() {
        append_history(
            bus,
            id,
            cx,
            recorder.as_mut(),
            session.pending_history.drain(..),
        );
        flush_entries(
            bus,
            id,
            recorder.as_mut(),
            session.pending_entries.drain(..),
        );
    }
}

/// Clear the working flag of an idle session once no shell command runs
/// any more, and publish the change.
fn settle_working(bus: &Bus, id: SessionId, session: &mut Session) {
    let working = session.idle.is_none() || !session.shells.is_empty();
    session.state.working = working;
    session.sync_state();
    let state = session.state.clone();
    bus.publish(id, HostEvent::StateChanged { state });
}

/// Session entry recording `level`, written as [`AUTO_THINKING`] when
/// the level is automatic.
fn thinking_entry(level: Option<ThinkingLevel>) -> kage_session::SessionEntry {
    kage_session::SessionEntry::ThinkingLevelChange(kage_session::ThinkingLevelChange {
        id: kage_session::EntryId::new(),
        ts: chrono::Utc::now(),
        level: level
            .map_or(AUTO_THINKING, ThinkingLevel::as_str)
            .to_owned(),
    })
}

/// How the automatic thinking level is named in session entries, the
/// ACP thinking option and the TUI.
/// How often a swarm timeout watchdog rechecks its run-end flag, so a
/// disarmed or shutdown watchdog stops within this slice.
const WATCHDOG_SLICE: Duration = Duration::from_millis(250);

/// Most turns the engine starts on its own toward an unmet goal before
/// it waits for the user.
const MAX_GOAL_TURNS: u32 = 8;

/// Most times a swarm child may be requeued after a rate limit
/// before its next failure is delivered to the swarm call.
const MAX_REQUEUES: u32 = 5;

/// Base of the requeue backoff: 3s doubled per attempt, capped below.
const REQUEUE_BASE: Duration = Duration::from_secs(3);

/// Longest the requeue backoff ever waits, provider hint included.
const REQUEUE_CAP: Duration = Duration::from_secs(60);

/// What a requeued swarm child is prompted with: the failed run left
/// its task in the child's history, so this is enough to go on.
const CONTINUE_PROMPT: &str = "continue";

/// Requeue bookkeeping for a rate-limited swarm child.
struct RequeueState {
    attempts: u32,
    /// When the child's shared timeout budget started counting.
    since: Instant,
}

/// How long a rate-limited swarm child waits before its next try, or
/// `None` when it gets none: it has used [`MAX_REQUEUES`] already or
/// burned its share of the timeout budget. The wait is the provider's
/// hint or the doubled base, whichever is longer, capped by
/// [`REQUEUE_CAP`] and by what is left of the budget.
fn requeue_backoff(
    attempts: u32,
    elapsed: Duration,
    budget: Duration,
    retry_after_secs: Option<u64>,
) -> Option<Duration> {
    if attempts >= MAX_REQUEUES {
        return None;
    }
    // Zero or negative budget is spent: nothing left to wait within.
    let left = budget.checked_sub(elapsed).filter(|left| !left.is_zero())?;
    let hinted = retry_after_secs.map_or(REQUEUE_BASE, |secs| {
        Duration::from_secs(secs).max(REQUEUE_BASE)
    });
    let doubled = REQUEUE_BASE * (1 << attempts);
    Some(hinted.max(doubled).min(REQUEUE_CAP).min(left))
}

pub(crate) const AUTO_THINKING: &str = "default";

/// The output cap `cx` carries when it differs from what `model` allows,
/// which only an opener that chose one sets.
fn pinned_output_cap(cx: &AgentContext, registry: &ProviderRegistry, model: &str) -> Option<u32> {
    cx.max_output_tokens
        .filter(|cap| crate::runtime_env::max_output_tokens_for(registry, model) != Some(*cap))
}

/// Set what `cx` takes from `model` (`provider/model`): its prompt
/// identity, window, output cap, thinking settings and the media it
/// reads and produces. A `pinned` output cap wins over the model's.
fn fit_context(
    cx: &mut AgentContext,
    registry: &ProviderRegistry,
    model: &str,
    pinned: Option<u32>,
) {
    crate::runtime_env::update_model(&mut cx.system_prompt, model);
    if let Some(window) = crate::runtime_env::context_window_for(registry, model) {
        cx.context_window = window;
    }
    cx.max_output_tokens =
        pinned.or_else(|| crate::runtime_env::max_output_tokens_for(registry, model));
    cx.reasoning = crate::runtime_env::reasoning_for(registry, model);
    cx.produces = crate::runtime_env::produces_for(registry, model);
    cx.accepts = crate::runtime_env::input_for(registry, model);
}

/// Refresh the parts of `state` that follow its model and chosen
/// thinking level: the level the next run sends, the levels the model
/// accepts, and its inputs.
pub(crate) fn fit_to_model(state: &mut SessionState, registry: &ProviderRegistry) {
    let reasoning = crate::runtime_env::reasoning_for(registry, &state.model);
    state.thinking_effective = reasoning.resolve(state.thinking);
    state.thinking_levels = reasoning.levels();
    state.input = crate::runtime_env::input_for(registry, &state.model);
}

/// The session id encoded in a session file name, `<id>.jsonl`.
pub(crate) fn session_id_of(path: &std::path::Path) -> Option<SessionId> {
    let stem = path.file_stem()?.to_str()?;
    ulid::Ulid::from_string(stem).ok().map(SessionId)
}

#[cfg(test)]
mod tests;
