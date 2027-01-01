//! Engine events as ACP traffic.

use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Arc, Mutex, PoisonError, RwLock};

use kage_acp::acp::{
    ApprovalMeta, AvailableCommandsUpdate, BlobContent, CompactionPhase, CompactionUpdate,
    ConfigOptionUpdate, ContentBlock, Cost, CurrentModeUpdate, DiffContent, KageMeta,
    McpServersUpdate, McpStatusUpdate, MessageChunk, MessagePhase, MessageUpdate, NoticeTone,
    NoticeUpdate, Plan, PromptDelivery, PromptWithdrawn, ProviderRetryUpdate, QuestionChoice,
    QuestionPrompt, RunPhase, RunUpdate, SessionConfigSelectOption, SessionInfoUpdate,
    SessionUpdate, ShellUpdate, SubagentSessionCapabilities, SubagentState, SubagentSwarm,
    SubagentUpdate, SubagentUsage, SwarmMeta, ToolCall, ToolCallContent, ToolCallMeta,
    ToolCallStatus, ToolCallUpdate, ToolKind, TurnPhase, TurnReason, TurnUpdate, UsageMeta,
    UsageTokens, UsageUpdate,
};
use kage_acp::agent::{
    AgentPeer, PermissionDecision, PlanReviewDecision, QuestionsAnswer, request_plan_review,
    request_questions, send_update,
};
use kage_core::protocol::{
    ASK_USER_QUESTION_TOOL, AgentNode, AgentTree, Command, CommandKind, Delivery, EXIT_PLAN_TOOL,
    Envelope, Event, FileChange, HostEvent, McpServerInfo, McpServerStatus, NoticeLevel,
    PermissionDecision as Decision, PermissionGrant, Question, RequestId, RunOutcome, SessionState,
    TurnEnd, TurnField, Usage, with_canonical_tool_names,
};
use kage_core::sync::lock;
use kage_core::user_text::{self, Injected, UserText};
use kage_core::{
    CancelFlag, Content, LoopError, LoopEvent, Message, MessageId, Role, SessionId,
    StopReason as CoreStopReason, TokenUsage, ToolCallId, ToolOutput,
};

use super::content::source_block;
use super::live::{Live, Seed};
use super::mcp::prompt_commands;
use super::options::{Settings, config_options};
use super::sessions::turn_field_update;
use super::{Deferred, Held, Ids, PendingPrompt, PromptEnd, ShownBySession, Waiters};
use crate::engine::Commander;

/// A compaction whose post-compaction usage has not arrived yet: the
/// counts and summary the loop reported, and the fill before it, so
/// `_kage/compaction` can name the savings once the fill is known.
pub(super) struct PendingCompaction {
    /// Recent turns kept verbatim.
    kept: u64,
    /// Older turns the summary replaced.
    summarized: u64,
    /// The summary text the loop spliced into the history.
    summary: Option<String>,
    /// Context fill before the compaction, from the last usage report.
    before: u64,
}

/// Updates buffered for one unannounced client session before later
/// ones are dropped. A client that opens a session but never announces
/// it would otherwise pin every update it generates, full tool
/// outputs included, for as long as the connection lives.
pub(super) const HELD_CAP: usize = 4096;

/// Turns engine events into ACP traffic for the sessions a client opened
/// and the agents under them.
pub(super) struct Bridge {
    pub(super) peer: AgentPeer,
    pub(super) commander: Commander,
    /// This connection's id on the host.
    pub(super) connection: u64,
    /// The host's live engine state, for the prompt owner of a session.
    pub(super) live: Arc<Mutex<Live>>,
    pub(super) ids: Arc<Mutex<Ids>>,
    pub(super) waiters: Waiters,
    /// Prompts later runs of a session answer, one group per run, moved
    /// into `waiters` one group at a time as the run in flight ends.
    pub(super) deferred: Deferred,
    pub(super) models: Arc<RwLock<Arc<[SessionConfigSelectOption]>>>,
    pub(super) shown: ShownBySession,
    /// Advertised name to real name for tools the host renamed, so a
    /// call the model makes under its advertised name still renders
    /// with the real tool's title, kind, and read-only grouping.
    pub(super) aliases: super::host::SessionAliases,
    pub(super) seen: HashMap<SessionId, HashMap<String, SeenCall>>,
    /// The message attempt and tool inputs still provisional per session.
    pub(super) attempts: HashMap<SessionId, Attempt>,
    /// Whether the client can roll back provisional attempt output.
    pub(super) attempt_output: Arc<AtomicBool>,
    pub(super) stops: HashMap<SessionId, CoreStopReason>,
    pub(super) tree: AgentTree,
    /// Whether the client advertised the subagents capability.
    pub(super) subagents: Arc<AtomicBool>,
    /// Whether the client is a kage client, which understands
    /// `_kage/session_replaced`.
    pub(super) kage_client: Arc<AtomicBool>,
    /// The most transcript items the client shows, `0` for all of them.
    pub(super) history_window: Arc<AtomicU32>,
    /// Announced subagents whose terminal state is not sent yet.
    pub(super) streaming: HashSet<SessionId>,
    /// Ended runs held back until their live subagents end.
    pub(super) ended: HashMap<SessionId, PromptEnd>,
    /// The commands last sent to each client session.
    pub(super) commands: HashMap<SessionId, Vec<serde_json::Value>>,
    /// The mode id `current_mode_update` last reported per session, so
    /// only a change sends one.
    pub(super) modes: HashMap<SessionId, String>,
    /// The tool of every in-flight call per session, so a completed
    /// `todo_list` write can become a `plan` update.
    pub(super) names: HashMap<SessionId, HashMap<String, String>>,
    /// Last-known MCP statuses per session, so `_kage/mcp_status` only
    /// carries a server whose status changed.
    pub(super) statuses: HashMap<SessionId, HashMap<String, McpServerStatus>>,
    /// Last known context fill per session, in tokens, from usage
    /// reports.
    pub(super) fills: HashMap<SessionId, u64>,
    /// The cost of a client session's agents already pruned from the
    /// tree, which a client without the subagents capability sees in
    /// the session's own cost.
    pub(super) pruned_cost: HashMap<SessionId, (f64, kage_core::CostStatus)>,
    /// Compactions this connection announced but has not closed: the
    /// counts and summary the loop reported, and the fill before it,
    /// so `_kage/compaction` can name the savings once the fill is
    /// known.
    pub(super) compacting: HashMap<SessionId, PendingCompaction>,
    /// Sessions whose compaction began (`phase: started`) but has not
    /// completed, so a run that ends in the middle still closes the
    /// update with `phase: aborted`.
    pub(super) compacting_started: HashSet<SessionId>,
    /// Streaming children the engine requeued after a rate limit, so
    /// the `RunEnded` that precedes their next run does not end them.
    pub(super) paused: HashSet<SessionId>,
    /// Streaming children announced as queued, whose first `RunStarted`
    /// reports them running.
    pub(super) queued: HashSet<SessionId>,
    pub(super) held: Held,
    /// Agent calls waiting for approval, by session and call id, with the
    /// line their card shows again once they run.
    pub(super) approving: HashMap<(SessionId, String), String>,
    /// This connection's open asks, shared with its agent so a detach
    /// can withdraw them.
    pub(super) asks: AskSet,
    /// Attaches waiting to be applied: what a connection that loaded a
    /// hosted session needs before its next envelope routes.
    pub(super) seeds: Arc<Mutex<Vec<Seed>>>,
    /// Sessions the connection closed, whose bookkeeping goes before
    /// the next envelope, so reopening one starts clean.
    pub(super) closed: Arc<Mutex<Vec<SessionId>>>,
}

/// A message attempt whose tool inputs have not committed yet.
pub(super) struct Attempt {
    /// Identity emitted by the provider loop for this attempt.
    pub(super) id: MessageId,
    /// Tool ids introduced by the provisional message.
    pub(super) tools: HashSet<String>,
}

/// A permission question in flight on its own thread.
pub(super) struct Ask {
    /// The engine request the ask came from.
    request_id: RequestId,
    /// Whether answering means declining questions rather than denying
    /// a permission.
    question: bool,
    withdraw: CancelFlag,
    thread: std::thread::JoinHandle<()>,
}

impl Ask {
    /// Stops the ask and waits until its thread is done. A withdrawn ask
    /// sends no decision. Returns the engine request it was for.
    pub(super) fn stop(self) -> RequestId {
        self.withdraw.cancel();
        let _ = self.thread.join();
        self.request_id
    }

    /// Whether answering this ask means declining questions.
    pub(super) fn is_question(&self) -> bool {
        self.question
    }
}

/// The open asks of one connection, keyed by the session that asked.
pub(super) type AskSet = Arc<Mutex<HashMap<SessionId, Vec<Ask>>>>;

/// What an ask shows the client: an ordinary tool-call permission, or
/// the plan-mode review of the plan document `exit_plan` presented.
pub(super) enum AskKind {
    /// Allow or refuse one tool call.
    Permission(ToolCallUpdate),
    /// Approve, revise or reject a plan. A revise answer denies the
    /// call and queues the user's text as the session's next prompt.
    Review {
        /// The `exit_plan` call awaiting a verdict.
        tool_call: ToolCallUpdate,
        /// The plan document under review.
        plan: String,
    },
    /// Answer the questions of an `ask_user_question` call.
    Questions {
        /// The asking call.
        tool_call: ToolCallUpdate,
        /// What it asks, in order.
        questions: Vec<QuestionPrompt>,
    },
}

/// What `ask` of `tool` with `input`, shown as `tool_call`, asks the
/// client: a plan review, questions, or a permission. Questions are
/// only asked when the input carries a well-formed, non-empty array,
/// so their answer reaches the right engine request; anything else
/// shows as an ordinary permission with the raw input.
pub(super) fn ask_kind(
    tool: &str,
    input: &serde_json::Value,
    tool_call: ToolCallUpdate,
) -> AskKind {
    match tool {
        EXIT_PLAN_TOOL => AskKind::Review {
            tool_call,
            plan: input["plan"].as_str().unwrap_or_default().to_owned(),
        },
        ASK_USER_QUESTION_TOOL => match question_prompts(input) {
            Some(questions) => AskKind::Questions {
                tool_call,
                questions,
            },
            None => AskKind::Permission(tool_call),
        },
        _ => AskKind::Permission(tool_call),
    }
}

/// The wire form of the questions an `ask_user_question` input holds,
/// or `None` when the input carries no well-formed, non-empty questions
/// array, so such an ask shows as an ordinary permission instead.
pub(super) fn question_prompts(input: &serde_json::Value) -> Option<Vec<QuestionPrompt>> {
    let questions: Vec<Question> = serde_json::from_value(input["questions"].clone()).ok()?;
    if questions.is_empty() {
        return None;
    }
    Some(
        questions
            .into_iter()
            .map(|q| QuestionPrompt {
                header: q.header,
                question: q.question,
                options: q
                    .options
                    .into_iter()
                    .map(|o| QuestionChoice {
                        label: o.label,
                        description: o.description,
                    })
                    .collect(),
                multi_select: q.multi_select,
            })
            .collect(),
    )
}

/// The input an `ask_user_question` request is tracked and replayed
/// with, as its call's input carries it.
pub(super) fn question_input(questions: &[Question]) -> serde_json::Value {
    serde_json::json!({ "questions": questions })
}

/// Spawns the thread that asks the client on `client_id` about `kind`
/// and resolves `request_id` of `session` with the answer, recording
/// the ask under `asks` so a withdraw can stop it. Used by the bridge
/// for events and by an attach for asks already open.
pub(super) fn spawn_ask(
    peer: &AgentPeer,
    commander: &Commander,
    asks: &AskSet,
    session: SessionId,
    client_id: String,
    request_id: RequestId,
    kind: AskKind,
) {
    let question = matches!(kind, AskKind::Questions { .. });
    let withdraw = CancelFlag::new();
    let flag = withdraw.clone();
    let peer = peer.clone();
    let commander = commander.clone();
    let thread = std::thread::spawn(move || {
        let (tool_call, review) = match kind {
            AskKind::Permission(tool_call) => (tool_call, None),
            AskKind::Review { tool_call, plan } => (tool_call, Some(plan)),
            AskKind::Questions {
                tool_call,
                questions,
            } => {
                let answers =
                    match request_questions(&peer, &client_id, &tool_call, &questions, &flag) {
                        QuestionsAnswer::Answered(answers) => Some(answers),
                        QuestionsAnswer::Declined => None,
                        QuestionsAnswer::Unanswered => return,
                    };
                commander.send(Command::to(
                    session,
                    CommandKind::AnswerQuestion {
                        request_id,
                        answers,
                    },
                ));
                return;
            }
        };
        let title = tool_call.title.clone().unwrap_or_default();
        let (decision, revision) = if let Some(plan) = review {
            let decision = request_plan_review(&peer, &client_id, tool_call, &plan, &flag);
            match decision {
                PlanReviewDecision::Unanswered => return,
                PlanReviewDecision::Approve => (Decision::AllowOnce, None),
                PlanReviewDecision::Revise(text) => (Decision::Deny, Some(text)),
                PlanReviewDecision::Reject => (Decision::Deny, None),
            }
        } else {
            let decision =
                kage_acp::agent::request_permission(&peer, &client_id, tool_call, &title, &flag);
            let decision = match decision {
                PermissionDecision::Unanswered => return,
                PermissionDecision::Allow => Decision::AllowOnce,
                PermissionDecision::AllowEdited(command) => Decision::AllowEdited(command),
                PermissionDecision::AllowSession => Decision::AllowSession,
                PermissionDecision::AllowAlways(rules) => {
                    rules.map_or(Decision::AllowAlways, Decision::AllowRules)
                }
                PermissionDecision::Deny(message) => {
                    message.map_or(Decision::Deny, Decision::DenyWith)
                }
            };
            (decision, None)
        };
        commander.send(Command::to(
            session,
            CommandKind::ResolvePermission {
                request_id,
                decision,
            },
        ));
        if let Some(text) = revision.filter(|text| !text.is_empty()) {
            commander.send(Command::to(
                session,
                CommandKind::Prompt {
                    content: vec![Content::Text { text }],
                    delivery: Delivery::Queue,
                },
            ));
        }
    });
    lock(asks).entry(session).or_default().push(Ask {
        request_id,
        question,
        withdraw,
        thread,
    });
}

impl Bridge {
    pub(super) fn handle(&mut self, envelope: &Envelope) {
        self.forget_closed();
        self.apply_seeds();
        let aliases = lock(&self.aliases)
            .get(&self.tree.root_of(envelope.session))
            .cloned()
            .unwrap_or_default();
        let envelope = &with_canonical_tool_names(envelope.clone(), &aliases);
        if let Event::Host(
            HostEvent::PermissionResolved { request_id } | HostEvent::QuestionClosed { request_id },
        ) = &envelope.event
        {
            self.withdraw(*request_id);
        }
        let session = envelope.session;
        let is_agent = self.tree.apply(envelope);
        let client_id = lock(&self.ids).by_engine.get(&session).cloned();
        match client_id {
            Some(client_id) => self.handle_client(session, client_id, &envelope.event),
            None if is_agent && self.subagents.load(Ordering::SeqCst) => {
                self.handle_subagent(session, &envelope.event);
            }
            None if is_agent => self.handle_agent(session, &envelope.event),
            None => {
                if let Event::Host(HostEvent::RunEnded { outcome, turn }) = &envelope.event {
                    self.run_ended(session, outcome, *turn);
                }
            }
        }
    }

    /// The tail of an ended run: withdraw its asks, drop the per-run
    /// state, and settle the prompt end. Shared by the client path and
    /// by sessions whose id mapping is already gone, so a prompt that
    /// outlives its `session/close` still gets its answer. Callers
    /// with a client close an open compaction first, through
    /// [`Self::finish_compaction`].
    fn run_ended(&mut self, session: SessionId, outcome: &RunOutcome, turn: Option<TurnEnd>) {
        self.end_asks(session);
        self.seen.remove(&session);
        self.names.remove(&session);
        self.attempts.remove(&session);
        self.compacting.remove(&session);
        self.compacting_started.remove(&session);
        let stop = self.stops.remove(&session);
        let end = PromptEnd {
            outcome: outcome.clone(),
            stop,
            turn,
            fields: Vec::new(),
        };
        self.ended.insert(session, end);
        self.settle(session);
    }

    /// Closes a compaction the run is ending with: one that completed
    /// reads `complete` with the last known fill standing in for the
    /// after-value no turn ever reported, and one still summarizing
    /// reads `aborted`, so the client's compacting state never sticks.
    fn finish_compaction(&mut self, session: SessionId, client_id: &str) {
        if let Some(pending) = self.compacting.remove(&session) {
            let update = SessionUpdate::Compaction(CompactionUpdate {
                phase: CompactionPhase::Complete,
                kept: Some(pending.kept),
                summarized: Some(pending.summarized),
                before: Some(pending.before),
                after: None,
                summary: pending.summary,
            });
            self.send(session, client_id, update);
        } else if self.compacting_started.remove(&session) {
            self.send(session, client_id, compaction_aborted());
        }
    }

    /// Passes on a field of a turn, after the end of its run when that has
    /// not gone out yet.
    fn turn_field(
        &mut self,
        session: SessionId,
        client_id: &str,
        turn: MessageId,
        field: &TurnField,
    ) {
        match self.ended.get_mut(&session) {
            Some(end) if end.turn.is_some_and(|end| end.id == turn) => {
                end.fields.push(field.clone());
            }
            _ => self.send(session, client_id, turn_field_update(turn, field)),
        }
    }

    fn handle_client(&mut self, session: SessionId, client_id: String, event: &Event) {
        match event {
            Event::Loop(event) => self.handle_loop_event(session, &client_id, event),
            Event::Host(HostEvent::PermissionRequested {
                request_id,
                tool_call_id,
                tool,
                input,
                grant,
                change,
                ..
            }) => {
                let mut tool_call = permission_call(tool_call_id.as_ref(), tool, input, grant);
                show_change(&mut tool_call, change.as_ref());
                let kind = ask_kind(tool, input, tool_call);
                self.ask(session, *request_id, client_id, kind);
            }
            Event::Host(event @ HostEvent::QuestionAsked { .. }) => {
                self.ask_questions(session, client_id, event);
            }
            Event::Host(HostEvent::UsageUpdated { usage }) => {
                self.fills.insert(session, usage.context_used);
                let mut usage = *usage;
                if !self.subagents.load(Ordering::SeqCst) {
                    let children = self.tree.usage_under(session);
                    let pruned = self.pruned_cost.get(&session).copied().unwrap_or_default();
                    usage.cost += children.cost + pruned.0;
                    usage.cost_status = usage
                        .cost_status
                        .merge(children.cost_status)
                        .merge(pruned.1);
                }
                if let Some(update) = usage_update(&usage) {
                    self.send(session, &client_id, update);
                }
            }
            Event::Host(HostEvent::StateChanged { state }) => {
                self.state_changed(session, &client_id, state);
            }
            Event::Host(HostEvent::TitleChanged { title }) => {
                let update = SessionInfoUpdate {
                    title: Some(title.clone()),
                    updated_at: None,
                    history_cursor: None,
                    history_end: None,
                };
                self.send(
                    session,
                    &client_id,
                    SessionUpdate::SessionInfoUpdate(update),
                );
            }
            Event::Host(HostEvent::Notice {
                level,
                text,
                transient,
            }) => {
                let update = notice_update(*level, text.clone(), *transient);
                self.send(session, &client_id, update);
            }
            Event::Host(HostEvent::McpServers { servers })
                if !self.streaming.contains(&session) =>
            {
                self.mcp_servers(session, &client_id, servers);
            }
            Event::Host(HostEvent::PromptRefused { content, message }) => {
                self.refuse_prompt(session, content, message);
            }
            Event::Host(HostEvent::RunStarted) => {
                let update = SessionUpdate::Run(RunUpdate {
                    phase: RunPhase::Start,
                    stop_reason: None,
                    error: None,
                    turn: None,
                    at: None,
                    took_ms: None,
                });
                self.send(session, &client_id, update);
            }
            Event::Host(HostEvent::TurnField { turn, field }) => {
                self.turn_field(session, &client_id, *turn, field);
            }
            Event::Host(HostEvent::RunEnded { outcome, turn }) => {
                self.finish_compaction(session, &client_id);
                self.run_ended(session, outcome, *turn);
            }
            Event::Host(HostEvent::SessionChanged {
                path,
                title,
                timeline,
                ..
            }) => {
                self.replaced(session, &client_id, path, title.clone(), timeline);
            }
            Event::Host(
                event @ (HostEvent::ShellOutput { .. }
                | HostEvent::ShellFinished { .. }
                | HostEvent::PromptWithdrawn { .. }),
            ) => self.shell_or_withdrawn(session, &client_id, event),
            Event::Host(_) => {}
        }
    }

    /// Fold one engine loop event into what the client sees: turn-end
    /// usage pairing, compaction phase updates, message echo, tool-name
    /// learning, the translated update stream, and the todo plan card.
    /// A compaction error closes an open started phase, so the client's
    /// compacting state does not stick whether the run continues or
    /// ends.
    fn handle_loop_event(&mut self, session: SessionId, client_id: &str, event: &LoopEvent) {
        if let Some(update) = self.attempt_update(session, event) {
            self.send(session, client_id, update);
        }
        if matches!(event, LoopEvent::ProviderRetry { .. }) {
            return;
        }
        if let LoopEvent::MessageEnd {
            stop_reason, usage, ..
        } = event
        {
            self.stops.insert(session, *stop_reason);
            let fill = usage.input + usage.output + usage.cache_read + usage.cache_write;
            self.observe_turn_end(session, client_id, fill);
        }
        if let LoopEvent::Compaction {
            kept,
            summarized,
            summary,
            before,
            ..
        } = event
        {
            self.observe_compaction(session, client_id, *kept, *summarized, *before, summary);
        }
        if let LoopEvent::CompactionStarted { summarized, kept } = event {
            self.compacting_started.insert(session);
            let update = SessionUpdate::Compaction(CompactionUpdate {
                phase: CompactionPhase::Started,
                kept: Some(u64::try_from(*kept).unwrap_or_default()),
                summarized: Some(u64::try_from(*summarized).unwrap_or_default()),
                before: None,
                after: None,
                summary: None,
            });
            self.send(session, client_id, update);
        }
        if let LoopEvent::Error {
            kind: LoopError::Compaction { .. },
        } = event
            && self.compacting_started.remove(&session)
        {
            self.send(session, client_id, compaction_aborted());
        }
        if let LoopEvent::MessageAppended { message } = event {
            self.echo(session, client_id, message);
        }
        if let LoopEvent::ToolCallStart { id, name, .. } = event {
            self.names
                .entry(session)
                .or_default()
                .insert(id.to_string(), name.clone());
        }
        let ended = match event {
            LoopEvent::ToolCallEnd { id, .. } => self.call_name(session, id).map(str::to_owned),
            _ => None,
        };
        let seen = self.seen.entry(session).or_default();
        for update in event_updates(seen, ended.as_deref(), event) {
            self.send(session, client_id, update);
        }
    }

    /// Tracks provisional ownership and translates attempt lifecycle events.
    fn attempt_update(&mut self, session: SessionId, event: &LoopEvent) -> Option<SessionUpdate> {
        match event {
            LoopEvent::MessageStart { id } => {
                self.attempts.insert(
                    session,
                    Attempt {
                        id: *id,
                        tools: HashSet::new(),
                    },
                );
                self.attempt_output.load(Ordering::SeqCst).then(|| {
                    SessionUpdate::Message(MessageUpdate {
                        message_id: id.to_string(),
                        phase: MessagePhase::Start,
                    })
                })
            }
            LoopEvent::MessageEnd { id, .. }
                if self
                    .attempts
                    .get(&session)
                    .is_some_and(|attempt| attempt.id == *id) =>
            {
                self.attempts.remove(&session);
                self.attempt_output.load(Ordering::SeqCst).then(|| {
                    SessionUpdate::Message(MessageUpdate {
                        message_id: id.to_string(),
                        phase: MessagePhase::End,
                    })
                })
            }
            LoopEvent::ProviderRetry {
                attempt,
                max_attempts,
                wait_secs,
                wait_ms,
                requested_secs,
                error,
            } => {
                let failed = self.attempts.remove(&session);
                if let Some(failed) = &failed {
                    for id in &failed.tools {
                        if let Some(seen) = self.seen.get_mut(&session) {
                            seen.remove(id);
                        }
                        if let Some(names) = self.names.get_mut(&session) {
                            names.remove(id);
                        }
                    }
                }
                if self.attempt_output.load(Ordering::SeqCst) {
                    Some(SessionUpdate::ProviderRetry(ProviderRetryUpdate {
                        message_id: failed.map(|failed| failed.id.to_string()),
                        attempt: *attempt,
                        max_attempts: *max_attempts,
                        wait_secs: *wait_secs,
                        wait_ms: *wait_ms,
                        requested_secs: *requested_secs,
                        error: error.clone(),
                    }))
                } else {
                    to_update(&mut HashMap::new(), event)
                }
            }
            LoopEvent::ToolCallStart { id, .. } | LoopEvent::ToolCallArgsDelta { id, .. } => {
                if let Some(attempt) = self.attempts.get_mut(&session)
                    && attempt.tools.insert(id.to_string())
                    && let Some(seen) = self.seen.get_mut(&session)
                {
                    seen.remove(&id.to_string());
                }
                None
            }
            _ => None,
        }
    }

    /// Refreshes a session's config options when the engine reported a
    /// change the client did not make, and reports a changed mode id as
    /// `current_mode_update`. The first reported state only seeds the
    /// mode: a client that opens or attaches learns the mode from the
    /// config options of the session response.
    fn state_changed(&mut self, session: SessionId, client_id: &str, state: &SessionState) {
        let settings = Settings::from(state);
        let changed = lock(&self.shown)
            .get_mut(&session)
            .is_some_and(|shown| shown.observe(&settings));
        if changed {
            let update = ConfigOptionUpdate {
                config_options: config_options(
                    &self.models.read().unwrap_or_else(PoisonError::into_inner),
                    &settings,
                ),
            };
            self.send(
                session,
                client_id,
                SessionUpdate::ConfigOptionUpdate(update),
            );
        }
        let mode = settings.mode.id();
        let last = self.modes.insert(session, mode.to_owned());
        if last.is_some_and(|last| last != mode) {
            self.send(
                session,
                client_id,
                SessionUpdate::CurrentModeUpdate(CurrentModeUpdate {
                    current_mode_id: mode.to_owned(),
                }),
            );
        }
    }

    /// The tool of an in-flight call of `session`.
    fn call_name(&self, session: SessionId, id: &ToolCallId) -> Option<&str> {
        self.names
            .get(&session)
            .and_then(|names| names.get(&id.to_string()).map(String::as_str))
    }

    /// Refreshes a session's MCP commands and statuses: the prompt
    /// commands as one `available_commands_update` when they changed,
    /// and one `_kage/mcp_status` per server whose status changed.
    fn mcp_servers(&mut self, session: SessionId, client_id: &str, servers: &[McpServerInfo]) {
        let catalog = McpServersUpdate {
            servers: servers
                .iter()
                .filter_map(|server| serde_json::to_value(server).ok())
                .collect(),
        };
        self.send(session, client_id, SessionUpdate::McpServers(catalog));
        let commands = prompt_commands(servers);
        let last = self.commands.insert(session, commands.clone());
        if last.unwrap_or_default() != commands {
            let update = AvailableCommandsUpdate {
                available_commands: commands,
            };
            self.send(
                session,
                client_id,
                SessionUpdate::AvailableCommandsUpdate(update),
            );
        }
        let statuses: HashMap<String, McpServerStatus> = servers
            .iter()
            .map(|server| (server.name.clone(), server.status.clone()))
            .collect();
        let last = self.statuses.insert(session, statuses.clone());
        for (name, status) in &statuses {
            if last.as_ref().and_then(|last| last.get(name)) != Some(status) {
                let update = McpStatusUpdate {
                    name: name.clone(),
                    status: status.clone(),
                };
                self.send(session, client_id, SessionUpdate::McpStatus(update));
            }
        }
    }

    /// Remembers a compaction until the post-compaction usage arrives.
    /// `before` comes from the loop event: the fill the budget saw
    /// right before it spliced the summary in. A compaction still
    /// waiting for usage, which overflow recovery can produce by
    /// compacting twice with no turn in between, is delivered first
    /// without an `after`, so its card is never overwritten.
    fn observe_compaction(
        &mut self,
        session: SessionId,
        client_id: &str,
        kept: usize,
        summarized: usize,
        before: u64,
        summary: &str,
    ) {
        self.compacting_started.remove(&session);
        if let Some(pending) = self.compacting.remove(&session) {
            self.send(
                session,
                client_id,
                SessionUpdate::Compaction(CompactionUpdate {
                    phase: CompactionPhase::Complete,
                    kept: Some(pending.kept),
                    summarized: Some(pending.summarized),
                    before: Some(pending.before),
                    after: None,
                    summary: pending.summary,
                }),
            );
        }
        let pending = PendingCompaction {
            kept: u64::try_from(kept).unwrap_or_default(),
            summarized: u64::try_from(summarized).unwrap_or_default(),
            summary: Some(summary.to_owned()),
            before,
        };
        self.compacting.insert(session, pending);
    }

    /// Records the fill a finished turn reported and answers a pending
    /// compaction with it.
    fn observe_turn_end(&mut self, session: SessionId, client_id: &str, fill: u64) {
        self.fills.insert(session, fill);
        if let Some(pending) = self.compacting.remove(&session) {
            let update = SessionUpdate::Compaction(CompactionUpdate {
                phase: CompactionPhase::Complete,
                kept: Some(pending.kept),
                summarized: Some(pending.summarized),
                before: Some(pending.before),
                after: Some(fill),
                summary: pending.summary,
            });
            self.send(session, client_id, update);
        }
    }

    /// Drops what the bridge kept about the sessions the connection
    /// closed: a reopened one would otherwise skip its first commands
    /// update as unchanged and count its pruned agents' cost twice.
    fn forget_closed(&mut self) {
        let closed = std::mem::take(&mut *lock(&self.closed));
        for session in closed {
            self.seen.remove(&session);
            self.attempts.remove(&session);
            self.stops.remove(&session);
            self.ended.remove(&session);
            self.commands.remove(&session);
            self.modes.remove(&session);
            self.names.remove(&session);
            self.statuses.remove(&session);
            self.fills.remove(&session);
            self.pruned_cost.remove(&session);
            self.compacting.remove(&session);
            self.compacting_started.remove(&session);
            self.approving.retain(|(owner, _), _| *owner != session);
        }
    }

    /// Applies the seeds of finished attaches: the `agent` calls the
    /// attached session's tree was built from, the tool inputs the
    /// attach replay already showed, and the subagents this connection
    /// streams from now on.
    fn apply_seeds(&mut self) {
        let seeds = lock(&self.seeds).drain(..).collect::<Vec<_>>();
        for seed in seeds {
            for spawn in &seed.spawns {
                self.tree.apply(&spawn.envelope());
            }
            for flight in seed.flights {
                self.seen.insert(flight.session, flight.seen);
                self.names.insert(flight.session, flight.names);
                if let Some(attempt) = flight.attempt {
                    self.attempts.insert(flight.session, attempt);
                } else {
                    self.attempts.remove(&flight.session);
                }
            }
            self.streaming.extend(seed.running);
            self.paused.extend(seed.paused);
            self.queued.extend(seed.queued);
        }
    }

    /// Sends `update` to the client, or holds it while the response that
    /// names the session is still on its way.
    fn send(&self, session: SessionId, client_id: &str, update: SessionUpdate) {
        let mut held = lock(&self.held);
        if let Some(updates) = held.get_mut(&session) {
            hold(updates, update);
            return;
        }
        drop(held);
        let _ = send_update(&self.peer, client_id, update);
    }

    /// The session's conversation was replaced in place, by an undo or a
    /// rewind: a kage client drops what it shows and gets the conversation
    /// as it now stands, then its finished agents, as a load sends them.
    /// Other clients know no way to drop a transcript, so they keep theirs.
    fn replaced(
        &mut self,
        session: SessionId,
        client_id: &str,
        path: &std::path::Path,
        title: Option<String>,
        timeline: &[kage_core::protocol::TimelineItem],
    ) {
        self.seen.remove(&session);
        self.names.remove(&session);
        self.attempts.remove(&session);
        if !self.kage_client.load(Ordering::SeqCst) {
            return;
        }
        let replaced =
            SessionUpdate::SessionReplaced(kage_acp::acp::SessionReplacedUpdate { title });
        self.send(session, client_id, replaced);
        let window = self.history_window.load(Ordering::SeqCst);
        for update in super::sessions::windowed_updates(timeline, window) {
            self.send(session, client_id, update);
        }
        // Reading the session's agent files is slow next to the bus, whose
        // other subscribers wait on this one, so the cards follow later.
        let path = path.to_path_buf();
        let live = Arc::clone(&self.live);
        let peer = self.peer.clone();
        let client_id = client_id.to_owned();
        let _ = std::thread::Builder::new()
            .name("kage-rpc-agents".to_owned())
            .spawn(move || {
                let Ok(outline) = kage_session::Outline::read(&path) else {
                    return;
                };
                let restored =
                    super::sessions::restored_subagents(&path, session, &outline.replay, &live);
                for (parent, update) in restored {
                    let to = if parent == session {
                        client_id.clone()
                    } else {
                        parent.to_string()
                    };
                    let _ = send_update(&peer, &to, SessionUpdate::SubagentUpdate(update));
                }
            });
    }

    /// A user shell command's progress, or a steer a cancel handed back.
    /// A withdraw a request asked for answers that request alone, so it is
    /// not sent here. A withdrawn queued prompt is answered as cancelled
    /// and forgotten, so a later run does not answer it in its place.
    fn shell_or_withdrawn(&self, session: SessionId, client_id: &str, event: &HostEvent) {
        if let HostEvent::PromptWithdrawn {
            delivery,
            content: Some(content),
        } = event
        {
            self.withdraw_deferred(session, *delivery, content);
        }
        let update = match event {
            HostEvent::ShellOutput { command, tail } => SessionUpdate::Shell(ShellUpdate {
                command: command.clone(),
                finished: false,
                tail: Some(tail.clone()),
                output: None,
                exit_code: None,
            }),
            HostEvent::ShellFinished {
                command,
                output,
                exit_code,
            } => SessionUpdate::Shell(ShellUpdate {
                command: command.clone(),
                finished: true,
                tail: None,
                output: Some(output.clone()),
                exit_code: *exit_code,
            }),
            HostEvent::PromptWithdrawn {
                delivery,
                content: Some(content),
            } if crate::engine::answering().is_none() => {
                SessionUpdate::PromptWithdrawn(PromptWithdrawn {
                    delivery: match delivery {
                        Delivery::Steer => PromptDelivery::Steer,
                        Delivery::Queue => PromptDelivery::Queue,
                        Delivery::Interrupt => PromptDelivery::Interrupt,
                    },
                    content: super::rewind::blocks(content),
                })
            }
            _ => return,
        };
        self.send(session, client_id, update);
    }

    /// Answers the request of a prompt the engine refused with the reason,
    /// and leaves every other prompt waiting.
    fn refuse_prompt(&self, session: SessionId, content: &[Content], message: &str) {
        let named = |prompt: &PendingPrompt| prompt.content == content;
        let steered = lock(&self.waiters).get_mut(&session).and_then(|waiting| {
            let index = waiting.iter().rposition(named)?;
            Some(waiting.remove(index))
        });
        let refused = steered.or_else(|| {
            let mut deferred = lock(&self.deferred);
            let queue = deferred.get_mut(&session)?;
            let index = queue.iter().rposition(named)?;
            queue.remove(index)
        });
        let more = lock(&self.waiters)
            .get(&session)
            .is_some_and(|waiting| !waiting.is_empty())
            || lock(&self.deferred)
                .get(&session)
                .is_some_and(|queue| !queue.is_empty());
        if !more {
            lock(&self.live).release_idle_prompt(session, self.connection);
        }
        if let Some(prompt) = refused {
            let _ = prompt.done.send(PromptEnd {
                outcome: RunOutcome::Failed {
                    error: LoopError::InvalidPrompt {
                        message: message.to_owned(),
                    },
                },
                stop: None,
                turn: None,
                fields: Vec::new(),
            });
        }
    }

    /// Forgets the queued prompt a withdraw took back and answers its
    /// request as cancelled, so the next run answers only its own prompt.
    /// A queue withdraw takes the newest prompt and an interrupt the
    /// oldest, matching the engine's queue.
    fn withdraw_deferred(&self, session: SessionId, delivery: Delivery, content: &[Content]) {
        let mut deferred = lock(&self.deferred);
        let Some(queue) = deferred.get_mut(&session) else {
            return;
        };
        let found = match delivery {
            Delivery::Queue => queue
                .iter()
                .rposition(|prompt| same_prompt(&prompt.content, content)),
            Delivery::Interrupt => queue
                .iter()
                .position(|prompt| same_prompt(&prompt.content, content)),
            Delivery::Steer => None,
        };
        let Some(index) = found else {
            return;
        };
        let prompt = queue.remove(index).expect("index into the queue");
        if queue.is_empty() {
            deferred.remove(&session);
        }
        let _ = prompt.done.send(PromptEnd {
            outcome: RunOutcome::Cancelled,
            stop: None,
            turn: None,
            fields: Vec::new(),
        });
    }

    /// Reports a streamed agent's usage and model to its parent's client
    /// session, after the agent's own usage update.
    fn report_agent_usage(&self, session: SessionId) {
        let Some(node) = self.tree.get(session) else {
            return;
        };
        let Some(parent_id) = self.client_of(node.parent) else {
            return;
        };
        let update = SubagentUpdate {
            subagent_session_id: session.to_string(),
            usage: agent_usage(node),
            model: agent_model(node),
            thinking: agent_thinking(node),
            ..SubagentUpdate::default()
        };
        let _ = send_update(
            &self.peer,
            &parent_id,
            SessionUpdate::SubagentUpdate(update),
        );
    }

    /// Announces an agent as a subagent of its parent's client session,
    /// `queued` until its run starts, then shows its activity on its own
    /// session until it ends. A requeued child reports `paused` with its
    /// reason to the parent instead of ending, and `running` again when
    /// its next run starts.
    fn handle_subagent(&mut self, session: SessionId, event: &Event) {
        if let Event::Host(HostEvent::AgentSpawned {
            parent,
            tool_call_id,
            agent,
            description,
            swarm,
            background,
        }) = event
        {
            let Some(parent_id) = self.client_of(*parent) else {
                return;
            };
            self.streaming.insert(session);
            self.queued.insert(session);
            lock(&self.ids)
                .subagents
                .insert(session.to_string(), session);
            let update = SubagentUpdate {
                subagent_session_id: session.to_string(),
                name: Some(agent.clone()),
                task: Some(description.clone()),
                capabilities: Some(SubagentSessionCapabilities { cancel: true }),
                swarm: swarm.as_ref().and_then(|member| {
                    let batch = member.batch.as_ref()?;
                    Some(SubagentSwarm {
                        id: batch.0.clone(),
                        item: member.item.clone(),
                        index: member.index,
                        total: member.total,
                    })
                }),
                // Explicit, so a member announced again for a resume
                // leaves the state its last run ended in.
                state: Some(SubagentState::Queued),
                reason: None,
                tool_call_id: Some(tool_call_id.to_string()),
                usage: None,
                model: None,
                thinking: None,
                background: *background,
            };
            let _ = send_update(
                &self.peer,
                &parent_id,
                SessionUpdate::SubagentUpdate(update),
            );
        } else if let Event::Host(HostEvent::AgentPaused { reason }) = event
            && self.streaming.contains(&session)
        {
            let Some(parent) = self.tree.get(session).map(|node| node.parent) else {
                return;
            };
            let Some(parent_id) = self.client_of(parent) else {
                return;
            };
            self.paused.insert(session);
            let update = SubagentUpdate {
                subagent_session_id: session.to_string(),
                state: Some(SubagentState::Paused),
                reason: Some(reason.clone()),
                ..SubagentUpdate::default()
            };
            let _ = send_update(
                &self.peer,
                &parent_id,
                SessionUpdate::SubagentUpdate(update),
            );
        } else if let Event::Host(HostEvent::RunStarted) = event
            && (self.paused.remove(&session) | self.queued.remove(&session))
        {
            if let Some(parent_id) = self
                .tree
                .get(session)
                .and_then(|node| self.client_of(node.parent))
            {
                let update = SubagentUpdate {
                    subagent_session_id: session.to_string(),
                    state: Some(SubagentState::Running),
                    ..SubagentUpdate::default()
                };
                let _ = send_update(
                    &self.peer,
                    &parent_id,
                    SessionUpdate::SubagentUpdate(update),
                );
            }
            self.handle_client(session, session.to_string(), event);
        } else if self.streaming.contains(&session) {
            self.handle_client(session, session.to_string(), event);
            if let Event::Host(HostEvent::UsageUpdated { .. }) = event {
                self.report_agent_usage(session);
            }
        }
    }

    /// The client's id for `session`: a client session's own id, or a
    /// live subagent's engine id.
    fn client_of(&self, session: SessionId) -> Option<String> {
        let client_id = lock(&self.ids).by_engine.get(&session).cloned();
        client_id.or_else(|| {
            self.streaming
                .contains(&session)
                .then(|| session.to_string())
        })
    }

    /// Finishes the ended run of `session` once none of its foreground
    /// subagents is live: a subagent sends its terminal state to its
    /// parent before answering its steering prompts. A client session
    /// answers its waiting prompts too. The RFD wants every subagent to
    /// end before its parent does; a background
    /// agent outlives the run that started it, and its end reaches the
    /// parent later.
    fn settle(&mut self, session: SessionId) {
        let waits = self.streaming.iter().any(|s| {
            self.tree
                .get(*s)
                .is_some_and(|node| node.parent == session && !node.background)
        });
        if waits {
            return;
        }
        let Some(end) = self.ended.remove(&session) else {
            return;
        };
        // A requeued child stays paused until its next run starts.
        let requeued = self.paused.contains(&session)
            && matches!(
                &end.outcome,
                RunOutcome::Failed {
                    error: LoopError::RateLimited { .. }
                }
            );
        if requeued {
            return;
        }
        self.paused.remove(&session);
        self.queued.remove(&session);
        let child = self.streaming.remove(&session);
        let mut parent = None;
        if child {
            lock(&self.ids).subagents.remove(&session.to_string());
            if let Some(node) = self.tree.get(session) {
                parent = Some(node.parent);
                if let Some(parent_id) = self.client_of(node.parent) {
                    let update = SubagentUpdate {
                        subagent_session_id: session.to_string(),
                        state: Some(match &end.outcome {
                            RunOutcome::Completed => SubagentState::Completed,
                            RunOutcome::Cancelled => SubagentState::Cancelled,
                            RunOutcome::Failed { .. } => SubagentState::Failed,
                        }),
                        reason: match &end.outcome {
                            RunOutcome::Failed { error } => Some(error.to_string()),
                            RunOutcome::Completed | RunOutcome::Cancelled => None,
                        },
                        usage: agent_usage(node),
                        model: agent_model(node),
                        thinking: agent_thinking(node),
                        ..SubagentUpdate::default()
                    };
                    let _ = send_update(
                        &self.peer,
                        &parent_id,
                        SessionUpdate::SubagentUpdate(update),
                    );
                }
            }
        }
        let client_id = lock(&self.ids).by_engine.get(&session).cloned();
        if let Some(client_id) = client_id.filter(|_| !child) {
            self.send(session, &client_id, SessionUpdate::Run(end.run_update()));
            if let Some(turn) = end.turn {
                for field in &end.fields {
                    self.send(session, &client_id, turn_field_update(turn.id, field));
                }
            }
        }
        for waiter in lock(&self.waiters).remove(&session).unwrap_or_default() {
            let _ = waiter.done.send(end.clone());
        }
        let next = {
            let mut deferred = lock(&self.deferred);
            let next = deferred.get_mut(&session).and_then(VecDeque::pop_front);
            if deferred.get(&session).is_some_and(VecDeque::is_empty) {
                deferred.remove(&session);
            }
            next
        };
        if let Some(prompt) = next {
            lock(&self.waiters).insert(session, vec![prompt]);
            lock(&self.live).claim_prompt(session, self.connection);
        }
        if let Some(parent) = parent {
            self.settle(parent);
        } else if !child {
            self.prune_tree(session);
        }
    }

    /// Forgets the finished agents under a client session whose run
    /// just settled, keeping their cost. The nodes, each carrying its
    /// agent's latest tool input, would otherwise outlive the agents they
    /// describe. A later run re-announces its agents with fresh
    /// `AgentSpawned` envelopes. Background agents still at work stay.
    fn prune_tree(&mut self, session: SessionId) {
        let roots: Vec<SessionId> = self
            .tree
            .under(session)
            .into_iter()
            .filter(|(depth, node)| *depth == 1 && !(node.background && is_live(node)))
            .map(|(_, node)| node.session)
            .collect();
        for root in roots {
            let own = self
                .tree
                .get(root)
                .map_or_else(Usage::default, |node| node.usage);
            let children = self.tree.usage_under(root);
            let pruned = self.pruned_cost.entry(session).or_default();
            pruned.0 += own.cost + children.cost;
            pruned.1 = pruned.1.merge(own.cost_status).merge(children.cost_status);
            self.tree.remove_subtree(root);
        }
    }

    /// Shows an agent's activity as the content of the root session's
    /// top-level `agent` call, and forwards its permission requests to
    /// that session.
    fn handle_agent(&mut self, session: SessionId, event: &Event) {
        let Some(top) = top_agent(&self.tree, session) else {
            return;
        };
        let Some(client_id) = lock(&self.ids).by_engine.get(&top.parent).cloned() else {
            return;
        };
        let call_id = top.tool_call_id.to_string();
        let agent = self
            .tree
            .get(session)
            .map_or_else(String::new, |node| node.agent.clone());
        let progress = |text: String| {
            let update = ToolCallUpdate {
                tool_call_id: call_id.clone(),
                content: Some(vec![text_content(format!("{agent}: {text}"))]),
                ..ToolCallUpdate::default()
            };
            let _ = send_update(
                &self.peer,
                &client_id,
                SessionUpdate::ToolCallUpdate(update),
            );
        };
        match event {
            Event::Loop(LoopEvent::ToolCallStart {
                name,
                input_partial,
                ..
            }) => progress(describe_call(name, input_partial)),
            Event::Loop(LoopEvent::ToolExecutionStart { id }) => {
                if let Some(line) = self.approving.remove(&(session, id.to_string())) {
                    progress(line);
                }
            }
            Event::Host(HostEvent::PermissionRequested {
                request_id,
                tool_call_id,
                tool,
                input,
                grant,
                change,
                ..
            }) => {
                let line = describe_call(tool, input);
                progress(format!("Waiting for approval: {line}"));
                if let Some(id) = tool_call_id {
                    self.approving.insert((session, id.to_string()), line);
                }
                let mut tool_call = ToolCallUpdate {
                    tool_call_id: call_id.clone(),
                    title: Some(format!("{agent}: {}", tool_title(tool))),
                    kind: Some(tool_kind(tool)),
                    raw_input: Some(input.clone()),
                    meta: Some(approval_meta(tool, grant)),
                    ..ToolCallUpdate::default()
                };
                show_change(&mut tool_call, change.as_ref());
                self.ask(
                    session,
                    *request_id,
                    client_id,
                    AskKind::Permission(tool_call),
                );
            }
            Event::Host(HostEvent::RunEnded { outcome, .. }) => {
                progress(
                    match outcome {
                        RunOutcome::Completed => "done",
                        RunOutcome::Cancelled => "stopped",
                        RunOutcome::Failed { .. } => "failed",
                    }
                    .to_owned(),
                );
                self.approving.retain(|(s, _), _| *s != session);
                self.end_asks(session);
            }
            Event::Host(HostEvent::AgentPaused { reason }) => {
                progress(format!("paused: {reason}"));
            }
            _ => {}
        }
    }

    /// Asks the client on `client_id` and resolves `request_id` of
    /// `session` with the answer. A review `plan` document raises the
    /// plan-mode review instead of the ordinary allow-and-reject ask.
    /// The ask is withdrawn when that session's run ends first, when
    /// another client's answer resolves it, or when the connection
    /// detaches; a withdrawn ask sends no decision.
    /// Asks the client the questions of a `QuestionAsked` `event`.
    fn ask_questions(&mut self, session: SessionId, client_id: String, event: &HostEvent) {
        let HostEvent::QuestionAsked {
            request_id,
            tool_call_id,
            questions,
        } = event
        else {
            return;
        };
        let input = question_input(questions);
        let tool_call = permission_call(
            tool_call_id.as_ref(),
            ASK_USER_QUESTION_TOOL,
            &input,
            &PermissionGrant::Tool,
        );
        let kind = ask_kind(ASK_USER_QUESTION_TOOL, &input, tool_call);
        self.ask(session, *request_id, client_id, kind);
    }

    fn ask(&mut self, session: SessionId, request_id: RequestId, client_id: String, kind: AskKind) {
        spawn_ask(
            &self.peer,
            &self.commander,
            &self.asks,
            session,
            client_id,
            request_id,
            kind,
        );
    }

    /// Withdraws the open asks of `session` and waits until each is
    /// answered or withdrawn, so no update that follows overtakes them.
    fn end_asks(&mut self, session: SessionId) {
        let asks = lock(&self.asks).remove(&session).unwrap_or_default();
        for ask in asks {
            ask.stop();
        }
    }

    /// Withdraws this connection's open ask for `request_id`: another
    /// client's answer resolved it, so the dialog closes here and a late
    /// answer sends nothing.
    fn withdraw(&mut self, request_id: RequestId) {
        let mut matched = Vec::new();
        let mut asks = lock(&self.asks);
        for session_asks in asks.values_mut() {
            let (taken, kept): (Vec<_>, Vec<_>) = session_asks
                .drain(..)
                .partition(|ask| ask.request_id == request_id);
            *session_asks = kept;
            matched.extend(taken);
        }
        asks.retain(|_, session_asks| !session_asks.is_empty());
        drop(asks);
        for ask in matched {
            ask.stop();
        }
    }

    /// Shows the user message a run opened with to the attached clients
    /// that did not send it, so their reply does not arrive without its
    /// question. The client that owns the run sees only the agent
    /// reports and messages the engine added, which it never sent. An
    /// agent's run its parent started has no owner, so every client
    /// sees the task it was given.
    fn echo(&self, session: SessionId, client_id: &str, message: &Message) {
        if message.role != Role::User {
            return;
        }
        let owner = lock(&self.live).owner_of(session);
        let ours = if self.tree.get(session).is_some() {
            owner == Some(self.connection)
        } else {
            owner.is_none_or(|owner| owner == self.connection)
        };
        for block in &message.content {
            let block = match block {
                Content::Text { text } if ours => match agent_part(text) {
                    Some(part) => kage_acp::acp::ContentBlock::text(part.to_owned()),
                    None => continue,
                },
                Content::Text { text } if !text.is_empty() => {
                    kage_acp::acp::ContentBlock::text(text.clone())
                }
                Content::Image { source, mime } if !ours => {
                    source_block(source, mime, kage_acp::acp::ContentBlock::Image)
                }
                Content::Audio { source, mime } if !ours => {
                    source_block(source, mime, kage_acp::acp::ContentBlock::Audio)
                }
                _ => continue,
            };
            self.send(session, client_id, user_chunk(block));
        }
    }
}

/// The mode or goal note `text` is, or the agent reports and messages it
/// carries after the words a user typed, if any. Prose interleaved between the elements stays
/// in what comes back, so the reports and the words between them
/// reach the clients that did not send the message. A burst whose
/// element does not parse falls back to the raw text from its first
/// element.
pub(super) fn agent_part(text: &str) -> Option<&str> {
    if let [UserText::Injected(Injected::Note { .. })] = user_text::split(text).as_slice() {
        return Some(text);
    }
    if let Some(burst) = kage_core::agent_report::split_agent_text(text) {
        return if burst.words.is_empty() {
            Some(text.trim())
        } else {
            text.split_once(burst.words).map(|(_, rest)| rest.trim())
        };
    }
    first_agent_element(text).map(|start| text[start..].trim())
}

/// Where the first agent element of `text` starts: at the front or on
/// its own line, the position the strict splitter accepts elements
/// at. `None` when the text holds none.
fn first_agent_element(text: &str) -> Option<usize> {
    let at_line_start = |at: usize| at == 0 || text[..at].ends_with('\n');
    ["<agent ", "<message "]
        .iter()
        .flat_map(|open| text.match_indices(open).map(|(at, _)| at))
        .filter(|at| at_line_start(*at))
        .min()
}

/// The `user_message_chunk` showing `content` to a client that did not
/// send it.
pub(super) fn user_chunk(content: kage_acp::acp::ContentBlock) -> SessionUpdate {
    SessionUpdate::UserMessageChunk(kage_acp::acp::MessageChunk {
        content,
        meta: None,
    })
}

/// Updates buffered for one unannounced client session, capped at
/// [`HELD_CAP`]. A client that opens a session but never announces it
/// would otherwise pin every update it generates, full tool outputs
/// included, for as long as the connection lives. `dropped` counts
/// the updates the cap dropped, so the announce can say so.
#[derive(Default)]
pub(super) struct HeldUpdates {
    pub(super) updates: Vec<SessionUpdate>,
    pub(super) dropped: u64,
}

/// The held buffers of every unannounced client session.
pub(super) type HeldMap = Arc<Mutex<HashMap<SessionId, HeldUpdates>>>;

/// Buffers `update` for an unannounced session, keeping the first
/// [`HELD_CAP`] and counting later ones. The early updates are the
/// ones a client replays first; nothing here is worth an unbounded
/// buffer on a session that never announces.
pub(super) fn hold(held: &mut HeldUpdates, update: SessionUpdate) {
    if held.updates.len() >= HELD_CAP {
        held.dropped += 1;
        return;
    }
    held.updates.push(update);
}

/// Sends the updates held for `client_id`, and when the cap dropped
/// any, a marker saying how many, so a client that announces late
/// knows the replay it missed.
pub(super) fn flush_held(peer: &AgentPeer, client_id: &str, held: HeldUpdates) {
    for update in held.updates {
        let _ = send_update(peer, client_id, update);
    }
    if held.dropped > 0 {
        let dropped = held.dropped;
        let note = format!(
            "{dropped} updates were dropped while the session was opening, so the replay \
             above is incomplete"
        );
        let _ = send_update(peer, client_id, user_chunk(ContentBlock::text(note)));
    }
}

/// The tool call a permission request for `tool` shows.
pub(super) fn permission_call(
    tool_call_id: Option<&ToolCallId>,
    tool: &str,
    input: &serde_json::Value,
    grant: &PermissionGrant,
) -> ToolCallUpdate {
    ToolCallUpdate {
        tool_call_id: tool_call_id.map_or_else(String::new, ToString::to_string),
        title: Some(tool_title(tool)),
        kind: Some(tool_kind(tool)),
        status: Some(ToolCallStatus::Pending),
        raw_input: Some(input.clone()),
        meta: Some(approval_meta(tool, grant)),
        ..ToolCallUpdate::default()
    }
}

/// Puts what `tool_call` would change in its file on the call.
pub(super) fn show_change(tool_call: &mut ToolCallUpdate, change: Option<&FileChange>) {
    let Some(change) = change else {
        return;
    };
    let kage = &mut tool_call.meta.get_or_insert_default().kage;
    kage.diff.clone_from(&change.diff);
    kage.diff_note.clone_from(&change.note);
}

/// The `_meta` of a call of `tool` that waits for permission: what an
/// answer may change, and what it saves as `grant` says.
pub(super) fn approval_meta(tool: &str, grant: &PermissionGrant) -> ToolCallMeta {
    let mut approval = ApprovalMeta {
        editable: tool == "shell",
        ..ApprovalMeta::default()
    };
    match grant {
        PermissionGrant::Tool => {}
        PermissionGrant::Unsaved => approval.unsaved = true,
        PermissionGrant::Server(server) => approval.server = Some(server.clone()),
        PermissionGrant::Rules { set, rules } => {
            approval.table = Some(set.key().to_owned());
            approval.rules = Some(rules.clone());
        }
    }
    ToolCallMeta {
        kage: KageMeta {
            approval: Some(Box::new(approval)),
            ..KageMeta::default()
        },
    }
}

/// Whether two prompt contents are the same prompt. Images are ignored
/// because the engine drops them for a model that cannot take them.
fn same_prompt(queued: &[Content], withdrawn: &[Content]) -> bool {
    fn visible(content: &[Content]) -> impl Iterator<Item = &Content> {
        content
            .iter()
            .filter(|block| !matches!(block, Content::Image { .. }))
    }
    visible(queued).eq(visible(withdrawn))
}

/// The agent that a client session's own `agent` call started, at the top
/// of `session`'s branch.
pub(super) fn top_agent(tree: &AgentTree, session: SessionId) -> Option<&AgentNode> {
    let mut node = tree.get(session)?;
    while let Some(parent) = tree.get(node.parent) {
        node = parent;
    }
    Some(node)
}

/// One line naming what a tool call does, such as `Read src/lib.rs`.
fn describe_call(name: &str, input: &serde_json::Value) -> String {
    let label = kage_tui::view::tool_view::describe(name, input);
    if label.target.is_empty() {
        label.verb.to_owned()
    } else {
        format!("{} {}", label.verb, label.target)
    }
}

/// The updates a loop event sends, in order: its translation, then the
/// todo plan card when it ends a `todo_list` write. `ended` is the real
/// name of the tool whose call the event ends.
pub(super) fn event_updates(
    seen: &mut HashMap<String, SeenCall>,
    ended: Option<&str>,
    event: &LoopEvent,
) -> Vec<SessionUpdate> {
    let mut updates: Vec<SessionUpdate> = to_update(seen, event).into_iter().collect();
    if let LoopEvent::ToolCallEnd { output, .. } = event
        && ended == Some("todo_list")
    {
        updates.extend(todo_plan(output));
    }
    updates
}

/// Translate a loop event into the matching ACP `session/update`. The
/// first sighting of a tool call id sends `tool_call`. After it, streamed
/// input for that id sends a `tool_call_update` only when the input
/// changed, and the later steps always do. `seen` holds the input and
/// the swarm meta last sent for each call, so the meta goes out only
/// when it changes.
///
/// Media a model produced go to the client as ACP `image` or `audio`
/// blocks carrying their bytes, so a client that does not share kage's
/// filesystem still shows them.
pub(super) fn to_update(
    seen: &mut HashMap<String, SeenCall>,
    event: &LoopEvent,
) -> Option<SessionUpdate> {
    match event {
        LoopEvent::TextDelta { delta, .. } => {
            Some(SessionUpdate::AgentMessageChunk(MessageChunk {
                content: ContentBlock::text(delta.clone()),
                meta: None,
            }))
        }
        LoopEvent::ThinkingDelta { delta, .. } => {
            Some(SessionUpdate::AgentThoughtChunk(MessageChunk {
                content: ContentBlock::text(delta.clone()),
                meta: None,
            }))
        }
        LoopEvent::Media {
            kind, mime, data, ..
        } => Some(SessionUpdate::AgentMessageChunk(MessageChunk {
            content: media_block(*kind, mime, data),
            meta: None,
        })),
        LoopEvent::ToolCallArgsDelta {
            id,
            name,
            input_partial,
        }
        | LoopEvent::ToolCallStart {
            id,
            name,
            input_partial,
        } => streamed_call(seen, id, name, input_partial),
        LoopEvent::ToolCallEdited { id, input } => {
            if let Some(call) = seen.get_mut(&id.to_string()) {
                call.input = input.clone();
            }
            Some(SessionUpdate::ToolCallUpdate(ToolCallUpdate {
                tool_call_id: id.to_string(),
                raw_input: Some(input.clone()),
                ..ToolCallUpdate::default()
            }))
        }
        LoopEvent::ToolExecutionStart { id } => {
            Some(SessionUpdate::ToolCallUpdate(ToolCallUpdate {
                tool_call_id: id.to_string(),
                status: Some(ToolCallStatus::InProgress),
                // The complete input, so a client showing the call as it
                // runs can name what is running. The streamed updates
                // before this carried only fragments.
                raw_input: seen.get(&id.to_string()).map(|call| call.input.clone()),
                ..ToolCallUpdate::default()
            }))
        }
        LoopEvent::ToolUpdate { id, update } => {
            Some(SessionUpdate::ToolCallUpdate(ToolCallUpdate {
                tool_call_id: id.to_string(),
                content: Some(vec![text_content(update.content.clone())]),
                ..ToolCallUpdate::default()
            }))
        }
        LoopEvent::ToolCallEnd { id, output } => Some(ended_call(seen, id, output)),
        LoopEvent::TurnStarted { .. } => Some(SessionUpdate::Turn(TurnUpdate {
            phase: TurnPhase::Start,
            reason: None,
            at: None,
            took_ms: None,
            turn: None,
        })),
        LoopEvent::TurnEnded { had_tool_calls, .. } => Some(SessionUpdate::Turn(TurnUpdate {
            phase: TurnPhase::End,
            reason: Some(turn_reason(*had_tool_calls)),
            at: None,
            took_ms: None,
            turn: None,
        })),
        LoopEvent::ProviderRetry {
            attempt,
            max_attempts,
            wait_secs,
            wait_ms,
            error,
            ..
        } => {
            let wait_text = if *wait_ms < 1000 {
                format!("{wait_ms}ms")
            } else {
                format!("{wait_secs}s")
            };
            let text = format!(
                "provider error ({error}); retrying {attempt}/{max_attempts} in {wait_text}"
            );
            Some(notice_update(NoticeLevel::Info, text, false))
        }
        LoopEvent::Error {
            kind: LoopError::Cancelled,
        } => Some(notice_update(
            NoticeLevel::Info,
            "Interrupted".to_owned(),
            false,
        )),
        LoopEvent::Error { kind } => {
            Some(notice_update(NoticeLevel::Error, kind.to_string(), false))
        }
        _ => None,
    }
}

/// The update that ends the call `id` with its result.
fn ended_call(
    seen: &HashMap<String, SeenCall>,
    id: &ToolCallId,
    output: &ToolOutput,
) -> SessionUpdate {
    let mut content = vec![text_content(output.text.clone())];
    content.extend(output.media.iter().map(tool_media_content));
    if !output.is_error
        && let Some(call) = seen.get(&id.to_string())
    {
        content.extend(diff_contents(&call.name, &call.input));
    }
    SessionUpdate::ToolCallUpdate(ToolCallUpdate {
        tool_call_id: id.to_string(),
        status: Some(if output.is_error {
            ToolCallStatus::Failed
        } else {
            ToolCallStatus::Completed
        }),
        content: Some(content),
        raw_output: output.structured.clone(),
        ..ToolCallUpdate::default()
    })
}

/// The `aborted` phase update that closes a compaction whose
/// summarizer failed.
fn compaction_aborted() -> SessionUpdate {
    SessionUpdate::Compaction(CompactionUpdate {
        phase: CompactionPhase::Aborted,
        kept: None,
        summarized: None,
        before: None,
        after: None,
        summary: None,
    })
}

/// The update a streamed tool call input sends: `tool_call` on the
/// first sighting, then a `tool_call_update` when the input changed,
/// carrying the swarm meta only when it differs from the one last sent.
fn streamed_call(
    seen: &mut HashMap<String, SeenCall>,
    id: &ToolCallId,
    name: &str,
    input_partial: &serde_json::Value,
) -> Option<SessionUpdate> {
    let key = id.to_string();
    let last = seen.get(&key);
    if last.is_some_and(|last| last.input == *input_partial) {
        return None;
    }
    let sent = last.and_then(|last| last.meta.clone());
    let meta = swarm_meta(name, input_partial).filter(|meta| sent.as_ref() != Some(meta));
    let first = seen
        .insert(
            key,
            SeenCall {
                name: name.to_owned(),
                input: input_partial.clone(),
                meta: meta.clone().or(sent),
            },
        )
        .is_none();
    Some(if first {
        SessionUpdate::ToolCall(ToolCall {
            tool_call_id: id.to_string(),
            title: tool_title(name),
            name: Some(name.to_owned()),
            locations: None,
            kind: tool_kind(name),
            status: ToolCallStatus::Pending,
            content: Vec::new(),
            raw_input: Some(input_partial.clone()),
            raw_output: None,
            meta,
        })
    } else {
        SessionUpdate::ToolCallUpdate(ToolCallUpdate {
            tool_call_id: id.to_string(),
            raw_input: Some(input_partial.clone()),
            meta,
            ..ToolCallUpdate::default()
        })
    })
}

/// What a tool call announced so far: the tool it calls, its input as
/// last streamed and the swarm meta last sent for it.
#[derive(Debug, Clone)]
pub(super) struct SeenCall {
    pub(super) name: String,
    pub(super) input: serde_json::Value,
    meta: Option<ToolCallMeta>,
}

/// The `diff` content a finished `edit` or `write` call carries, read
/// from its own input: one diff per text replacement, and the whole new
/// file for a write. A line-range change names no old text, so it
/// carries none rather than a diff that would read as a new file.
fn diff_contents(name: &str, input: &serde_json::Value) -> Vec<ToolCallContent> {
    let Some(path) = input["path"].as_str() else {
        return Vec::new();
    };
    match name {
        "write" => input["content"]
            .as_str()
            .map(|content| {
                ToolCallContent::Diff(DiffContent {
                    path: path.to_owned(),
                    old_text: None,
                    new_text: content.to_owned(),
                })
            })
            .into_iter()
            .collect(),
        "edit" => {
            let changes = match input["changes"].as_array() {
                Some(changes) => changes.iter().collect(),
                None => vec![input],
            };
            changes
                .into_iter()
                .filter_map(|change| {
                    let old = change["old_str"].as_str()?;
                    let new = change["new_str"].as_str()?;
                    Some(ToolCallContent::Diff(DiffContent {
                        path: path.to_owned(),
                        old_text: Some(old.to_owned()),
                        new_text: new.to_owned(),
                    }))
                })
                .collect()
        }
        _ => Vec::new(),
    }
}

/// The turn-end reason for whether the model requested tool calls.
fn turn_reason(had_tool_calls: bool) -> TurnReason {
    if had_tool_calls {
        TurnReason::ToolCalls
    } else {
        TurnReason::NoToolCalls
    }
}

/// The `_meta.kage.swarm` of a `swarm` call whose input names its
/// members: one entry per item plus one per resumed child. `None` for
/// any other tool, and for a `swarm` input that has not streamed
/// whole yet, so a later update carries the meta instead.
fn swarm_meta(name: &str, input: &serde_json::Value) -> Option<ToolCallMeta> {
    if name != "swarm" {
        return None;
    }
    let mut members = Vec::new();
    if let Some(items) = input["items"].as_array() {
        members.extend(
            items
                .iter()
                .filter_map(|item| item.as_str())
                .map(str::to_owned),
        );
    }
    if let Some(resume) = input["resume"].as_object() {
        members.extend(resume.keys().cloned());
    }
    if members.is_empty() {
        return None;
    }
    Some(ToolCallMeta {
        kage: KageMeta {
            swarm: Some(SwarmMeta {
                members,
                template: input["prompt_template"].as_str().map(str::to_owned),
            }),
            ..KageMeta::default()
        },
    })
}

/// The `plan` update a completed `todo_list` write carries: one entry
/// per todo, with the plan 019 `_meta.kage` fields when supplied. The
/// write is what returns the list as structured output, so a read-only
/// call, which has none, sends no plan.
fn todo_plan(output: &ToolOutput) -> Option<SessionUpdate> {
    let todos = output.structured.as_ref()?.as_array()?;
    Some(SessionUpdate::Plan(Plan {
        entries: todos.iter().map(todo_plan_entry).collect(),
    }))
}

/// One ACP plan entry for one todo: the title as content, the status
/// mapped (`done` becomes `completed`), and `id`, `owner` and
/// `blockedBy` under `_meta.kage` when the model supplied them.
fn todo_plan_entry(todo: &serde_json::Value) -> serde_json::Value {
    let status = match todo["status"].as_str() {
        Some("in_progress") => "in_progress",
        Some("done") => "completed",
        _ => "pending",
    };
    let mut entry = serde_json::json!({
        "content": todo["title"].as_str().unwrap_or_default(),
        "priority": "medium",
        "status": status,
    });
    let mut kage = serde_json::Map::new();
    for field in ["id", "owner", "blockedBy"] {
        if let Some(value) = todo.get(field) {
            kage.insert(field.to_owned(), value.clone());
        }
    }
    if !kage.is_empty() {
        entry["_meta"] = serde_json::json!({ "kage": kage });
    }
    entry
}

/// The `_kage/notice` carrying an engine notice, with its tone from
/// the notice level.
pub(super) fn notice_update(level: NoticeLevel, text: String, transient: bool) -> SessionUpdate {
    SessionUpdate::Notice(NoticeUpdate {
        tone: match level {
            NoticeLevel::Info => NoticeTone::Info,
            NoticeLevel::Success => NoticeTone::Success,
            NoticeLevel::Warning => NoticeTone::Warn,
            NoticeLevel::Error => NoticeTone::Error,
        },
        text,
        transient,
        kind: None,
    })
}

/// Whether the agent of `node` is queued or running.
fn is_live(node: &kage_core::protocol::AgentNode) -> bool {
    matches!(
        node.state,
        kage_core::protocol::AgentState::Queued | kage_core::protocol::AgentState::Running
    )
}

/// The `usage_update` for `usage`, or `None` while the context window is
/// unknown. Known zero costs are included; an unpriced total without
/// a known subtotal omits cost. Token totals ride under `_meta.kage`.
pub(super) fn usage_update(usage: &Usage) -> Option<SessionUpdate> {
    if usage.context_window == 0 {
        return None;
    }
    let known = usage.cost_status != kage_core::CostStatus::Incomplete;
    let cost = (usage.cost > 0.0 || known).then(|| Cost {
        amount: usage.cost,
        currency: "USD".to_owned(),
    });
    let tokens = UsageTokens {
        input: usage.total.input,
        output: usage.total.output,
        cache_read: usage.total.cache_read,
        cache_write: usage.total.cache_write,
        cost_status: wire_cost_status(usage.cost_status),
        context_estimated: usage.context_estimated,
    };
    Some(SessionUpdate::UsageUpdate(UsageUpdate {
        used: usage.context_used,
        size: usage.context_window,
        cost,
        meta: Some(UsageMeta { kage: Some(tokens) }),
    }))
}

pub(super) fn wire_cost_status(status: kage_core::CostStatus) -> kage_acp::acp::CostStatus {
    match status {
        kage_core::CostStatus::Recorded => kage_acp::acp::CostStatus::Recorded,
        kage_core::CostStatus::Estimated => kage_acp::acp::CostStatus::Estimated,
        kage_core::CostStatus::Incomplete => kage_acp::acp::CostStatus::Incomplete,
    }
}

pub(super) fn text_content(text: String) -> ToolCallContent {
    ToolCallContent::Content(MessageChunk {
        content: ContentBlock::text(text),
        meta: None,
    })
}

/// The title a client shows for tool `name`: `server.tool` for an MCP
/// tool, as the TUI shows it, else the name.
pub(super) fn tool_title(name: &str) -> String {
    match name.split_once("__") {
        Some((server, tool)) if !server.is_empty() && !tool.is_empty() => {
            format!("{server}.{tool}")
        }
        _ => name.to_owned(),
    }
}

/// ACP kind hint for a built-in tool name.
pub(super) fn tool_kind(name: &str) -> ToolKind {
    match name {
        "read" | "ls" => ToolKind::Read,
        "grep" | "find" | "web_search" => ToolKind::Search,
        "write" | "edit" => ToolKind::Edit,
        "shell" => ToolKind::Execute,
        "web_fetch" => ToolKind::Fetch,
        _ => ToolKind::Other,
    }
}

/// What a subagent update reports of `node`'s use: its token totals,
/// cost and the time it ran so far. `None` before it used anything.
pub(super) fn agent_usage(node: &AgentNode) -> Option<SubagentUsage> {
    let usage = &node.usage;
    let took = node.elapsed();
    if usage.total == TokenUsage::default() && took.is_none() {
        return None;
    }
    Some(SubagentUsage {
        input: usage.total.input,
        output: usage.total.output,
        cache_read: usage.total.cache_read,
        cache_write: usage.total.cache_write,
        cost: usage.cost,
        cost_status: wire_cost_status(usage.cost_status),
        run_ms: took.map(|took| u64::try_from(took.as_millis()).unwrap_or(u64::MAX)),
    })
}

/// The model a subagent update reports of `node`, once known.
pub(super) fn agent_model(node: &AgentNode) -> Option<String> {
    (!node.model.is_empty()).then(|| node.model.clone())
}

/// The thinking level a subagent update reports of `node`, once known.
pub(super) fn agent_thinking(node: &AgentNode) -> Option<String> {
    node.thinking.map(|level| level.as_str().to_owned())
}

/// A tool's image (or audio) as content of its `tool_call_update`.
fn tool_media_content(media: &kage_core::ToolMedia) -> ToolCallContent {
    let kind = kage_core::Modality::of_mime(&media.mime).unwrap_or(kage_core::Modality::Image);
    ToolCallContent::Content(MessageChunk {
        content: media_block(kind, &media.mime, &media.data),
        meta: None,
    })
}

/// The ACP block that carries media a model produced: `image` or
/// `audio` with its bytes, or a line naming a kind ACP has no block for.
fn media_block(kind: kage_core::Modality, mime: &str, data: &str) -> ContentBlock {
    let blob = || BlobContent {
        data: data.to_owned(),
        mime_type: mime.to_owned(),
        uri: None,
    };
    match kind {
        kage_core::Modality::Image => ContentBlock::Image(blob()),
        kage_core::Modality::Audio => ContentBlock::Audio(blob()),
        other => ContentBlock::text(format!("[{} output: {mime}]", other.as_str())),
    }
}

#[cfg(test)]
pub(super) mod tests {
    use super::*;
    use kage_core::agent_report::AgentReport;

    /// A bridge whose one session keeps its updates in `held` instead of
    /// sending them.
    pub(in crate::rpc) fn held_bridge() -> (crate::engine::Engine, Bridge, SessionId) {
        let engine = crate::engine::Engine::start(Arc::default());
        let commander = engine.commander();
        let (peer, _, _) = kage_jsonrpc::connect(std::io::empty(), std::io::sink());
        let session = SessionId::new();
        let bridge = Bridge {
            peer: peer.into(),
            live: Arc::new(Mutex::new(Live::new(commander.clone()))),
            commander,
            connection: 0,
            ids: Arc::default(),
            waiters: Waiters::default(),
            deferred: Deferred::default(),
            models: Arc::default(),
            shown: ShownBySession::default(),
            aliases: Arc::default(),
            seen: HashMap::new(),
            attempts: HashMap::new(),
            attempt_output: Arc::default(),
            stops: HashMap::new(),
            tree: AgentTree::default(),
            subagents: Arc::default(),
            kage_client: Arc::default(),
            history_window: Arc::default(),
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
            held: Held::default(),
            approving: HashMap::new(),
            asks: AskSet::default(),
            seeds: Arc::default(),
            closed: Arc::default(),
        };
        lock(&bridge.ids).insert(session.to_string(), session);
        lock(&bridge.held).insert(session, HeldUpdates::default());
        (engine, bridge, session)
    }

    #[test]
    fn host_notice_events_forward_transience_and_tone() {
        let (_engine, mut bridge, session) = held_bridge();
        for transient in [false, true] {
            for (level, tone) in [
                (NoticeLevel::Info, NoticeTone::Info),
                (NoticeLevel::Warning, NoticeTone::Warn),
                (NoticeLevel::Error, NoticeTone::Error),
                (NoticeLevel::Success, NoticeTone::Success),
            ] {
                let text = "complete host message\nsecond line".to_owned();
                bridge.handle(&Envelope {
                    session,
                    seq: 0,
                    event: HostEvent::Notice {
                        level,
                        text: text.clone(),
                        transient,
                    }
                    .into(),
                });
                let mut held = lock(&bridge.held);
                let updates = &mut held.get_mut(&session).unwrap().updates;
                assert_eq!(updates.len(), 1);
                assert_eq!(
                    updates.pop().unwrap(),
                    SessionUpdate::Notice(NoticeUpdate {
                        tone,
                        text,
                        transient,
                        kind: None,
                    })
                );
            }
        }
    }

    #[test]
    fn loop_error_and_retry_notices_remain_contextual() {
        for event in [
            LoopEvent::Error {
                kind: LoopError::RateLimited {
                    message: "busy".into(),
                    retry_after_secs: None,
                },
            },
            LoopEvent::ProviderRetry {
                attempt: 1,
                max_attempts: 3,
                wait_secs: 0,
                wait_ms: 250,
                requested_secs: None,
                error: "busy".into(),
            },
        ] {
            let Some(SessionUpdate::Notice(notice)) = to_update(&mut HashMap::new(), &event) else {
                panic!("expected contextual notice");
            };
            assert!(!notice.transient);
        }
    }

    /// One `<agent>` report element with a parseable header.
    fn report(name: &str, session: &str, body: &str) -> String {
        format!(
            "<agent name=\"{name}\" session=\"{session}\" state=\"completed\">\n{body}\n</agent>"
        )
    }

    #[test]
    fn agent_part_survives_prose_between_agent_elements() {
        let first = report("alpha", "01ARZ3NDEKTSV4RRFFQ69G5FAV", "first body");
        let second = report("beta", "01ARZ3NDEKTSV4RRFFQ69G5FAW", "second body");

        let burst = format!("{first}\nwords between\n{second}");
        let part = agent_part(&burst).expect("no part");
        assert!(part.starts_with("<agent "), "{part}");
        assert!(part.contains("words between"), "{part}");
        assert_eq!(AgentReport::all_in(part).len(), 2);

        let clean = format!("{first}\n\n{second}");
        let part = agent_part(&clean).expect("no part");
        assert_eq!(part, clean);
        assert_eq!(AgentReport::all_in(part).len(), 2);

        let steered = format!("make it so\n{clean}");
        let part = agent_part(&steered).expect("no part");
        assert!(part.starts_with("<agent "), "{part}");
        assert!(!part.contains("make it so"), "{part}");
        assert_eq!(AgentReport::all_in(part).len(), 2);

        assert!(agent_part("plain words with no agent elements").is_none());
    }

    #[test]
    fn first_agent_element_prefers_the_earliest_line_start() {
        let first = "<message id=\"m1\">hi</message>\n<agent id=\"a1\">x</agent>";
        assert_eq!(first_agent_element(first), Some(0));

        let text = "say <agent x>\n<agent y>";
        let at = first_agent_element(text).expect("no element");
        assert_eq!(&text[at..], "<agent y>");

        assert_eq!(first_agent_element("mid <agent x> line"), None);
        assert_eq!(first_agent_element("plain words"), None);
    }

    #[test]
    fn agent_part_keeps_a_message_before_an_agent_that_does_not_parse() {
        let mail =
            "<message from=\"kage\" session=\"01ARZ3NDEKTSV4RRFFQ69G5FAV\">\nhello\n</message>";
        let broken = "<agent name=\"x\" session=\"bad\" state=\"completed\">\nbody\n</agent>";
        let text = format!("{mail}\n{broken}");
        let part = agent_part(&text).expect("no part");
        assert!(part.starts_with("<message "), "{part}");
        assert!(part.contains("hello"), "{part}");
        assert!(part.contains("body"), "{part}");
    }

    #[test]
    fn tool_media_content_sends_audio_and_image_blocks() {
        let audio = tool_media_content(&kage_core::ToolMedia {
            mime: "audio/mpeg".into(),
            data: "SUQz".into(),
        });
        let ToolCallContent::Content(chunk) = audio else {
            panic!("expected content: {audio:?}");
        };
        assert_eq!(
            chunk.content,
            ContentBlock::Audio(BlobContent {
                data: "SUQz".into(),
                mime_type: "audio/mpeg".into(),
                uri: None,
            })
        );

        let image = tool_media_content(&kage_core::ToolMedia {
            mime: "image/png".into(),
            data: "iVBO".into(),
        });
        let ToolCallContent::Content(chunk) = image else {
            panic!("expected content: {image:?}");
        };
        assert_eq!(
            chunk.content,
            ContentBlock::Image(BlobContent {
                data: "iVBO".into(),
                mime_type: "image/png".into(),
                uri: None,
            })
        );
    }
}
