//! Client-side projection of agent sessions.
//!
//! Every agent is a session started by another session's `agent` call and
//! announced with [`HostEvent::AgentSpawned`]. An [`AgentTree`] folds the
//! envelopes a client receives into one [`AgentNode`] per agent, so the
//! client can route agent events and show what each agent is doing. It
//! holds [`Instant`]s, so it lives in memory only and is never serialized.

use std::collections::{HashMap, HashSet};
use std::time::{Duration, Instant};

use super::{Envelope, Event, HostEvent, RunOutcome, SessionId, SwarmMember, Usage};
use crate::agent_report::{AgentReport, ReportState};
use crate::{Content, LoopEvent, Message, ThinkingLevel, ToolCallId};

/// What a client knows about agent sessions, built from envelopes.
#[derive(Debug, Default)]
pub struct AgentTree {
    nodes: Vec<AgentNode>,
    index: HashMap<SessionId, usize>,
}

/// One agent session as seen through its envelopes.
#[derive(Clone, Debug)]
pub struct AgentNode {
    /// The agent's own session.
    pub session: SessionId,
    /// Session whose `agent` call started this agent.
    pub parent: SessionId,
    /// The parent's `agent` call that started this agent.
    pub tool_call_id: ToolCallId,
    /// Name of the agent definition.
    pub agent: String,
    /// Short task description the model wrote for the user.
    pub description: String,
    /// Swarm batch membership, when a `swarm` call started this
    /// agent. `None` for a plain `agent` call.
    pub swarm: Option<SwarmMember>,
    /// Where the agent is.
    pub state: AgentState,
    /// Provider-qualified model from the latest state snapshot.
    pub model: String,
    /// Latest usage totals.
    pub usage: Usage,
    /// Tool calls started across every run.
    pub tool_calls: u32,
    /// Name and input of the latest tool call.
    pub last_tool: Option<(String, serde_json::Value)>,
    /// Open permission requests.
    pub waiting: u32,
    /// When the run in flight started. `None` between runs.
    pub started: Option<Instant>,
    /// Time spent in finished runs, summed across runs. `None` until
    /// the first run ends.
    pub took: Option<Duration>,
    /// Rebuilt from a stored conversation by [`AgentTree::restore`]. No
    /// engine runs it, so it cannot be messaged.
    pub restored: bool,
    /// It runs in the background: its parent's call returned at once
    /// and its result arrives as a message.
    pub background: bool,
    /// Why its last run failed, while it reads as failed.
    pub error: Option<String>,
    /// The thinking level its runs send, once known. `None` while
    /// unknown or when its model has no thinking setting.
    pub thinking: Option<ThinkingLevel>,
}

impl AgentNode {
    /// How long the agent has run: its finished runs plus the run in
    /// flight. `None` before its first run starts.
    #[must_use]
    pub fn elapsed(&self) -> Option<Duration> {
        let current = self.started.map(|started| started.elapsed());
        match (self.took, current) {
            (None, None) => None,
            (took, current) => Some(took.unwrap_or_default() + current.unwrap_or_default()),
        }
    }

    fn end_run(&mut self, outcome: &RunOutcome) {
        (self.state, self.error) = match outcome {
            RunOutcome::Completed => (AgentState::Done, None),
            RunOutcome::Cancelled => (AgentState::Cancelled, None),
            RunOutcome::Failed { error } => (AgentState::Failed, Some(error.to_string())),
        };
        if let Some(started) = self.started.take() {
            self.took = Some(self.took.unwrap_or_default() + started.elapsed());
        }
        self.waiting = 0;
    }
}

/// Where an agent is. `Running` with `waiting > 0` reads as waiting.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum AgentState {
    /// Announced, but no run has started yet.
    Queued,
    /// A run is in flight.
    Running,
    /// The last run completed.
    Done,
    /// The last run stopped on an error.
    Failed,
    /// The last run was cancelled.
    Cancelled,
}

impl AgentTree {
    /// Fold one envelope in. Returns whether it belongs to a known agent.
    /// An agent the engine announces anew runs again under the new call,
    /// whether it was rebuilt from a stored conversation or its last run
    /// ended.
    pub fn apply(&mut self, envelope: &Envelope) -> bool {
        let session = envelope.session;
        if let Event::Host(HostEvent::AgentSpawned {
            parent,
            tool_call_id,
            agent,
            description,
            swarm,
            background,
        }) = &envelope.event
        {
            if let Some(&i) = self.index.get(&session)
                && (self.nodes[i].restored
                    || matches!(
                        self.nodes[i].state,
                        AgentState::Done | AgentState::Failed | AgentState::Cancelled
                    ))
            {
                let node = &mut self.nodes[i];
                node.restored = false;
                node.state = AgentState::Queued;
                node.error = None;
                node.background = *background;
                node.tool_call_id.clone_from(tool_call_id);
                node.description.clone_from(description);
                node.swarm.clone_from(swarm);
                return true;
            }
            return self.insert(AgentNode {
                session,
                parent: *parent,
                tool_call_id: tool_call_id.clone(),
                agent: agent.clone(),
                description: description.clone(),
                swarm: swarm.clone(),
                state: AgentState::Queued,
                model: String::new(),
                usage: Usage::default(),
                tool_calls: 0,
                last_tool: None,
                waiting: 0,
                started: None,
                took: None,
                restored: false,
                background: *background,
                error: None,
                thinking: None,
            });
        }
        let Some(&i) = self.index.get(&session) else {
            return false;
        };
        let node = &mut self.nodes[i];
        match &envelope.event {
            Event::Host(HostEvent::RunStarted) => {
                node.state = AgentState::Running;
                node.started = Some(Instant::now());
                node.error = None;
            }
            Event::Host(HostEvent::RunEnded { outcome, .. }) => node.end_run(outcome),
            Event::Host(HostEvent::StateChanged { state }) => {
                node.model.clone_from(&state.model);
                node.thinking = state.thinking_effective;
            }
            Event::Host(HostEvent::UsageUpdated { usage }) => node.usage = *usage,
            Event::Host(HostEvent::RunTime { ms }) => {
                node.took = Some(Duration::from_millis(*ms));
                if node.started.is_some() {
                    node.started = Some(Instant::now());
                }
            }
            Event::Host(HostEvent::PermissionRequested { .. }) => node.waiting += 1,
            Event::Host(HostEvent::PermissionResolved { .. }) => {
                node.waiting = node.waiting.saturating_sub(1);
            }
            Event::Loop(LoopEvent::ToolCallStart {
                name,
                input_partial,
                ..
            }) => {
                node.tool_calls += 1;
                node.last_tool = Some((name.clone(), input_partial.clone()));
            }
            Event::Loop(LoopEvent::ToolCallArgsDelta {
                name,
                input_partial,
                ..
            }) => {
                node.last_tool = Some((name.clone(), input_partial.clone()));
            }
            _ => {}
        }
        true
    }

    /// Add the agents that `parent`'s stored conversation started, as
    /// finished nodes. Each comes from an `agent` call whose result
    /// carries the `<agent name=.. session=.. state=..>` wrapper, or
    /// from a `swarm` call whose aggregate wraps one child per
    /// `<swarm>` element. Usage, tool counts and run time come from
    /// the wrapper's recorded stats; without a recorded time, an
    /// `agent` call falls back to the gap between the call and its
    /// result. An agent run again under a later call takes that call's
    /// result, which holds its totals so far. Sessions known live are
    /// skipped.
    pub fn restore<'a>(
        &mut self,
        parent: SessionId,
        messages: impl IntoIterator<Item = &'a Message>,
    ) {
        // Recorded calls: the task text, the call time and whether the
        // call was a `swarm` batch.
        let mut calls = HashMap::new();
        for message in messages {
            for block in &message.content {
                match block {
                    Content::ToolCall { id, name, input } if name == "agent" || name == "swarm" => {
                        let description = input.get("description").and_then(|d| d.as_str());
                        calls.insert(
                            id.clone(),
                            (
                                description.unwrap_or("").to_owned(),
                                message.ts,
                                name == "swarm",
                            ),
                        );
                    }
                    Content::ToolResultBlock {
                        call_id, output, ..
                    } => {
                        let Some((description, called, swarm)) = calls.remove(call_id) else {
                            continue;
                        };
                        let wrapped = wrapped_agents(output);
                        let total = wrapped.len();
                        let failures: HashMap<SessionId, String> = AgentReport::all_in(output)
                            .into_iter()
                            .filter(|report| report.state == ReportState::Failed)
                            .map(|report| (report.session, report.body.trim().to_owned()))
                            .collect();
                        for (index, (agent, item)) in wrapped.into_iter().enumerate() {
                            let index = u32::try_from(index).unwrap_or(u32::MAX);
                            // A recorded run time is the truth; the gap
                            // between call and result is the fallback
                            // for older transcripts, and a batch child
                            // of one has no own time at all.
                            let took = match agent.run_ms {
                                Some(ms) => Some(Duration::from_millis(ms)),
                                None if !swarm => (message.ts - called).to_std().ok(),
                                None => None,
                            };
                            self.restore_node(AgentNode {
                                session: agent.session,
                                parent,
                                tool_call_id: call_id.clone(),
                                agent: agent.agent,
                                description: description.clone(),
                                swarm: swarm.then_some(SwarmMember {
                                    batch: None,
                                    item,
                                    index,
                                    total: u32::try_from(total).unwrap_or(u32::MAX),
                                }),
                                state: agent.state,
                                model: agent.model,
                                usage: agent.usage,
                                tool_calls: agent.tool_calls,
                                last_tool: None,
                                waiting: 0,
                                started: None,
                                took,
                                restored: true,
                                background: agent.background,
                                error: failures.get(&agent.session).cloned(),
                                thinking: agent.thinking,
                            });
                        }
                    }
                    // A background agent's report arrives as a message
                    // after its `started` result and settles its node.
                    Content::Text { text } if message.role == crate::Role::User => {
                        for report in AgentReport::all_in(text) {
                            self.settle_restored(&report);
                        }
                    }
                    _ => {}
                }
            }
        }
    }

    /// Adds a restored `node`, or replaces an earlier restored result of
    /// the same agent with it.
    fn restore_node(&mut self, node: AgentNode) {
        match self.index.get(&node.session) {
            Some(&i) if self.nodes[i].restored && self.nodes[i].parent == node.parent => {
                self.nodes[i] = node;
            }
            Some(_) => {}
            None => {
                self.insert(node);
            }
        }
    }

    /// Applies a background agent's delivered report to its restored
    /// node.
    fn settle_restored(&mut self, report: &AgentReport) {
        let Some(&i) = self.index.get(&report.session) else {
            return;
        };
        let node = &mut self.nodes[i];
        node.state = match report.state {
            ReportState::Completed => AgentState::Done,
            ReportState::Failed => AgentState::Failed,
            ReportState::Cancelled | ReportState::Started => AgentState::Cancelled,
        };
        node.error = (report.state == ReportState::Failed).then(|| report.body.trim().to_owned());
        if let Some(stats) = &report.stats {
            node.usage = stats.usage;
            node.tool_calls = stats.tool_calls;
            if !stats.model.is_empty() {
                node.model.clone_from(&stats.model);
            }
            if stats.thinking.is_some() {
                node.thinking = stats.thinking;
            }
            node.took = stats.run_ms.map(Duration::from_millis);
        }
    }

    /// The agent running as `session`, if it is one.
    #[must_use]
    pub fn get(&self, session: SessionId) -> Option<&AgentNode> {
        self.index.get(&session).map(|&i| &self.nodes[i])
    }

    /// The nearest ancestor that is not an agent. `session` itself when it
    /// is not an agent.
    #[must_use]
    pub fn root_of(&self, mut session: SessionId) -> SessionId {
        while let Some(node) = self.get(session) {
            session = node.parent;
        }
        session
    }

    /// What every agent under `root` has spent, at every depth.
    #[must_use]
    pub fn usage_under(&self, root: SessionId) -> Usage {
        let mut sum = Usage::default();
        for (_, node) in self.under(root) {
            sum.total.input += node.usage.total.input;
            sum.total.output += node.usage.total.output;
            sum.total.cache_read += node.usage.total.cache_read;
            sum.total.cache_write += node.usage.total.cache_write;
            sum.cost += node.usage.cost;
            sum.cost_status = sum.cost_status.merge(node.usage.cost_status);
        }
        sum
    }

    /// Agents under `root`, depth first in spawn order. Depth 1 is a
    /// direct child of `root`.
    #[must_use]
    pub fn under(&self, root: SessionId) -> Vec<(usize, &AgentNode)> {
        let mut out = Vec::new();
        self.push_children(root, 1, &mut out);
        out
    }

    /// Forget every agent.
    pub fn clear(&mut self) {
        self.nodes.clear();
        self.index.clear();
    }

    /// Forget `root` and every agent under it. A root that is not an
    /// agent removes nothing, so pruning an already-gone subtree is a
    /// no-op.
    pub fn remove_subtree(&mut self, root: SessionId) {
        if !self.index.contains_key(&root) {
            return;
        }
        let mut doomed: HashSet<SessionId> = HashSet::from([root]);
        let mut stack = vec![root];
        while let Some(session) = stack.pop() {
            for node in &self.nodes {
                if node.parent == session && doomed.insert(node.session) {
                    stack.push(node.session);
                }
            }
        }
        self.nodes.retain(|node| !doomed.contains(&node.session));
        self.index = self
            .nodes
            .iter()
            .enumerate()
            .map(|(i, node)| (node.session, i))
            .collect();
    }

    /// Add `node` unless its session is known or its parent sits in
    /// its own ancestry, which would close a cycle. Returns whether the
    /// session is known afterwards.
    fn insert(&mut self, node: AgentNode) -> bool {
        let session = node.session;
        if !self.index.contains_key(&session) && self.root_of(node.parent) != session {
            self.index.insert(session, self.nodes.len());
            self.nodes.push(node);
        }
        self.index.contains_key(&session)
    }

    fn push_children<'a>(
        &'a self,
        parent: SessionId,
        depth: usize,
        out: &mut Vec<(usize, &'a AgentNode)>,
    ) {
        for node in self.nodes.iter().filter(|node| node.parent == parent) {
            out.push((depth, node));
            self.push_children(node.session, depth + 1, out);
        }
    }
}

/// An attribute value as written before the swarm tool escaped it.
fn unescape(value: &str) -> String {
    value
        .replace("&#10;", "\n")
        .replace("&quot;", "\"")
        .replace("&gt;", ">")
        .replace("&lt;", "<")
        .replace("&amp;", "&")
}

/// One `<agent ...>` header of a stored result: who ran, how it
/// ended, and the stats the engine recorded on the header.
struct RestoredAgent {
    agent: String,
    session: SessionId,
    state: AgentState,
    usage: Usage,
    tool_calls: u32,
    /// The model it ran, when the header carries it.
    model: String,
    /// The thinking level its runs sent, when the header carries it.
    thinking: Option<ThinkingLevel>,
    /// Recorded run time in milliseconds, when the header carries it.
    run_ms: Option<u64>,
    /// It was started in the background; its report comes later.
    background: bool,
}

/// The `<agent ...>` header of a stored result, parsed. The stats
/// attrs are written by the engine and may be missing on older
/// transcripts; they default to zero. A background agent's `started`
/// header reads as cancelled until a later report says otherwise.
fn agent_header(line: &str) -> Option<RestoredAgent> {
    let report = AgentReport::header(line)?;
    let stats = report.stats.unwrap_or_default();
    Some(RestoredAgent {
        agent: report.name,
        session: report.session,
        state: match report.state {
            ReportState::Completed => AgentState::Done,
            ReportState::Failed => AgentState::Failed,
            ReportState::Cancelled | ReportState::Started => AgentState::Cancelled,
        },
        tool_calls: stats.tool_calls,
        model: stats.model,
        thinking: stats.thinking,
        usage: stats.usage,
        run_ms: stats.run_ms,
        background: report.state == ReportState::Started,
    })
}

/// The agents a stored result wraps, with each one's batch item: one
/// for an `agent` call's wrapper, one per `<swarm>` element of a
/// `swarm` call's aggregate. Bodies may be truncated or missing; the
/// headers survive.
fn wrapped_agents(output: &str) -> Vec<(RestoredAgent, String)> {
    use crate::agent_report::attr_value;
    let mut found = Vec::new();
    let mut rest = output;
    while let Some(at) = rest.find("<swarm ") {
        rest = &rest[at..];
        let Some((attrs, after)) = rest.split_once(">\n") else {
            break;
        };
        let item = unescape(attr_value(attrs, "item").unwrap_or_default());
        let Some((line, remainder)) = after.split_once('\n') else {
            break;
        };
        if let Some(agent) = agent_header(line) {
            found.push((agent, item));
        }
        rest = remainder;
    }
    if found.is_empty()
        && let Some(agent) = agent_header(output)
    {
        found.push((agent, String::new()));
    }
    found
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::LoopError;
    use crate::protocol::{PermissionGrant, RequestId, SessionState};

    fn envelope(session: SessionId, event: impl Into<Event>) -> Envelope {
        Envelope {
            session,
            seq: 1,
            event: event.into(),
        }
    }

    fn spawn(tree: &mut AgentTree, parent: SessionId, agent: &str) -> SessionId {
        let session = SessionId::new();
        let spawned = HostEvent::AgentSpawned {
            parent,
            tool_call_id: ToolCallId(format!("call_{agent}")),
            agent: agent.into(),
            description: format!("{agent} task"),
            swarm: None,
            background: false,
        };
        assert!(tree.apply(&envelope(session, spawned)));
        session
    }

    fn end(tree: &mut AgentTree, session: SessionId, outcome: RunOutcome) -> AgentState {
        tree.apply(&envelope(session, HostEvent::RunStarted));
        tree.apply(&envelope(
            session,
            HostEvent::RunEnded {
                outcome,
                turn: None,
            },
        ));
        tree.get(session).unwrap().state
    }

    #[test]
    fn streamed_tool_arguments_refresh_the_agent_without_counting_another_call() {
        let mut tree = AgentTree::default();
        let child = spawn(&mut tree, SessionId::new(), "explore");
        let id = ToolCallId("call_1".into());
        tree.apply(&envelope(
            child,
            LoopEvent::ToolCallStart {
                id: id.clone(),
                name: "read".into(),
                input_partial: serde_json::json!({}),
            },
        ));
        tree.apply(&envelope(
            child,
            LoopEvent::ToolCallArgsDelta {
                id,
                name: "read".into(),
                input_partial: serde_json::json!({"path": "src/lib.rs"}),
            },
        ));
        let node = tree.get(child).unwrap();
        assert_eq!(node.tool_calls, 1);
        assert_eq!(node.last_tool.as_ref().unwrap().1["path"], "src/lib.rs");
    }

    #[test]
    fn a_reported_run_time_replaces_the_clients_own_count() {
        let mut tree = AgentTree::default();
        let root = SessionId::new();
        let child = spawn(&mut tree, root, "explore");
        tree.apply(&envelope(child, HostEvent::RunStarted));
        tree.apply(&envelope(child, HostEvent::RunTime { ms: 60_000 }));
        let running = tree.get(child).unwrap().elapsed().unwrap();
        assert!(running >= Duration::from_secs(60), "{running:?}");
        assert!(running < Duration::from_secs(61), "{running:?}");

        let finished = spawn(&mut tree, root, "general");
        tree.apply(&envelope(finished, HostEvent::RunTime { ms: 4_200 }));
        tree.apply(&envelope(
            finished,
            HostEvent::RunEnded {
                outcome: RunOutcome::Completed,
                turn: None,
            },
        ));
        assert_eq!(
            tree.get(finished).unwrap().elapsed(),
            Some(Duration::from_millis(4_200))
        );
    }

    #[test]
    fn an_agent_moves_from_queued_through_waiting_to_done() {
        let mut tree = AgentTree::default();
        let root = SessionId::new();
        let child = spawn(&mut tree, root, "explore");
        let node = tree.get(child).unwrap();
        assert_eq!(node.state, AgentState::Queued);
        assert_eq!(node.parent, root);
        assert_eq!(node.tool_call_id, ToolCallId("call_explore".into()));
        assert_eq!(node.description, "explore task");
        assert!(node.started.is_none());

        assert!(tree.apply(&envelope(child, HostEvent::RunStarted)));
        let state = SessionState {
            model: "mock:m".into(),
            permission_mode: None,
            working: true,
            ..SessionState::default()
        };
        assert!(tree.apply(&envelope(child, HostEvent::StateChanged { state })));
        let usage = Usage {
            context_used: 42,
            ..Usage::default()
        };
        assert!(tree.apply(&envelope(child, HostEvent::UsageUpdated { usage })));
        let node = tree.get(child).unwrap();
        assert_eq!(node.state, AgentState::Running);
        assert!(node.started.is_some());
        assert_eq!(node.model, "mock:m");
        assert_eq!(node.usage.context_used, 42);

        let call = LoopEvent::ToolCallStart {
            id: ToolCallId("call_1".into()),
            name: "read".into(),
            input_partial: serde_json::json!({ "path": "src/lib.rs" }),
        };
        assert!(tree.apply(&envelope(child, call)));
        let ask = HostEvent::PermissionRequested {
            request_id: RequestId(1),
            tool_call_id: Some(ToolCallId("call_1".into())),
            tool: "read".into(),
            subject: "src/lib.rs".into(),
            input: serde_json::json!({ "path": "src/lib.rs" }),
            grant: PermissionGrant::Tool,
            change: None,
        };
        assert!(tree.apply(&envelope(child, ask)));
        let node = tree.get(child).unwrap();
        assert_eq!(node.tool_calls, 1);
        let (name, input) = node.last_tool.as_ref().unwrap();
        assert_eq!(name, "read");
        assert_eq!(input["path"], "src/lib.rs");
        assert_eq!(node.waiting, 1);
        assert_eq!(node.state, AgentState::Running);

        let resolved = HostEvent::PermissionResolved {
            request_id: RequestId(1),
        };
        assert!(tree.apply(&envelope(child, resolved)));
        assert_eq!(tree.get(child).unwrap().waiting, 0);

        let ended = HostEvent::RunEnded {
            outcome: RunOutcome::Completed,
            turn: None,
        };
        assert!(tree.apply(&envelope(child, ended)));
        let node = tree.get(child).unwrap();
        assert_eq!(node.state, AgentState::Done);
        assert!(node.took.is_some());
    }

    #[test]
    fn run_outcomes_map_to_end_states() {
        let mut tree = AgentTree::default();
        let child = spawn(&mut tree, SessionId::new(), "general");
        assert_eq!(
            end(&mut tree, child, RunOutcome::Cancelled),
            AgentState::Cancelled
        );
        let failed = RunOutcome::Failed {
            error: LoopError::ContextOverflow,
        };
        assert_eq!(end(&mut tree, child, failed), AgentState::Failed);
        assert_eq!(
            end(&mut tree, child, RunOutcome::Completed),
            AgentState::Done
        );
    }

    #[test]
    fn root_of_walks_up_to_the_first_session_that_is_not_an_agent() {
        let mut tree = AgentTree::default();
        let root = SessionId::new();
        let child = spawn(&mut tree, root, "general");
        let grandchild = spawn(&mut tree, child, "explore");
        assert_eq!(tree.root_of(grandchild), root);
        assert_eq!(tree.root_of(child), root);
        assert_eq!(tree.root_of(root), root);
    }

    #[test]
    fn under_lists_depth_first_in_spawn_order() {
        let mut tree = AgentTree::default();
        let root = SessionId::new();
        let first = spawn(&mut tree, root, "general");
        let second = spawn(&mut tree, root, "explore");
        let nested = spawn(&mut tree, first, "test");
        spawn(&mut tree, SessionId::new(), "other");

        let rows: Vec<(usize, SessionId)> = tree
            .under(root)
            .into_iter()
            .map(|(depth, node)| (depth, node.session))
            .collect();
        assert_eq!(rows, vec![(1, first), (2, nested), (1, second)]);
        assert_eq!(tree.under(first).len(), 1);
    }

    #[test]
    fn envelopes_from_unknown_sessions_are_not_agents() {
        let mut tree = AgentTree::default();
        spawn(&mut tree, SessionId::new(), "explore");
        assert!(!tree.apply(&envelope(SessionId::new(), HostEvent::RunStarted)));
    }

    #[test]
    fn a_spawn_that_would_close_a_cycle_is_ignored() {
        let mut tree = AgentTree::default();
        let root = SessionId::new();
        let child = spawn(&mut tree, root, "general");
        let spawned = HostEvent::AgentSpawned {
            parent: child,
            tool_call_id: ToolCallId("call_x".into()),
            agent: "explore".into(),
            description: "loop".into(),
            swarm: None,
            background: false,
        };
        assert!(!tree.apply(&envelope(root, spawned)));
        assert_eq!(tree.root_of(child), root);
    }

    #[test]
    fn time_adds_up_across_runs_and_starts_with_the_first_run() {
        let mut tree = AgentTree::default();
        let child = spawn(&mut tree, SessionId::new(), "explore");
        assert_eq!(tree.get(child).unwrap().elapsed(), None);
        let ended = |tree: &mut AgentTree| {
            let outcome = RunOutcome::Completed;
            tree.apply(&envelope(
                child,
                HostEvent::RunEnded {
                    outcome,
                    turn: None,
                },
            ));
        };
        ended(&mut tree);
        assert_eq!(tree.get(child).unwrap().elapsed(), None, "never started");

        tree.apply(&envelope(child, HostEvent::RunStarted));
        tree.nodes[0].started = Instant::now().checked_sub(Duration::from_secs(8));
        ended(&mut tree);
        let first = tree.get(child).unwrap().took.unwrap();
        assert!(first >= Duration::from_secs(8));

        tree.apply(&envelope(child, HostEvent::RunStarted));
        tree.nodes[0].started = Instant::now().checked_sub(Duration::from_secs(2));
        assert!(tree.get(child).unwrap().elapsed().unwrap() >= first + Duration::from_secs(2));
        ended(&mut tree);
        let node = tree.get(child).unwrap();
        assert!(node.took.unwrap() >= first + Duration::from_secs(2));
        assert!(node.started.is_none());
        assert_eq!(node.elapsed(), node.took);
    }

    #[test]
    fn restore_reads_the_agents_of_a_stored_conversation() {
        let parent = SessionId::new();
        let done = SessionId::new();
        let stopped = SessionId::new();
        let call = |id: &str, description: &str| Content::ToolCall {
            id: ToolCallId(id.into()),
            name: "agent".into(),
            input: serde_json::json!({ "agent": "explore", "description": description }),
        };
        let result = |id: &str, output: String| Content::ToolResultBlock {
            call_id: ToolCallId(id.into()),
            output,
            is_error: false,
        };
        let wrapped = |session: SessionId, state: &str| {
            format!(
                "<agent name=\"explore\" session=\"{session}\" state=\"{state}\">\nreply\n</agent>"
            )
        };
        let asked = Message::new(
            crate::Role::Assistant,
            vec![
                call("a1", "map src"),
                call("a2", "map docs"),
                call("a3", "x"),
            ],
            None,
        );
        let mut answered = Message::new(
            crate::Role::ToolResult,
            vec![
                result("a1", wrapped(done, "completed")),
                result("a2", wrapped(stopped, "cancelled")),
                result("a3", "unknown agent".into()),
            ],
            None,
        );
        answered.ts = asked.ts + chrono::Duration::milliseconds(8_800);

        let mut tree = AgentTree::default();
        tree.restore(parent, [&asked, &answered]);
        let rows: Vec<(SessionId, AgentState, &str)> = tree
            .under(parent)
            .into_iter()
            .map(|(_, node)| (node.session, node.state, node.description.as_str()))
            .collect();
        assert_eq!(
            rows,
            vec![
                (done, AgentState::Done, "map src"),
                (stopped, AgentState::Cancelled, "map docs"),
            ]
        );
        let node = tree.get(done).unwrap();
        assert!(node.restored);
        assert_eq!(node.agent, "explore");
        assert_eq!(node.tool_call_id, ToolCallId("a1".into()));
        assert_eq!(node.elapsed(), Some(Duration::from_millis(8_800)));
    }

    #[test]
    fn restore_reads_the_stats_recorded_on_a_wrapper() {
        let parent = SessionId::new();
        let child = SessionId::new();
        let asked = Message::new(
            crate::Role::Assistant,
            vec![Content::ToolCall {
                id: ToolCallId("a1".into()),
                name: "agent".into(),
                input: serde_json::json!({ "agent": "explore", "description": "map src" }),
            }],
            None,
        );
        let answered = Message::new(
            crate::Role::ToolResult,
            vec![Content::ToolResultBlock {
                call_id: ToolCallId("a1".into()),
                output: format!(
                    "<agent name=\"explore\" session=\"{child}\" state=\"completed\" \
                     model=\"anthropic:claude\" tools=\"9\" in=\"120000\" out=\"40000\" cache_read=\"80000\" \
                     cache_write=\"8000\" cost=\"1.25\" ctx=\"248000\" win=\"1000000\" \
                     run_ms=\"4200\">\nreply\n</agent>"
                ),
                is_error: false,
            }],
            None,
        );
        let mut tree = AgentTree::default();
        tree.restore(parent, [&asked, &answered]);
        let node = tree.get(child).unwrap();
        assert_eq!(node.tool_calls, 9);
        assert_eq!(node.model, "anthropic/claude");
        assert_eq!(node.usage.total.input, 120_000);
        assert_eq!(node.usage.total.output, 40_000);
        assert_eq!(node.usage.total.cache_read, 80_000);
        assert_eq!(node.usage.total.cache_write, 8_000);
        assert!((node.usage.cost - 1.25).abs() < 1e-9);
        assert_eq!(node.usage.context_used, 248_000);
        assert_eq!(node.usage.context_window, 1_000_000);
        assert_eq!(node.took, Some(Duration::from_millis(4_200)));
    }

    #[test]
    fn an_agent_run_again_restores_with_its_latest_result() {
        let parent = SessionId::new();
        let child = SessionId::new();
        let call = |id: &str| {
            Message::new(
                crate::Role::Assistant,
                vec![Content::ToolCall {
                    id: ToolCallId(id.into()),
                    name: "agent".into(),
                    input: serde_json::json!({ "agent": "explore", "description": id }),
                }],
                None,
            )
        };
        let result = |id: &str, state: &str, input: u64, run_ms: u64| {
            Message::new(
                crate::Role::ToolResult,
                vec![Content::ToolResultBlock {
                    call_id: ToolCallId(id.into()),
                    output: format!(
                        "<agent name=\"explore\" session=\"{child}\" state=\"{state}\" \
                         model=\"anthropic:claude\" thinking=\"low\" tools=\"1\" in=\"{input}\" \
                         out=\"1\" run_ms=\"{run_ms}\">\nreply\n</agent>"
                    ),
                    is_error: false,
                }],
                None,
            )
        };
        let mut tree = AgentTree::default();
        tree.restore(
            parent,
            [
                &call("first"),
                &result("first", "failed", 100, 1_000),
                &call("again"),
                &result("again", "completed", 300, 2_500),
            ],
        );
        let node = tree.get(child).unwrap();
        assert_eq!(node.state, AgentState::Done);
        assert_eq!(node.usage.total.input, 300);
        assert_eq!(node.took, Some(Duration::from_millis(2_500)));
        assert_eq!(node.description, "again");
        assert_eq!(node.thinking, Some(ThinkingLevel::Low));
        assert_eq!(node.error, None);
        assert_eq!(tree.under(parent).len(), 1);
        let mut failed = AgentTree::default();
        failed.restore(
            parent,
            [&call("first"), &result("first", "failed", 100, 1_000)],
        );
        assert_eq!(failed.get(child).unwrap().error.as_deref(), Some("reply"));
    }

    #[test]
    fn an_escaped_swarm_item_reads_back_as_written() {
        let session = SessionId::new();
        let aggregate = format!(
            "completed: 1, failed: 0, cancelled: 0\n<swarm description=\"d\" \
             item=\"a&gt;&#10;b &quot;c&quot; &amp;d\">\n<agent name=\"general\" \
             session=\"{session}\" state=\"completed\">\nok\n</agent>\n</swarm>"
        );
        let found = wrapped_agents(&aggregate);
        assert_eq!(found.len(), 1);
        assert_eq!(found[0].0.session, session);
        assert_eq!(found[0].1, "a>\nb \"c\" &d");
    }

    #[test]
    fn a_swarm_item_attribute_matches_whole_names_only() {
        let session = SessionId::new();
        for attrs in [
            "item=\"real\" xitem=\"decoy\"".to_string(),
            "xitem=\"decoy\" item=\"real\"".to_string(),
        ] {
            let aggregate = format!(
                "completed: 1, failed: 0, cancelled: 0\n<swarm description=\"d\" \
                 {attrs}>\n<agent name=\"general\" session=\"{session}\" \
                 state=\"completed\">\nok\n</agent>\n</swarm>"
            );
            let found = wrapped_agents(&aggregate);
            assert_eq!(found.len(), 1, "{attrs}");
            assert_eq!(found[0].1, "real", "{attrs}");
        }
    }

    #[test]
    fn restore_rebuilds_a_swarm_batch_from_its_aggregate() {
        let parent = SessionId::new();
        let first = SessionId::new();
        let second = SessionId::new();
        let asked = Message::new(
            crate::Role::Assistant,
            vec![Content::ToolCall {
                id: ToolCallId("s1".into()),
                name: "swarm".into(),
                input: serde_json::json!({
                    "description": "review crates",
                    "items": ["kage-core", "kage-tui"],
                }),
            }],
            None,
        );
        let aggregate = format!(
            "completed: 2, failed: 0, cancelled: 0\n<swarm description=\"review crates\" \
             item=\"kage-core\">\n<agent name=\"explore\" session=\"{first}\" state=\"completed\" \
             tools=\"3\" in=\"100\" out=\"10\" cache_read=\"0\" cache_write=\"0\" \
             cost=\"0.01\" ctx=\"110\" win=\"200000\" run_ms=\"15000\">\ndid core\n</agent>\
             \n</swarm>\n<swarm description=\"review crates\" \
             item=\"kage-tui\">\n<agent name=\"explore\" session=\"{second}\" \
             state=\"completed\" tools=\"4\" in=\"200\" out=\"20\" cache_read=\"0\" \
             cache_write=\"0\" cost=\"0.02\" ctx=\"220\" win=\"200000\" run_ms=\"9000\">\
             \ndid tui\n</agent>\n</swarm>"
        );
        let answered = Message::new(
            crate::Role::ToolResult,
            vec![Content::ToolResultBlock {
                call_id: ToolCallId("s1".into()),
                output: aggregate,
                is_error: false,
            }],
            None,
        );
        let mut tree = AgentTree::default();
        tree.restore(parent, [&asked, &answered]);
        let members: Vec<(SessionId, u32, u32, String)> = tree
            .under(parent)
            .into_iter()
            .map(|(_, node)| {
                let member = node.swarm.as_ref().unwrap();
                (
                    node.session,
                    member.index,
                    member.total,
                    member.item.clone(),
                )
            })
            .collect();
        assert_eq!(members.len(), 2);
        let core = &members[0];
        let tui = &members[1];
        assert_eq!((core.1, core.2), (0, 2));
        assert_eq!((tui.1, tui.2), (1, 2));
        assert_eq!(core.3, "kage-core");
        assert_eq!(tui.3, "kage-tui");
        let node = tree.get(first).unwrap();
        assert_eq!(node.tool_calls, 3);
        assert_eq!(node.usage.total.input, 100);
        assert!((node.usage.cost - 0.01).abs() < 1e-9);
        assert_eq!(node.usage.context_window, 200_000);
        assert_eq!(node.took, Some(Duration::from_secs(15)));
        let node = tree.get(second).unwrap();
        assert_eq!(node.took, Some(Duration::from_secs(9)));
    }

    fn started_and_report(child: SessionId, report: Option<&str>) -> Vec<Message> {
        let parent_call = Message::new(
            crate::Role::Assistant,
            vec![Content::ToolCall {
                id: ToolCallId("a1".into()),
                name: "agent".into(),
                input: serde_json::json!({ "agent": "general", "description": "run the tests" }),
            }],
            None,
        );
        let started = Message::new(
            crate::Role::ToolResult,
            vec![Content::ToolResultBlock {
                call_id: ToolCallId("a1".into()),
                output: format!(
                    "<agent name=\"general\" session=\"{child}\" state=\"started\">\nruns\n</agent>"
                ),
                is_error: false,
            }],
            None,
        );
        let mut messages = vec![parent_call, started];
        if let Some(state) = report {
            messages.push(Message::new(
                crate::Role::User,
                vec![Content::Text {
                    text: format!(
                        "<agent name=\"general\" session=\"{child}\" state=\"{state}\" model=\"m/x\" \
                         tools=\"4\" in=\"10\" out=\"5\" cache_read=\"0\" cache_write=\"0\" \
                         cost=\"0.5000\" ctx=\"15\" win=\"100\" run_ms=\"3000\">\n412 passed\n</agent>"
                    ),
                }],
                None,
            ));
        }
        messages
    }

    #[test]
    fn a_background_agent_restores_from_its_later_report() {
        let parent = SessionId::new();
        let child = SessionId::new();
        let mut tree = AgentTree::default();
        tree.restore(parent, &started_and_report(child, Some("completed")));
        let node = tree.get(child).unwrap();
        assert!(node.background);
        assert_eq!(node.state, AgentState::Done);
        assert_eq!(node.tool_calls, 4);
        assert_eq!(node.model, "m/x");
        assert_eq!(node.took, Some(Duration::from_secs(3)));

        let mut unfinished = AgentTree::default();
        unfinished.restore(parent, &started_and_report(child, None));
        assert_eq!(
            unfinished.get(child).unwrap().state,
            AgentState::Cancelled,
            "the process ended before the report"
        );
    }

    /// A finished agent the engine resumes runs again under the call
    /// that resumed it.
    #[test]
    fn a_finished_agent_runs_again_when_announced() {
        let parent = SessionId::new();
        let mut tree = AgentTree::default();
        let child = spawn(&mut tree, parent, "general");
        assert_eq!(
            end(&mut tree, child, RunOutcome::Completed),
            AgentState::Done
        );
        let spawned = HostEvent::AgentSpawned {
            parent,
            tool_call_id: ToolCallId("again".into()),
            agent: "general".into(),
            description: "resume".into(),
            swarm: None,
            background: false,
        };
        assert!(tree.apply(&envelope(child, spawned)));
        let node = tree.get(child).unwrap();
        assert_eq!(node.state, AgentState::Queued);
        assert_eq!(node.tool_call_id, ToolCallId("again".into()));
        assert_eq!(node.description, "resume");
    }

    #[test]
    fn a_restored_agent_runs_again_when_announced() {
        let parent = SessionId::new();
        let child = SessionId::new();
        let mut tree = AgentTree::default();
        tree.restore(parent, &started_and_report(child, Some("completed")));
        let spawned = HostEvent::AgentSpawned {
            parent,
            tool_call_id: ToolCallId("a2".into()),
            agent: "general".into(),
            description: "again".into(),
            swarm: None,
            background: true,
        };
        assert!(tree.apply(&envelope(child, spawned)));
        let node = tree.get(child).unwrap();
        assert!(!node.restored);
        assert_eq!(node.state, AgentState::Queued);
        assert_eq!(
            end(&mut tree, child, RunOutcome::Completed),
            AgentState::Done
        );
    }

    #[test]
    fn usage_under_sums_every_depth() {
        let mut tree = AgentTree::default();
        let root = SessionId::new();
        let child = spawn(&mut tree, root, "general");
        let grandchild = spawn(&mut tree, child, "explore");
        for (session, input, cost) in [(child, 100, 0.25), (grandchild, 50, 0.5)] {
            let usage = Usage {
                total: crate::TokenUsage {
                    input,
                    output: 10,
                    ..crate::TokenUsage::default()
                },
                cost,
                ..Usage::default()
            };
            tree.apply(&envelope(session, HostEvent::UsageUpdated { usage }));
        }
        let sum = tree.usage_under(root);
        assert_eq!(sum.total.input, 150);
        assert_eq!(sum.total.output, 20);
        assert!((sum.cost - 0.75).abs() < 1e-9);
        assert_eq!(tree.usage_under(grandchild).total.input, 0);
    }

    #[test]
    fn usage_under_keeps_the_worst_descendant_cost_status() {
        use crate::CostStatus;

        let statuses = [
            CostStatus::Recorded,
            CostStatus::Estimated,
            CostStatus::Incomplete,
        ];
        for (child_index, child_status) in statuses.into_iter().enumerate() {
            for (grandchild_index, grandchild_status) in statuses.into_iter().enumerate() {
                let mut tree = AgentTree::default();
                let root = SessionId::new();
                let child = spawn(&mut tree, root, "general");
                let grandchild = spawn(&mut tree, child, "explore");
                let unrelated = spawn(&mut tree, SessionId::new(), "other");
                for (session, cost_status) in [
                    (child, child_status),
                    (grandchild, grandchild_status),
                    (unrelated, CostStatus::Incomplete),
                ] {
                    let usage = Usage {
                        cost: 0.25,
                        cost_status,
                        ..Usage::default()
                    };
                    tree.apply(&envelope(session, HostEvent::UsageUpdated { usage }));
                }
                let sum = tree.usage_under(root);
                assert!((sum.cost - 0.5).abs() < 1e-12);
                assert_eq!(sum.cost_status, statuses[child_index.max(grandchild_index)]);
                assert_eq!(tree.usage_under(child).cost_status, grandchild_status);
                assert_eq!(tree.usage_under(grandchild), Usage::default());
            }
        }
    }

    #[test]
    fn clear_forgets_every_agent() {
        let mut tree = AgentTree::default();
        let root = SessionId::new();
        let child = spawn(&mut tree, root, "explore");
        tree.clear();
        assert!(tree.get(child).is_none());
        assert!(tree.under(root).is_empty());
        assert!(!tree.apply(&envelope(child, HostEvent::RunStarted)));
    }

    #[test]
    fn remove_subtree_forgets_a_branch_and_keeps_the_rest() {
        let mut tree = AgentTree::default();
        let root = SessionId::new();
        let first = spawn(&mut tree, root, "general");
        let second = spawn(&mut tree, root, "explore");
        let nested = spawn(&mut tree, first, "test");
        spawn(&mut tree, SessionId::new(), "other");

        tree.remove_subtree(first);
        assert!(tree.get(first).is_none());
        assert!(tree.get(nested).is_none());
        assert!(!tree.apply(&envelope(nested, HostEvent::RunStarted)));
        let rows: Vec<(usize, SessionId)> = tree
            .under(root)
            .into_iter()
            .map(|(depth, node)| (depth, node.session))
            .collect();
        assert_eq!(rows, [(1, second)]);
        // The kept branch still folds envelopes.
        assert!(tree.apply(&envelope(second, HostEvent::RunStarted)));
        assert_eq!(tree.get(second).unwrap().state, AgentState::Running);

        // A node without children removes just itself, and an unknown
        // root removes nothing.
        let lone = spawn(&mut tree, SessionId::new(), "lone");
        tree.remove_subtree(lone);
        assert!(tree.get(lone).is_none());
        tree.remove_subtree(lone);
        assert!(tree.get(second).is_some());
    }
}
