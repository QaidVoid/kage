//! Live engine state for clients attaching to a hosted session.
//!
//! One engine subscriber per host folds every envelope into [`Live`]:
//! the message still streaming, the tool calls it started, the open
//! permission asks, the agent tree, prompt owners, working flags, and
//! how many connections hold each session. A connection attaching to a
//! hosted session replays its file and then a [`Live`] snapshot inside
//! [`Engine::hold_events`](crate::engine::Engine::hold_events), so
//! nothing reaches it twice. Live also sends [`CommandKind::Close`]
//! once a session has no attachment, no run and no open ask, so idle
//! sessions stop holding MCP servers and plugin runtimes.

use std::collections::{HashMap, HashSet};
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use kage_acp::acp::{
    MessagePhase, MessageUpdate, RunPhase, RunUpdate, SessionConfigOption, SessionInfoUpdate,
    SessionUpdate, ShellUpdate, SubagentSessionCapabilities, SubagentState, SubagentSwarm,
    SubagentUpdate, SubagentUsage, ToolCallUpdate,
};
use kage_acp::agent::{PromptContext, send_update};
use kage_core::protocol::{
    ASK_USER_QUESTION_TOOL, AgentNode, AgentState, AgentTree, Command, CommandKind, Envelope,
    Event, FileChange, HostEvent, NoticeLevel, PermissionGrant, RequestId, RunOutcome, SwarmMember,
    Usage,
};
use kage_core::sync::lock;
use kage_core::{LoopError, LoopEvent, MessageId, SessionId, ToolCallId};
use kage_jsonrpc::RpcError;

use super::CliAcpAgent;
use super::bridge::{
    Attempt, HeldUpdates, approval_meta, ask_kind, permission_call, question_input, show_change,
    spawn_ask, to_update, tool_kind, tool_title, top_agent,
};
use super::options::{Settings, Shown, config_options};
use crate::engine::Commander;

/// What a connection attaching to a hosted session is given, copied
/// under the bus lock so no envelope moves during the copy.
pub(super) struct Snapshot {
    /// The subagents under the attached session, parents first.
    pub(super) subagents: Vec<SubagentSeed>,
    /// The session's title, when one was set since the host started.
    pub(super) title: Option<String>,
    /// Loop events replaying the message in flight, in stream order.
    pub(super) flight: Vec<LoopEvent>,
    /// The message the in-flight events belong to.
    pub(super) flight_message: Option<MessageId>,
    /// Open permission requests under the attached session.
    pub(super) asks: Vec<AskSeed>,
    /// The `agent` calls the attached session's tree was built from.
    pub(super) spawns: Vec<Spawn>,
    /// The user shell commands running in the attached session, each
    /// with the tail of its output so far.
    pub(super) shells: Vec<(String, String)>,
    /// The attached session's latest usage totals, once it reported any.
    pub(super) usage: Option<Usage>,
    /// What every agent under the attached session has spent.
    pub(super) agents_usage: Usage,
}

/// One subagent an attaching client hears of.
pub(super) struct SubagentSeed {
    pub(super) session: SessionId,
    /// Session whose `agent` call started this one.
    pub(super) parent: SessionId,
    pub(super) agent: String,
    pub(super) description: String,
    /// The parent's call that started the agent.
    pub(super) tool_call_id: String,
    /// The state to announce: running, paused, or where it ended.
    pub(super) state: SubagentState,
    /// Why a paused agent paused, or why a failed one failed.
    pub(super) reason: Option<String>,
    /// Swarm batch membership, when a `swarm` call started it.
    pub(super) swarm: Option<SwarmMember>,
    /// What it used so far.
    pub(super) usage: Option<SubagentUsage>,
    /// The model it runs, once known.
    pub(super) model: Option<String>,
    /// The thinking level its runs send, once known.
    pub(super) thinking: Option<String>,
    /// Whether it runs in the background.
    pub(super) background: bool,
    /// The message in flight on the child's own session.
    pub(super) flight: Vec<LoopEvent>,
}

impl SubagentSeed {
    /// Whether the agent still runs or will again, so the bridge keeps
    /// streaming it.
    pub(super) fn live(&self) -> bool {
        matches!(
            self.state,
            SubagentState::Queued | SubagentState::Running | SubagentState::Paused
        )
    }
}

/// An open permission request with the call it reports under.
pub(super) struct AskSeed {
    pub(super) ask: OpenAsk,
    /// The root `agent` call the ask reports under, when it came from
    /// an agent instead of the attached session itself.
    pub(super) top: Option<(ToolCallId, String)>,
}

/// An open ask a client that left is to decline: the session that
/// raised it, the engine request, and whether declining means
/// answering questions with no answers rather than denying a
/// permission.
pub(super) struct AskRef {
    pub(super) session: SessionId,
    pub(super) request_id: RequestId,
    pub(super) question: bool,
}

/// A permission request still open in the engine.
#[derive(Clone)]
pub(super) struct OpenAsk {
    pub(super) request_id: RequestId,
    /// Session that asked: the attached session or an agent under it.
    pub(super) session: SessionId,
    pub(super) tool_call_id: Option<ToolCallId>,
    pub(super) tool: String,
    pub(super) input: serde_json::Value,
    pub(super) grant: PermissionGrant,
    pub(super) change: Option<FileChange>,
}

/// What a bridge seeded at attach applies before its next envelope.
pub(super) struct Seed {
    /// The `agent` calls the session's tree was built from, in spawn order.
    pub(super) spawns: Vec<Spawn>,
    /// Replayed stream state of the attached session and its live children.
    pub(super) flights: Vec<FlightSeed>,
    /// Running subagents the bridge streams and settles.
    pub(super) running: HashSet<SessionId>,
    /// The running ones paused for a rate limit, which report running
    /// again when their next run starts.
    pub(super) paused: HashSet<SessionId>,
    /// The ones waiting for a free slot, which report running when
    /// their run starts.
    pub(super) queued: HashSet<SessionId>,
}

/// One replayed session's tool inputs and provisional attempt ownership.
pub(super) struct FlightSeed {
    /// Session whose stream was replayed.
    pub(super) session: SessionId,
    /// Tool inputs the attach replay already showed, by call id.
    pub(super) seen: HashMap<String, super::bridge::SeenCall>,
    /// Tool names replayed by the attach, used when their execution ends.
    pub(super) names: HashMap<String, String>,
    /// Provisional output the attaching connection must discard on retry.
    pub(super) attempt: Option<Attempt>,
}

/// One `agent` call Live recorded, enough to rebuild its tree node.
#[derive(Clone)]
pub(super) struct Spawn {
    /// The agent's own session.
    session: SessionId,
    /// Session whose `agent` call started this agent.
    parent: SessionId,
    /// The parent's `agent` call that started this agent.
    tool_call_id: ToolCallId,
    agent: String,
    description: String,
    swarm: Option<SwarmMember>,
    /// Whether the agent runs in the background, which a parent's
    /// prompt does not wait for.
    background: bool,
}

impl Spawn {
    /// The envelope the tree folds to insert this agent.
    pub(super) fn envelope(&self) -> Envelope {
        Envelope {
            session: self.session,
            seq: 0,
            event: HostEvent::AgentSpawned {
                parent: self.parent,
                tool_call_id: self.tool_call_id.clone(),
                agent: self.agent.clone(),
                description: self.description.clone(),
                swarm: self.swarm.clone(),
                background: self.background,
            }
            .into(),
        }
    }
}

/// The message a session is still streaming, none of which its file
/// holds yet. Bounded by one message per session: cleared when the
/// message lands in the file and when the run ends.
#[derive(Default)]
struct Flight {
    message: Option<MessageId>,
    end: Option<LoopEvent>,
    text: String,
    thinking: String,
    tools: Vec<LiveTool>,
}

impl Flight {
    /// Records a tool call of the message, or refreshes the input of
    /// the one already recorded under `id`.
    fn tool(&mut self, id: &ToolCallId, name: &str, input: &serde_json::Value) {
        match self.tools.iter_mut().find(|tool| &tool.id == id) {
            Some(tool) => {
                name.clone_into(&mut tool.name);
                tool.input = input.clone();
            }
            None => self.tools.push(LiveTool {
                id: id.clone(),
                name: name.to_owned(),
                input: input.clone(),
            }),
        }
    }
}

/// A prompt a client sent.
struct SentPrompt {
    /// The connection it belongs to.
    connection: u64,
    /// Whether it is in the conversation already.
    read: bool,
}

/// A tool call of the message in flight, with its latest input.
struct LiveTool {
    id: ToolCallId,
    name: String,
    input: serde_json::Value,
}

/// Live engine state, folded by one subscriber per host.
pub(super) struct Live {
    commander: Commander,
    flight: HashMap<SessionId, Flight>,
    asks: HashMap<RequestId, OpenAsk>,
    titles: HashMap<SessionId, String>,
    /// Each client session's latest usage totals, for a client that
    /// attaches between the turns that report them.
    usage: HashMap<SessionId, Usage>,
    tree: AgentTree,
    /// The `agent` calls behind the tree, per root client session, so
    /// an attaching bridge folds a tree of its own.
    spawns: HashMap<SessionId, Vec<Spawn>>,
    /// Agent sessions announced and not ended yet.
    running: HashSet<SessionId>,
    /// Agents waiting out a rate limit before their next run, with the
    /// reason they gave.
    paused: HashMap<SessionId, String>,
    owners: HashMap<SessionId, u64>,
    /// The prompts clients sent to each session since it opened, without
    /// those that were refused or taken back.
    sent: HashMap<SessionId, HashMap<MessageId, SentPrompt>>,
    /// One admission lifetime per announcement, expired at its true terminal end.
    steering_lifetimes: HashMap<SessionId, Arc<AtomicBool>>,
    working: HashSet<SessionId>,
    /// Sessions with a run in flight, client and agent alike, with the
    /// moment it began.
    runs: HashMap<SessionId, Instant>,
    /// The tool calls each session is executing, with the moment each
    /// began. The message that made a call is in the file by then, so its
    /// [`Flight`] is over.
    calls: HashMap<SessionId, HashMap<ToolCallId, Instant>>,
    /// The user shell commands running in each session, with the tail
    /// of their output so far, for a client that attaches mid-command.
    shells: HashMap<SessionId, Vec<(String, String)>>,
    /// Connections holding each session open.
    attached: HashMap<SessionId, HashSet<u64>>,
    /// Sessions whose file misses messages, because writing to it failed.
    unsaved: HashSet<SessionId>,
    /// Sessions a close was sent for and not refused.
    closing: HashSet<SessionId>,
    /// Sessions no client holds, with the moment their current
    /// ask-hold window started: an ask open on one holds the host
    /// only up to the ask-hold cap from that moment, then the host
    /// declines it. A new ask on a clientless session starts its
    /// own window.
    orphaned: HashMap<SessionId, Instant>,
    /// The open asks an expired window already handed out to be
    /// declined. A session can be orphaned again before the engine
    /// closes them, and a second window must not hand them out again.
    handed: HashSet<RequestId>,
}

impl Live {
    /// Whether any session is working, any agent is running or waiting
    /// out a rate limit, or any ask is open.
    #[cfg_attr(not(unix), allow(dead_code, reason = "the shared host is unix only"))]
    pub(super) fn busy(&self) -> bool {
        !self.working.is_empty()
            || !self.running.is_empty()
            || !self.paused.is_empty()
            || !self.asks.is_empty()
    }

    /// The sessions whose ask-hold window started at least `cap` ago
    /// and that still hold an open ask with no client: the host
    /// declines those, so an ask nobody can answer stops holding the
    /// session and the host.
    pub(super) fn expired_ask_roots(&self, cap: Duration) -> Vec<SessionId> {
        let now = Instant::now();
        self.orphaned
            .iter()
            .filter(|(root, since)| {
                now.duration_since(**since) >= cap
                    && !self.attached.contains_key(root)
                    && self.asks.values().any(|ask| {
                        self.tree.root_of(ask.session) == **root
                            && !self.handed.contains(&ask.request_id)
                    })
            })
            .map(|(root, _)| *root)
            .collect()
    }

    /// Hands out the open asks of the sessions [`Self::expired_ask_roots`]
    /// names and forgets those sessions' windows, all under the one
    /// borrow. A client attaching meanwhile, or a second caller, cannot
    /// see a session this call took: each ask is handed out once.
    pub(super) fn take_expired_asks(&mut self, cap: Duration) -> Vec<AskRef> {
        let mut taken = Vec::new();
        for root in self.expired_ask_roots(cap) {
            let asks = self.asks_under(root);
            taken.extend(
                asks.into_iter()
                    .filter(|ask| self.handed.insert(ask.request_id)),
            );
            self.orphaned.remove(&root);
        }
        taken
    }

    /// The moment `root`'s current ask-hold window started.
    #[cfg(test)]
    pub(super) fn orphan_stamp(&self, root: SessionId) -> Option<Instant> {
        self.orphaned.get(&root).copied()
    }

    /// Whether `id` is open, closing, running or part of a live agent tree
    /// on the host, so its file must stay.
    pub(super) fn in_use(&self, id: SessionId) -> bool {
        self.attached.contains_key(&id)
            || self.closing.contains(&id)
            || self.working.contains(&id)
            || self.running.contains(&id)
            || self.tree.get(id).is_some()
    }

    pub(super) fn new(commander: Commander) -> Self {
        Self {
            commander,
            flight: HashMap::new(),
            asks: HashMap::new(),
            titles: HashMap::new(),
            usage: HashMap::new(),
            tree: AgentTree::default(),
            spawns: HashMap::new(),
            running: HashSet::new(),
            paused: HashMap::new(),
            owners: HashMap::new(),
            sent: HashMap::new(),
            steering_lifetimes: HashMap::new(),
            working: HashSet::new(),
            runs: HashMap::new(),
            calls: HashMap::new(),
            shells: HashMap::new(),
            unsaved: HashSet::new(),
            attached: HashMap::new(),
            closing: HashSet::new(),
            orphaned: HashMap::new(),
            handed: HashSet::new(),
        }
    }

    /// Folds one envelope in. Runs on the publishing thread under the
    /// bus lock.
    pub(super) fn observe(&mut self, envelope: &Envelope) {
        let is_agent = self.tree.apply(envelope);
        match &envelope.event {
            Event::Loop(event) => self.observe_loop(envelope.session, event),
            Event::Host(event) => {
                self.observe_host(envelope.session, event, is_agent);
            }
        }
    }

    fn observe_loop(&mut self, session: SessionId, event: &LoopEvent) {
        match event {
            LoopEvent::MessageStart { id } => {
                self.flight.insert(
                    session,
                    Flight {
                        message: Some(*id),
                        ..Flight::default()
                    },
                );
            }
            LoopEvent::TextDelta { delta, .. } => self.flight(session).text.push_str(delta),
            LoopEvent::ThinkingDelta { delta, .. } => self.flight(session).thinking.push_str(delta),
            LoopEvent::ToolCallStart {
                id,
                name,
                input_partial,
            }
            | LoopEvent::ToolCallArgsDelta {
                id,
                name,
                input_partial,
            } => {
                self.flight(session).tool(id, name, input_partial);
            }
            LoopEvent::ToolCallEdited { id, input } => {
                if let Some(tool) = self
                    .flight
                    .get_mut(&session)
                    .and_then(|flight| flight.tools.iter_mut().find(|tool| &tool.id == id))
                {
                    tool.input = input.clone();
                }
            }
            LoopEvent::ToolExecutionStart { id } => {
                let calls = self.calls.entry(session).or_default();
                calls.insert(id.clone(), Instant::now());
            }
            LoopEvent::ToolCallEnd { id, .. } => {
                if let Some(calls) = self.calls.get_mut(&session) {
                    calls.remove(id);
                }
            }
            LoopEvent::MessageEnd { id, .. } => {
                if let Some(flight) = self.flight.get_mut(&session)
                    && flight.message == Some(*id)
                {
                    flight.end = Some(event.clone());
                }
            }
            LoopEvent::ProviderRetry { .. }
                if self
                    .flight
                    .get(&session)
                    .is_some_and(|flight| flight.end.is_none()) =>
            {
                self.flight.remove(&session);
            }
            LoopEvent::MessageAppended { message } => {
                self.flight.remove(&session);
                let sent = self.sent.get_mut(&session);
                if let Some(prompt) = sent.and_then(|sent| sent.get_mut(&message.id)) {
                    prompt.read = true;
                }
            }
            _ => {}
        }
    }

    fn flight(&mut self, session: SessionId) -> &mut Flight {
        self.flight.entry(session).or_default()
    }

    /// Holds the permission request or the questions `event` raises as
    /// an open ask of `session`, for a client that attaches before the
    /// answer.
    fn track_ask(&mut self, session: SessionId, event: &HostEvent) {
        let ask = match event {
            HostEvent::PermissionRequested {
                request_id,
                tool_call_id,
                tool,
                input,
                grant,
                change,
                ..
            } => OpenAsk {
                session,
                request_id: *request_id,
                tool_call_id: tool_call_id.clone(),
                tool: tool.clone(),
                input: input.clone(),
                grant: grant.clone(),
                change: change.clone(),
            },
            HostEvent::QuestionAsked {
                request_id,
                tool_call_id,
                questions,
            } => OpenAsk {
                session,
                request_id: *request_id,
                tool_call_id: tool_call_id.clone(),
                tool: ASK_USER_QUESTION_TOOL.to_owned(),
                input: question_input(questions),
                grant: PermissionGrant::Tool,
                change: None,
            },
            _ => return,
        };
        let root = self.tree.root_of(session);
        if !self.attached.contains_key(&root) {
            // Nobody can answer yet, so this ask holds the session
            // from now for a full window, however long the session sat
            // orphaned before it.
            self.orphaned.insert(root, Instant::now());
        }
        self.asks.insert(ask.request_id, ask);
    }

    /// Keeps the running user shell commands of `session` and the tail
    /// of each, which a client attaching mid-command is shown.
    fn observe_shell(&mut self, session: SessionId, event: &HostEvent) {
        match event {
            HostEvent::ShellOutput { command, tail } => {
                let shells = self.shells.entry(session).or_default();
                match shells.iter_mut().find(|(running, _)| running == command) {
                    Some((_, last)) => last.clone_from(tail),
                    None => shells.push((command.clone(), tail.clone())),
                }
            }
            HostEvent::ShellFinished { command, .. } => {
                if let Some(shells) = self.shells.get_mut(&session) {
                    shells.retain(|(running, _)| running != command);
                    if shells.is_empty() {
                        self.shells.remove(&session);
                    }
                }
            }
            _ => {}
        }
    }

    fn observe_host(&mut self, session: SessionId, event: &HostEvent, is_agent: bool) {
        match event {
            HostEvent::ShellOutput { .. } | HostEvent::ShellFinished { .. } => {
                self.observe_shell(session, event);
            }
            HostEvent::PermissionRequested { .. } | HostEvent::QuestionAsked { .. } => {
                self.track_ask(session, event);
            }
            HostEvent::PermissionResolved { request_id }
            | HostEvent::QuestionClosed { request_id } => {
                self.asks.remove(request_id);
                self.handed.remove(request_id);
                if is_agent {
                    if self.tree.get(session).is_some() {
                        let root = self.tree.root_of(session);
                        self.maybe_close(root);
                    }
                } else {
                    self.maybe_close(session);
                }
            }
            HostEvent::PromptRefused { id, .. }
            | HostEvent::PromptWithdrawn { id: Some(id), .. } => self.forget_prompt(session, *id),
            HostEvent::AgentPaused { reason } => {
                self.paused.insert(session, reason.clone());
            }
            HostEvent::SavingStopped => {
                self.unsaved.insert(session);
            }
            HostEvent::RunStarted => {
                self.paused.remove(&session);
                self.runs.insert(session, Instant::now());
            }
            HostEvent::RunEnded { outcome, .. } => self.run_ended(session, outcome, is_agent),
            HostEvent::AgentSpawned { .. } => {
                if let Some(expired) = self
                    .steering_lifetimes
                    .insert(session, Arc::new(AtomicBool::new(false)))
                {
                    expired.store(true, Ordering::SeqCst);
                }
                self.running.insert(session);
                if let HostEvent::AgentSpawned { parent, .. } = event {
                    let root = self.tree.root_of(*parent);
                    let spawn = self.tree.get(session).map(|node| Spawn {
                        session,
                        parent: node.parent,
                        tool_call_id: node.tool_call_id.clone(),
                        agent: node.agent.clone(),
                        description: node.description.clone(),
                        swarm: node.swarm.clone(),
                        background: node.background,
                    });
                    if let Some(spawn) = spawn {
                        self.spawns.entry(root).or_default().push(spawn);
                    }
                }
            }
            HostEvent::StateChanged { state } => {
                if state.working {
                    self.working.insert(session);
                } else {
                    let is_agent = self.tree.get(session).is_some();
                    self.working.remove(&session);
                    if !is_agent {
                        self.maybe_close(session);
                    }
                }
            }
            HostEvent::SessionChanged { .. } => {
                self.flight.remove(&session);
            }
            HostEvent::TitleChanged { title } => {
                self.titles.insert(session, title.clone());
            }
            HostEvent::UsageUpdated { usage } if !is_agent => {
                self.usage.insert(session, *usage);
            }
            HostEvent::Notice {
                level: NoticeLevel::Warning,
                text,
                ..
            } if *text == crate::engine::busy("close") => {
                self.closing.remove(&session);
            }
            _ => {}
        }
    }

    /// Releases a finished run while preserving a rate-limited child's ownership.
    fn run_ended(&mut self, session: SessionId, outcome: &RunOutcome, is_agent: bool) {
        let requeued = matches!(
            outcome,
            RunOutcome::Failed {
                error: LoopError::RateLimited { .. }
            }
        );
        if !requeued {
            self.paused.remove(&session);
        }
        self.flight.remove(&session);
        self.calls.remove(&session);
        if !(is_agent && requeued && self.paused.contains_key(&session)) {
            self.owners.remove(&session);
            if let Some(expired) = self.steering_lifetimes.remove(&session) {
                expired.store(true, Ordering::SeqCst);
            }
        }
        self.running.remove(&session);
        self.runs.remove(&session);
        if !is_agent {
            self.prune_ended_agents(session);
            self.maybe_close(session);
        } else if !requeued && self.ended_agent_leaves(session) {
            let root = self.tree.root_of(session);
            self.tree.remove_subtree(session);
            self.retain_spawns(root);
            if root != session {
                self.maybe_close(root);
            }
        }
    }

    /// Sends `Close` for an idle session no connection holds, so its
    /// MCP servers and plugin runtimes go away. An agent still at work
    /// under the session keeps it open; the agent's own end retries
    /// the close. The engine keeps a session it cannot close yet and
    /// says so.
    fn maybe_close(&mut self, session: SessionId) {
        if self
            .attached
            .get(&session)
            .is_some_and(|owners| !owners.is_empty())
        {
            return;
        }
        // No client is left. Whatever keeps the session open now keeps
        // it only until the ask-hold cap: the moment is what the cap
        // counts from, and an ask raised later starts its own window.
        // A stamp on a session kept by work alone is harmless, since
        // only an open ask expires one.
        self.orphaned.entry(session).or_insert_with(Instant::now);
        if self.working.contains(&session) {
            return;
        }
        if self
            .asks
            .values()
            .any(|ask| self.tree.root_of(ask.session) == session)
        {
            return;
        }
        if self.agents_live_under(session) {
            return;
        }
        self.orphaned.remove(&session);
        self.closing.insert(session);
        self.commander
            .send(Command::to(session, CommandKind::Close));
    }

    /// Whether an agent under `root` still runs or will again, so the
    /// session stays open until its work is done.
    fn agents_live_under(&self, root: SessionId) -> bool {
        self.tree.under(root).iter().any(|(_, node)| {
            matches!(node.state, AgentState::Queued | AgentState::Running)
                || self.running.contains(&node.session)
                || self.paused.contains_key(&node.session)
        })
    }

    /// Whether the end of a parent run leaves `node` in the tree: a
    /// background agent still queued or running, or waiting out a rate
    /// limit, or any agent with such an agent under it.
    fn agent_kept(&self, node: &AgentNode) -> bool {
        (node.background
            && (matches!(node.state, AgentState::Queued | AgentState::Running)
                || self.running.contains(&node.session)
                || self.paused.contains_key(&node.session)))
            || self.agents_live_under(node.session)
    }

    /// Whether the agent `session`, whose run just ended for good,
    /// leaves the tree now, so a later attach reads its report from the
    /// file and its root may close. A foreground agent stays while its
    /// parent's run goes on, since the parent has not recorded the
    /// result yet; the end of that run prunes it. Nothing leaves while
    /// an agent under it still works or asks, so those keep their root.
    fn ended_agent_leaves(&self, session: SessionId) -> bool {
        let Some(node) = self.tree.get(session) else {
            return false;
        };
        let parent_busy = if self.tree.get(node.parent).is_some() {
            self.running.contains(&node.parent) || self.paused.contains_key(&node.parent)
        } else {
            self.working.contains(&node.parent)
        };
        let under = self.tree.under(session);
        (node.background || !parent_busy)
            && !self.agents_live_under(session)
            && !self
                .asks
                .values()
                .any(|ask| under.iter().any(|(_, node)| node.session == ask.session))
    }

    /// Drops the tree nodes of the depth-1 children of `session` whose
    /// run ended, keeping the background agents still at work, and
    /// drops the spawn records of every agent no longer in the tree.
    fn prune_ended_agents(&mut self, session: SessionId) {
        let roots: Vec<SessionId> = self
            .tree
            .under(session)
            .into_iter()
            .filter(|(depth, node)| *depth == 1 && !self.agent_kept(node))
            .map(|(_, node)| node.session)
            .collect();
        for root in roots {
            self.tree.remove_subtree(root);
        }
        self.retain_spawns(session);
    }

    /// Drops the spawn records of agents no longer in the tree.
    fn retain_spawns(&mut self, root: SessionId) {
        if let Some(spawns) = self.spawns.get_mut(&root) {
            spawns.retain(|spawn| self.tree.get(spawn.session).is_some());
            if spawns.is_empty() {
                self.spawns.remove(&root);
            }
        }
    }

    /// The message `session` is streaming, with the loop events that
    /// replay it in stream order.
    fn flight_events(&self, session: SessionId) -> (Option<MessageId>, Vec<LoopEvent>) {
        let flight = self.flight.get(&session);
        let message = flight.and_then(|flight| flight.message);
        let mut events = Vec::new();
        if let Some(flight) = flight {
            let id = message.unwrap_or_default();
            if let Some(id) = message {
                events.push(LoopEvent::MessageStart { id });
            }
            if !flight.thinking.is_empty() {
                events.push(LoopEvent::ThinkingDelta {
                    id,
                    delta: flight.thinking.clone(),
                });
            }
            if !flight.text.is_empty() {
                events.push(LoopEvent::TextDelta {
                    id,
                    delta: flight.text.clone(),
                });
            }
            for tool in &flight.tools {
                events.push(LoopEvent::ToolCallStart {
                    id: tool.id.clone(),
                    name: tool.name.clone(),
                    input_partial: tool.input.clone(),
                });
            }
        }
        if let Some(end) = flight.and_then(|flight| flight.end.as_ref()) {
            events.push(end.clone());
        }
        (message, events)
    }

    /// What a connection attaching to `attached` needs.
    pub(super) fn snapshot(&self, attached: SessionId) -> Snapshot {
        let (message, events) = self.flight_events(attached);
        let mut asks: Vec<AskSeed> = self
            .asks
            .values()
            .filter(|ask| self.tree.root_of(ask.session) == attached)
            .map(|ask| AskSeed {
                ask: ask.clone(),
                top: self.tree.get(ask.session).and_then(|node| {
                    let top = top_agent(&self.tree, ask.session)?;
                    Some((top.tool_call_id.clone(), node.agent.clone()))
                }),
            })
            .collect();
        asks.sort_by_key(|seed| seed.ask.request_id.0);
        let subagents = self
            .tree
            .under(attached)
            .into_iter()
            .map(|(_, node)| {
                let paused = self.paused.get(&node.session).cloned();
                let state = if paused.is_some() {
                    SubagentState::Paused
                } else if self.running.contains(&node.session) {
                    SubagentState::Running
                } else {
                    match node.state {
                        AgentState::Done => SubagentState::Completed,
                        AgentState::Failed => SubagentState::Failed,
                        AgentState::Cancelled => SubagentState::Cancelled,
                        AgentState::Queued => SubagentState::Queued,
                        AgentState::Running => SubagentState::Running,
                    }
                };
                SubagentSeed {
                    session: node.session,
                    parent: node.parent,
                    agent: node.agent.clone(),
                    description: node.description.clone(),
                    tool_call_id: node.tool_call_id.to_string(),
                    state,
                    reason: paused.or_else(|| {
                        node.error
                            .clone()
                            .filter(|_| state == SubagentState::Failed)
                    }),
                    swarm: node.swarm.clone(),
                    usage: super::bridge::agent_usage(node),
                    model: super::bridge::agent_model(node),
                    thinking: super::bridge::agent_thinking(node),
                    background: node.background,
                    flight: self.flight_events(node.session).1,
                }
            })
            .collect();
        Snapshot {
            title: self.titles.get(&attached).cloned(),
            flight: events,
            flight_message: message,
            asks,
            subagents,
            spawns: self.spawns.get(&attached).cloned().unwrap_or_default(),
            shells: self.shells.get(&attached).cloned().unwrap_or_default(),
            usage: self.usage.get(&attached).copied(),
            agents_usage: self.tree.usage_under(attached),
        }
    }

    /// Records that `connection` holds `id`. A connection that already
    /// holds it stays one attachment, so a repeated attach cannot
    /// overcount. A fresh open follows a close of the same session
    /// file, so stale state goes first.
    pub(super) fn attach(&mut self, id: SessionId, fresh: bool, connection: u64) {
        if fresh {
            self.flight.remove(&id);
            self.titles.remove(&id);
            self.usage.remove(&id);
            self.unsaved.remove(&id);
            self.owners.remove(&id);
            self.sent.remove(&id);
            self.working.remove(&id);
            self.runs.remove(&id);
            self.shells.remove(&id);
            let roots: Vec<SessionId> = self
                .tree
                .under(id)
                .into_iter()
                .filter_map(|(depth, node)| (depth == 1).then_some(node.session))
                .collect();
            for root in roots {
                self.tree.remove_subtree(root);
            }
            self.spawns.remove(&id);
        }
        self.attached.entry(id).or_default().insert(connection);
        self.closing.remove(&id);
        self.orphaned.remove(&id);
    }

    /// Records that `connection` released `id`, closing the session
    /// when no connection holds it and the session is idle. A release
    /// by a connection that does not hold it changes nothing, so a
    /// repeated release cannot close a session another connection
    /// still owns.
    pub(super) fn release(&mut self, id: SessionId, connection: u64) {
        let Some(owners) = self.attached.get_mut(&id) else {
            return;
        };
        owners.remove(&connection);
        if owners.is_empty() {
            self.attached.remove(&id);
            self.maybe_close(id);
        }
    }

    /// Whether an announced child can still receive live steering.
    pub(super) fn steerable_subagent(&self, id: SessionId) -> bool {
        self.tree
            .get(id)
            .is_some_and(|node| matches!(node.state, AgentState::Queued | AgentState::Running))
            || self.paused.contains_key(&id)
    }

    /// The admission token for the child's current live announcement.
    pub(super) fn steering_lifetime(&self, id: SessionId) -> Option<Arc<AtomicBool>> {
        self.steerable_subagent(id)
            .then(|| self.steering_lifetimes.get(&id).cloned())
            .flatten()
    }

    /// Releases a refused admission without changing a newer announcement's owner.
    pub(super) fn release_child_prompt(
        &mut self,
        id: SessionId,
        connection: u64,
        expired: &Arc<AtomicBool>,
    ) {
        if self.owners.get(&id) == Some(&connection)
            && self
                .steering_lifetimes
                .get(&id)
                .is_some_and(|current| Arc::ptr_eq(current, expired))
        {
            self.owners.remove(&id);
        }
    }

    /// Ends the claim of `connection` on `id` after a prompt that started
    /// nothing. A run in flight keeps its owner.
    pub(super) fn release_idle_prompt(&mut self, id: SessionId, connection: u64) {
        if !self.run_in_flight(id) && self.owners.get(&id) == Some(&connection) {
            self.owners.remove(&id);
        }
    }

    /// Whether the file of the open session `id` misses messages.
    pub(super) fn is_unsaved(&self, id: SessionId) -> bool {
        self.unsaved.contains(&id)
    }

    /// Records `connection` as the owner of `id`'s running prompt, or
    /// returns false when another connection owns it or an ancestor.
    pub(super) fn claim_prompt(&mut self, id: SessionId, connection: u64) -> bool {
        let mut ancestor = id;
        loop {
            if self
                .owners
                .get(&ancestor)
                .is_some_and(|owner| *owner != connection)
            {
                return false;
            }
            let Some(node) = self.tree.get(ancestor) else {
                break;
            };
            ancestor = node.parent;
        }
        self.owners.insert(id, connection);
        true
    }

    /// Notes that `connection` sent the prompt `id` to `session`.
    pub(super) fn prompt_sent(&mut self, session: SessionId, id: MessageId, connection: u64) {
        let prompt = SentPrompt {
            connection,
            read: false,
        };
        self.sent.entry(session).or_default().insert(id, prompt);
    }

    /// Forgets the prompt `id`, which `session` did not take or gave back.
    pub(super) fn forget_prompt(&mut self, session: SessionId, id: MessageId) {
        if let Some(sent) = self.sent.get_mut(&session) {
            sent.remove(&id);
        }
    }

    /// The connection the prompt `id` of `session` belongs to, or `None`
    /// for a message no client sent.
    pub(super) fn sender_of(&self, session: SessionId, id: MessageId) -> Option<u64> {
        Some(self.sent.get(&session)?.get(&id)?.connection)
    }

    /// Whether the prompt `id` of `session` was read, or `None` for one
    /// that is not here. One that still waits belongs to `connection` from
    /// now on.
    pub(super) fn adopt_prompt(
        &mut self,
        session: SessionId,
        id: MessageId,
        connection: u64,
    ) -> Option<bool> {
        let prompt = self.sent.get_mut(&session)?.get_mut(&id)?;
        if !prompt.read {
            prompt.connection = connection;
        }
        Some(prompt.read)
    }

    /// Forgets every prompt `connection` owns, after it disconnected.
    pub(super) fn release_prompts_of(&mut self, connection: u64) {
        self.owners.retain(|_, owner| *owner != connection);
    }

    /// The connection a session's running prompt came from.
    pub(super) fn owner_of(&self, id: SessionId) -> Option<u64> {
        self.owners.get(&id).copied()
    }

    /// Whether `session` has a run in flight, whoever started it.
    pub(super) fn run_in_flight(&self, session: SessionId) -> bool {
        self.runs.contains_key(&session)
    }

    /// How long the run in flight of `session` has gone.
    fn run_gone(&self, session: SessionId) -> Option<Duration> {
        self.runs.get(&session).map(Instant::elapsed)
    }

    /// The tool calls `session` is executing, with how long each ran.
    fn running_calls(&self, session: SessionId) -> Vec<(ToolCallId, Duration)> {
        let calls = self.calls.get(&session).into_iter().flatten();
        calls
            .map(|(id, began)| (id.clone(), began.elapsed()))
            .collect()
    }

    /// Whether some connection holds the session `session` hangs under:
    /// the session itself, or the root of the agent tree it is part of.
    pub(super) fn held(&self, session: SessionId) -> bool {
        let root = self.tree.root_of(session);
        self.attached
            .get(&root)
            .is_some_and(|owners| !owners.is_empty())
    }

    /// Whether a close was sent for `id` and not refused, so a load
    /// reopens its file instead of attaching to a dropped session.
    pub(super) fn is_closing(&self, id: SessionId) -> bool {
        self.closing.contains(&id)
    }

    /// Clears the close-in-flight record of a session whose close the
    /// engine confirmed: nothing holds the session open any more, so
    /// its file may be deleted. A close a reopen superseded was
    /// already dropped by that reopen's attach.
    pub(super) fn closed(&mut self, id: SessionId) {
        self.closing.remove(&id);
    }

    /// Whether the live state tracks `session` itself, so a recorded
    /// file's stale state must not be announced over it.
    pub(super) fn tracks(&self, session: SessionId) -> bool {
        self.tree.get(session).is_some()
            || self.running.contains(&session)
            || self.paused.contains_key(&session)
            || self.spawns.contains_key(&session)
    }

    /// The open asks under `root`, with the session that raised each
    /// and how to decline it.
    pub(super) fn asks_under(&self, root: SessionId) -> Vec<AskRef> {
        self.asks
            .values()
            .filter(|ask| self.tree.root_of(ask.session) == root)
            .map(|ask| AskRef {
                session: ask.session,
                request_id: ask.request_id,
                question: ask.tool == ASK_USER_QUESTION_TOOL,
            })
            .collect()
    }
}

impl CliAcpAgent {
    /// Attaches to the hosted session `id`: replays its file, then the
    /// run and turn in flight, the title, the live subagents and the open asks,
    /// all inside `hold_events` so no envelope slips between the file
    /// and the snapshot. `replay_file` is false for `session/resume`,
    /// which shows no history. Returns the session's config options.
    pub(super) fn attach_live(
        &self,
        id: SessionId,
        client_id: &str,
        path: &Path,
        settings: &Settings,
        replay_file: bool,
        ctx: Option<&PromptContext>,
    ) -> Result<Vec<SessionConfigOption>, RpcError> {
        self.host.engine.hold_events(|| {
            self.attach_inside(id, client_id, path, settings, replay_file, ctx)?;
            Ok(config_options(&self.host.models(), settings))
        })
    }

    fn attach_inside(
        &self,
        id: SessionId,
        client: &str,
        path: &Path,
        settings: &Settings,
        replay_file: bool,
        ctx: Option<&PromptContext>,
    ) -> Result<(), RpcError> {
        let kage_session::Outline { replay, timeline } = super::sessions::outline_native(path)?;
        let file_ids: HashSet<MessageId> = replay.history.iter().map(|m| m.id).collect();
        let snap = lock(&self.host.live).snapshot(id);
        if replay_file && let Some(ctx) = ctx {
            let window = self.history_window.load(Ordering::SeqCst);
            for update in super::sessions::recorded_updates(&timeline, window)? {
                let _ = ctx.update(update);
            }
            self.keep_timeline(timeline);
            self.announce_restored(path, id, &replay, ctx);
        }
        if let Some(ctx) = ctx
            && lock(&self.host.live).is_unsaved(id)
        {
            let _ = ctx.update(super::sessions::unsaved_notice());
        }
        self.announce_run(id, ctx);
        let flight = if snap
            .flight_message
            .is_some_and(|message| file_ids.contains(&message))
        {
            &[][..]
        } else {
            &snap.flight
        };
        let mut flights = vec![self.replay_flight(id, client, flight, ctx)];
        if let Some(ctx) = ctx {
            for (command, tail) in &snap.shells {
                let _ = ctx.update(SessionUpdate::Shell(ShellUpdate {
                    command: command.clone(),
                    finished: false,
                    tail: Some(tail.clone()),
                    output: None,
                    exit_code: None,
                }));
            }
        }
        lock(&self.shown).insert(id, Shown::fresh(settings.clone()));
        lock(&self.held).insert(id, HeldUpdates::default());
        {
            let mut live = lock(&self.host.live);
            lock(&self.ids).insert(client.to_owned(), id);
            live.attach(id, false, self.connection);
        }
        if let Some(ctx) = ctx {
            let file_title = replay_file.then(|| replay.title.clone()).flatten();
            if let Some(title) = snap.title.clone().or(file_title) {
                let _ = ctx.update(SessionUpdate::SessionInfoUpdate(SessionInfoUpdate {
                    title: Some(title),
                    updated_at: None,
                    history_cursor: None,
                    history_end: None,
                }));
            }
        }
        let subagents = self.subagents.load(Ordering::SeqCst);
        if let Some(ctx) = ctx
            && let Some(update) = snap
                .usage
                .map(|usage| attached_usage(usage, snap.agents_usage, subagents))
                .as_ref()
                .and_then(super::bridge::usage_update)
        {
            let _ = ctx.update(update);
        }
        let running = if subagents {
            self.announce_subagents(id, client, &snap.subagents)
        } else {
            HashSet::new()
        };
        for child in snap
            .subagents
            .iter()
            .filter(|child| running.contains(&child.session))
        {
            flights.push(self.replay_flight(
                child.session,
                &child.session.to_string(),
                &child.flight,
                ctx,
            ));
        }
        self.re_ask(client, &snap.asks, subagents);
        let in_state = |state: SubagentState| {
            snap.subagents
                .iter()
                .filter(|seed| seed.state == state)
                .map(|seed| seed.session)
                .collect()
        };
        let paused = in_state(SubagentState::Paused);
        let queued = in_state(SubagentState::Queued);
        lock(&self.seeds).push(Seed {
            spawns: snap.spawns,
            flights,
            running,
            paused,
            queued,
        });
        Ok(())
    }

    /// Tells an attaching client that session `id` has a run in flight,
    /// whichever client started it, and how long it has gone, so it knows
    /// the session is busy between the run's turns too.
    fn announce_run(&self, id: SessionId, ctx: Option<&PromptContext>) {
        let gone = lock(&self.host.live).run_gone(id);
        if let Some(ctx) = ctx
            && let Some(gone) = gone
        {
            let _ = ctx.update(SessionUpdate::Run(RunUpdate {
                phase: RunPhase::Start,
                stop_reason: None,
                error: None,
                turn: None,
                at: None,
                took_ms: Some(super::millis(gone)),
            }));
        }
    }

    /// Replays a live stream and the tool calls that run, and retains its
    /// tool and attempt ownership.
    fn replay_flight(
        &self,
        session: SessionId,
        client: &str,
        events: &[LoopEvent],
        ctx: Option<&PromptContext>,
    ) -> FlightSeed {
        let mut seed = FlightSeed {
            session,
            seen: HashMap::new(),
            names: HashMap::new(),
            attempt: None,
        };
        let Some(ctx) = ctx else {
            return seed;
        };
        let attempt_output = self.attempt_output.load(Ordering::SeqCst);
        for event in events {
            let update = match event {
                LoopEvent::MessageStart { id } => {
                    seed.attempt = Some(Attempt {
                        id: *id,
                        tools: HashSet::new(),
                    });
                    attempt_output.then(|| {
                        SessionUpdate::Message(MessageUpdate {
                            message_id: id.to_string(),
                            phase: MessagePhase::Start,
                        })
                    })
                }
                LoopEvent::MessageEnd { id, .. } => {
                    seed.attempt = None;
                    attempt_output.then(|| {
                        SessionUpdate::Message(MessageUpdate {
                            message_id: id.to_string(),
                            phase: MessagePhase::End,
                        })
                    })
                }
                _ => {
                    if let LoopEvent::ToolCallStart { id, name, .. } = event {
                        seed.names.insert(id.to_string(), name.clone());
                        if let Some(attempt) = &mut seed.attempt {
                            attempt.tools.insert(id.to_string());
                        }
                    }
                    to_update(&mut seed.seen, event)
                }
            };
            if let Some(update) = update {
                let _ = send_update(ctx.peer(), client, update);
            }
        }
        let calls = lock(&self.host.live).running_calls(session);
        for (id, ran) in calls {
            let started = to_update(&mut seed.seen, &LoopEvent::ToolExecutionStart { id });
            if let Some(update) = started {
                let update = super::sessions::timed(update, Some(super::millis(ran)));
                let _ = send_update(ctx.peer(), client, update);
            }
        }
        seed
    }

    /// Asks the client again what is open under the session it
    /// attached as `client`, routed as the live bridge routes them: a
    /// `subagents` client is asked on the agent's own session, any other
    /// on its own session as the agent call's card.
    fn re_ask(&self, client: &str, asks: &[AskSeed], subagents: bool) {
        let commander = self.host.engine.commander();
        for seed in asks {
            let ask = &seed.ask;
            let (mut tool_call, client_id) = match &seed.top {
                None => (
                    permission_call(ask.tool_call_id.as_ref(), &ask.tool, &ask.input, &ask.grant),
                    client.to_owned(),
                ),
                Some(_) if subagents => (
                    permission_call(ask.tool_call_id.as_ref(), &ask.tool, &ask.input, &ask.grant),
                    ask.session.to_string(),
                ),
                Some((call_id, agent)) => (
                    ToolCallUpdate {
                        tool_call_id: call_id.to_string(),
                        title: Some(format!("{agent}: {}", tool_title(&ask.tool))),
                        kind: Some(tool_kind(&ask.tool)),
                        raw_input: Some(ask.input.clone()),
                        meta: Some(approval_meta(&ask.tool, &ask.grant)),
                        ..ToolCallUpdate::default()
                    },
                    client.to_owned(),
                ),
            };
            show_change(&mut tool_call, ask.change.as_ref());
            let kind = ask_kind(&ask.tool, &ask.input, tool_call);
            spawn_ask(
                &self.peer,
                &commander,
                &self.asks,
                ask.session,
                client_id,
                ask.request_id,
                kind,
            );
        }
    }

    /// Announces `subagents` to the client on their parent's session,
    /// and returns the running ones the bridge streams from now on.
    fn announce_subagents(
        &self,
        id: SessionId,
        client: &str,
        subagents: &[SubagentSeed],
    ) -> HashSet<SessionId> {
        let mut running = HashSet::new();
        for seed in subagents {
            let parent = if seed.parent == id {
                client.to_owned()
            } else {
                seed.parent.to_string()
            };
            let _ = send_update(
                &self.peer,
                &parent,
                SessionUpdate::SubagentUpdate(SubagentUpdate {
                    subagent_session_id: seed.session.to_string(),
                    name: Some(seed.agent.clone()),
                    task: Some(seed.description.clone()),
                    capabilities: Some(SubagentSessionCapabilities {
                        cancel: seed.live(),
                    }),
                    state: Some(seed.state),
                    swarm: seed.swarm.as_ref().map(|member| SubagentSwarm {
                        id: member
                            .batch
                            .as_ref()
                            .map_or_else(|| seed.tool_call_id.clone(), ToString::to_string),
                        item: member.item.clone(),
                        index: member.index,
                        total: member.total,
                    }),
                    reason: seed.reason.clone(),
                    tool_call_id: Some(seed.tool_call_id.clone()),
                    usage: seed.usage.clone(),
                    model: seed.model.clone(),
                    thinking: seed.thinking.clone(),
                    background: seed.background,
                }),
            );
            if seed.live() {
                running.insert(seed.session);
                lock(&self.ids)
                    .subagents
                    .insert(seed.session.to_string(), seed.session);
            }
        }
        running
    }
}

/// The usage an attaching client hears for a session with `usage` of
/// its own and `agents` spent under it. A client that tracks subagents
/// hears of their spend with each of them, while one that does not gets
/// it folded in, as the bridge reports it during a turn.
fn attached_usage(mut usage: Usage, agents: Usage, tracks_subagents: bool) -> Usage {
    if !tracks_subagents {
        usage.cost += agents.cost;
        usage.cost_status = usage.cost_status.merge(agents.cost_status);
    }
    usage
}

#[cfg(test)]
mod tests {
    use super::*;
    use kage_core::{Content, Message, Role};
    use kage_provider::ProviderRegistry;

    #[test]
    fn resolving_an_agents_ask_runs_the_root_close_check() {
        let engine = crate::engine::Engine::start(Arc::new(ProviderRegistry::new()));
        let root = SessionId::new();
        let child = SessionId::new();
        let mut live = Live::new(engine.commander());
        let asked = Message::new(
            Role::Assistant,
            vec![Content::ToolCall {
                id: ToolCallId("call_child".into()),
                name: "agent".into(),
                input: serde_json::json!({ "agent": "general", "description": "work" }),
            }],
            None,
        );
        let answered = Message::new(
            Role::ToolResult,
            vec![Content::ToolResultBlock {
                call_id: ToolCallId("call_child".into()),
                output: format!(
                    "<agent name=\"general\" session=\"{child}\" state=\"completed\">\nwork\n</agent>"
                ),
                is_error: false,
            }],
            None,
        );
        live.tree.restore(root, [&asked, &answered]);
        let request = RequestId(7);
        live.asks.insert(
            request,
            OpenAsk {
                session: child,
                request_id: request,
                tool_call_id: Some(ToolCallId("call_tool".into())),
                tool: "shell".into(),
                input: serde_json::json!({}),
                grant: PermissionGrant::Tool,
                change: None,
            },
        );
        live.observe(&Envelope {
            session: child,
            seq: 1,
            event: Event::Host(HostEvent::PermissionResolved {
                request_id: request,
            }),
        });
        assert!(
            live.closing.contains(&root),
            "the answered agent ask triggers the root's close check"
        );
        engine.shutdown();
    }
}
