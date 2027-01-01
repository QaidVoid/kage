//! One agent run on its own thread.

use std::collections::{BTreeMap, HashMap, VecDeque};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, mpsc};
use std::thread;
use std::time::{Duration, Instant};

use crossbeam_channel::select_biased;
use kage_core::agent_report::AgentLimit;

use kage_core::permissions::PermissionAction;
use kage_core::protocol::{HostEvent, McpServerInfo, NoticeLevel, RunOutcome, Usage};
use kage_core::sync::lock;
use kage_core::{
    CancelFlag, Content, CostStatus, LoopError, LoopEvent, Message, MessageId, ModelCost,
    SessionId, ThinkingLevel, TokenCost, TokenUsage, ToolOutput,
};
use kage_loop::{AgentContext, Hooks, LoopConfig};
use kage_mcp::expand::ExpandError;
use kage_mcp::{McpConnection, McpManager};
use kage_plugin::session_plugins::SessionPlugins;
use kage_provider::Provider;
use kage_tools::ToolRegistry;

use super::Input;
use super::bus::Bus;
use super::checkpoints::Turn;
use super::mcp::{McpDone, ToolDelta};
use super::numbers::SharedNumbers;
use super::recorder::Recorder;
use super::tool_calls::GatedCalls;
use super::worktree::Worktree;
use crate::permissions::PermissionGate;
use crate::plugins::{PluginEventHooks, ReplyFacts, forward_event};

/// Prompts submitted while a run is in flight, delivered at the next
/// turn boundary. Full prompt content, images included.
pub(super) type Steering = Arc<Mutex<VecDeque<Vec<Content>>>>;

/// Agent reports waiting for the next steering poll, joined into one
/// text message.
pub(super) type Inbox = Arc<Mutex<VecDeque<String>>>;

/// Told to an agent at its turn limit, which then has one more turn.
const TURN_LIMIT_WARNING: &str =
    "Turn limit reached. Do not call more tools. Reply now with what you have and what is left.";

/// Bounds on an agent's run. A main session's runs have none.
#[derive(Default)]
pub(super) struct Limits {
    /// Turns with tool calls the run may take before its warning turn.
    pub max_turns: Option<u32>,
    /// How long the run may take before it is cancelled.
    pub timeout: Option<Duration>,
    /// The token budget the run counts against.
    pub budget: Option<Budget>,
}

/// A share of the agent budget of one main session.
pub(super) struct Budget {
    pub spend: Arc<Spend>,
    /// Tokens the agents may use between two user prompts.
    pub tokens: u64,
    /// The main session the agents hang under.
    pub root: SessionId,
}

/// What the agents of one main session used since its last user
/// prompt.
#[derive(Debug, Default)]
pub(super) struct Spend {
    tokens: AtomicU64,
    spent: AtomicBool,
}

impl Spend {
    /// Whether the agents used their budget.
    pub(super) fn is_spent(&self) -> bool {
        self.spent.load(Ordering::Relaxed)
    }

    /// Start counting again, at a user prompt.
    pub(super) fn reset(&self) {
        self.tokens.store(0, Ordering::Relaxed);
        self.spent.store(false, Ordering::Relaxed);
    }
}

impl Budget {
    /// Count `tokens` more. True only for the call that crosses the
    /// budget.
    fn add(&self, tokens: u64) -> bool {
        let used = self.spend.tokens.fetch_add(tokens, Ordering::Relaxed) + tokens;
        used >= self.tokens && !self.spend.spent.swap(true, Ordering::Relaxed)
    }
}

/// What a run does.
pub(super) enum Work {
    /// Answer a user prompt.
    Prompt(Message),
    /// Summarize older turns now.
    Compact,
}

impl Work {
    /// The prompt it answers.
    pub(super) fn prompt(&self) -> Option<MessageId> {
        match self {
            Self::Prompt(prompt) => Some(prompt.id),
            Self::Compact => None,
        }
    }
}

/// The session's MCP servers, lent to a run so their restarts and list
/// reloads happen on the run thread. The run hands the manager back in
/// [`McpDone`] before the loop starts.
pub(super) struct McpLease {
    pub manager: McpManager,
    /// Servers to restart first.
    pub restarts: Vec<String>,
    /// The configured servers to bring the manager in line with first.
    pub specs: Option<kage_core::config::McpConfig>,
}

/// The live connections, the catalog that expansion reads, and the live
/// server names a refresh hands back.
type McpRefresh = (
    Vec<(String, Arc<McpConnection>)>,
    Vec<McpServerInfo>,
    Vec<String>,
);

impl McpLease {
    /// Apply the restarts and announced list changes to `tools`, hand the
    /// manager back to the dispatcher, and return the live connections,
    /// the catalog that expansion reads, and the live server names.
    fn refresh(
        self,
        session: SessionId,
        bus: &Bus,
        tools: &mut ToolRegistry,
        done: &mpsc::Sender<Input>,
    ) -> McpRefresh {
        let Self {
            mut manager,
            restarts,
            specs,
        } = self;
        let before = tools.clone();
        let catalog =
            super::mcp::refresh_mcp(bus, session, &mut manager, &restarts, specs.as_ref(), tools);
        let clients = manager.clients();
        let servers = manager.server_names().map(str::to_owned).collect();
        let _ = done.send(Input::McpDone(Box::new(McpDone {
            session,
            manager,
            tools: ToolDelta::between(&before, tools),
            idle: None,
        })));
        (clients, catalog, servers)
    }
}

/// Everything one run needs. The run owns the context and recorder until
/// it hands them back in [`Finished`].
pub(super) struct Run {
    pub session: SessionId,
    pub work: Work,
    pub provider: Arc<dyn Provider>,
    pub tools: ToolRegistry,
    pub cx: AgentContext,
    pub recorder: Option<Recorder>,
    pub usage: Usage,
    /// The same totals and more, for plugins to read during the run.
    pub numbers: SharedNumbers,
    pub loop_cfg: LoopConfig,
    pub cancel: CancelFlag,
    pub gate: PermissionGate,
    pub steering: Steering,
    pub inbox: Inbox,
    pub plugins: Option<Arc<dyn SessionPlugins>>,
    pub mcp: Option<McpLease>,
    pub bus: Arc<Bus>,
    pub limits: Limits,
    /// A worktree agent's checkout, checkpointed when the run ends.
    pub worktree: Option<Arc<Worktree>>,
    /// The snapshots of the files the run changes.
    pub checkpoint: Option<Arc<Turn>>,
}

/// State a finished run returns to its session. The dispatcher publishes
/// `RunEnded` once the session is idle again, so a client reacting to it
/// never finds the session busy.
pub(super) struct Finished {
    pub session: SessionId,
    pub cx: AgentContext,
    pub recorder: Option<Recorder>,
    pub usage: Usage,
    pub outcome: RunOutcome,
    /// Wall-clock time the run was in flight, matching the run span
    /// the clients see between `RunStarted` and `RunEnded`.
    pub run_time: Duration,
    /// The turn limit or the timeout, when one ended the run.
    pub limit: Option<AgentLimit>,
    /// Where a worktree agent's work is now.
    pub note: Option<String>,
}

impl Run {
    pub(super) fn spawn(mut self, done: mpsc::Sender<Input>) {
        let (ended, timed_out) = match self.limits.timeout {
            Some(limit) => {
                let (ended, timed_out) = watch_time(limit, self.cancel.clone());
                (Some(ended), Some(timed_out))
            }
            None => (None, None),
        };
        lock(&self.numbers).usage = self.usage;
        let worktree = self.worktree.clone();
        let session = self.session;
        let prompt = self.work.prompt();
        thread::spawn(move || {
            let started_at = Instant::now();
            let mut finished = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                kage_plugin::Invocation::run(session, prompt).scope(|| self.execute(&done))
            }))
            .unwrap_or_else(|payload| self.panicked(session, started_at, payload.as_ref()));
            drop(ended);
            if let Some(warning) = self.checkpoint.take().and_then(|turn| turn.finish()) {
                notice(&self.bus, session, warning);
            }
            finished.note = worktree.map(|w| {
                std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| w.checkpoint()))
                    .unwrap_or_else(|_| {
                        w.preserve();
                        format!(
                            "Worktree: the checkout holding {} was kept after its checkpoint panicked",
                            w.workdir().display()
                        )
                    })
            });
            if finished.outcome == RunOutcome::Cancelled
                && timed_out.is_some_and(|flag| flag.load(Ordering::Relaxed))
            {
                finished.limit = Some(AgentLimit::Time);
            }
            let _ = done.send(Input::Finished(Box::new(finished)));
        });
    }

    /// The terminal state of a run that unwound, carrying whatever
    /// context the run had reached so the session is idle again.
    fn panicked(
        &mut self,
        session: SessionId,
        started_at: Instant,
        payload: &(dyn std::any::Any + Send),
    ) -> Finished {
        let error = LoopError::Other {
            message: format!("run panicked: {}", panic_text(payload)),
        };
        self.bus.publish(
            session,
            LoopEvent::Error {
                kind: error.clone(),
            },
        );
        Finished {
            session,
            cx: std::mem::take(&mut self.cx),
            recorder: self.recorder.take(),
            usage: self.usage,
            outcome: RunOutcome::Failed { error },
            run_time: started_at.elapsed(),
            limit: None,
            note: None,
        }
    }

    #[expect(
        clippy::too_many_lines,
        reason = "one run reads top to bottom: setup, prompt, loop, finish"
    )]
    fn execute(&mut self, done: &mpsc::Sender<Input>) -> Finished {
        let session = self.session;
        let work = std::mem::replace(&mut self.work, Work::Compact);
        let (clients, catalog) = match self.mcp.take() {
            Some(lease) => {
                let (clients, catalog, servers) =
                    lease.refresh(session, &self.bus, &mut self.tools, done);
                self.gate.set_mcp_servers(servers);
                (clients, catalog)
            }
            None => (Vec::new(), Vec::new()),
        };
        self.gate.set_risks(self.tools.risks());
        self.gate.set_aliases(self.tools.alias_map());
        self.tools.set_caller(Arc::new(GatedCalls::new(
            self.tools.clone(),
            self.gate.clone(),
        )));
        self.bus.publish(session, HostEvent::RunStarted);
        let started_at = Instant::now();
        let price = kage_provider::model_cost(self.provider.as_ref(), &self.cx.model);
        let model = format!("{}/{}", self.provider.metadata().id, self.cx.model);
        let mut tool_names = HashMap::new();
        let canonical = kage_core::canonical_model(&model);
        let effort = self.cx.reasoning.resolve(self.cx.thinking_level);
        let cache_ttl = self.provider.cache_ttl();
        let mut emit = |event: LoopEvent| {
            let amount = match &event {
                LoopEvent::MessageEnd { usage, .. } | LoopEvent::ExtraUsage { usage } => {
                    attempt_cost(usage, price)
                }
                _ => None,
            };
            let accounted = account(&mut self.usage, &event, amount);
            {
                let mut numbers = lock(&self.numbers);
                numbers.usage = self.usage;
                numbers.heard(&canonical, &event, cache_ttl);
            }
            if let Some(rt) = self.plugins.as_deref() {
                let reply = ReplyFacts {
                    model: &canonical,
                    effort: effort.map(ThinkingLevel::as_str),
                    cost: amount.map(|cost| cost.amount),
                };
                forward_event(rt, &event, &reply, &mut tool_names);
            }
            if let Some(rec) = self.recorder.as_mut() {
                let recorded = rec.observe(&event, &model, amount.map(|cost| cost.amount));
                super::report_write(&self.bus, session, recorded);
            }
            let attempt_usage = match &event {
                LoopEvent::MessageEnd { usage, .. } | LoopEvent::ExtraUsage { usage } => {
                    Some(*usage)
                }
                _ => None,
            };
            self.bus.publish(session, event);
            if accounted {
                self.bus
                    .publish(session, HostEvent::UsageUpdated { usage: self.usage });
            }
            if let Some(turn) = attempt_usage
                && let Some(budget) = &self.limits.budget
                && budget.add(turn.input + turn.output)
            {
                let _ = done.send(Input::BudgetSpent { root: budget.root });
            }
        };

        let turn_limited = Arc::new(AtomicBool::new(false));
        let base = RunHooks {
            session,
            bus: Arc::clone(&self.bus),
            checkpoint: self.checkpoint.clone(),
            gate: self.gate.clone(),
            steering: Arc::clone(&self.steering),
            inbox: Arc::clone(&self.inbox),
            turns: self.limits.max_turns.map(|max| TurnLimit {
                max,
                warning: None,
                warned: false,
                hit: Arc::clone(&turn_limited),
            }),
        };
        let mut hooks: Box<dyn Hooks> = match &self.plugins {
            Some(rt) => Box::new(PluginEventHooks::new(base, Arc::clone(rt))),
            None => Box::new(base),
        };
        let result = match work {
            Work::Prompt(prompt) => expand(&self.bus, session, prompt, &clients, &catalog)
                .and_then(|prompt| {
                    let first_text = crate::cli_loop_run::first_user_text(&prompt);
                    let message = Arc::new(prompt);
                    self.cx.history.push(Arc::clone(&message));
                    emit(LoopEvent::MessageAppended { message });
                    if let Some(rt) = self.plugins.as_deref() {
                        crate::plugins::dispatch_run_start(rt, &self.cx.system_prompt, &first_text);
                    }
                    let result = kage_loop::run(
                        self.provider.as_ref(),
                        &self.tools,
                        &mut self.cx,
                        self.loop_cfg,
                        hooks.as_mut(),
                        &self.cancel,
                        &mut emit,
                    );
                    if let Some(rt) = self.plugins.as_deref() {
                        crate::plugins::dispatch_run_end(rt, result.is_ok());
                    }
                    result
                }),
            Work::Compact => {
                match kage_loop::force_compact(
                    &mut self.cx,
                    self.provider.as_ref(),
                    &self.cancel,
                    hooks.as_mut(),
                    &mut emit,
                ) {
                    Ok(false) => {
                        notice(
                            &self.bus,
                            session,
                            "There is not enough history to compact yet.".to_owned(),
                        );
                        Ok(())
                    }
                    Ok(true) => Ok(()),
                    Err(LoopError::Cancelled) => Err(LoopError::Cancelled),
                    Err(kind) => {
                        emit(LoopEvent::Error { kind: kind.clone() });
                        Err(kind)
                    }
                }
            }
        };

        let outcome = match result {
            Ok(()) => RunOutcome::Completed,
            Err(LoopError::Cancelled) => RunOutcome::Cancelled,
            Err(error) => RunOutcome::Failed { error },
        };
        Finished {
            session,
            cx: std::mem::take(&mut self.cx),
            recorder: self.recorder.take(),
            usage: self.usage,
            outcome,
            run_time: started_at.elapsed(),
            limit: turn_limited
                .load(Ordering::Relaxed)
                .then_some(AgentLimit::Turns),
            note: None,
        }
    }
}

/// Text of a panic payload, for the failure a run reports after it
/// unwinds.
fn panic_text(payload: &(dyn std::any::Any + Send)) -> String {
    if let Some(text) = payload.downcast_ref::<&str>() {
        (*text).to_owned()
    } else if let Some(text) = payload.downcast_ref::<String>() {
        text.clone()
    } else {
        "non-string panic".to_owned()
    }
}

/// Cancel a run through `cancel` once `limit` passes, unless the
/// returned sender is dropped first, as the run does when it ends.
/// The flag tells whether the time ran out.
fn watch_time(
    limit: Duration,
    cancel: CancelFlag,
) -> (crossbeam_channel::Sender<()>, Arc<AtomicBool>) {
    let (ended, watch) = crossbeam_channel::bounded::<()>(0);
    let timed_out = Arc::new(AtomicBool::new(false));
    let flag = Arc::clone(&timed_out);
    thread::spawn(move || {
        select_biased! {
            recv(watch) -> _ => {}
            recv(crossbeam_channel::after(limit)) -> _ => {
                flag.store(true, Ordering::Relaxed);
                cancel.cancel();
            }
        }
    });
    (ended, timed_out)
}

/// `prompt` with its MCP prompt command and resource mentions expanded.
/// A failure is published as a notice and fails the run, as an invalid
/// prompt when the text itself is at fault.
fn expand(
    bus: &Bus,
    session: SessionId,
    mut prompt: Message,
    clients: &[(String, Arc<McpConnection>)],
    catalog: &[McpServerInfo],
) -> Result<Message, LoopError> {
    let content = std::mem::take(&mut prompt.content);
    match kage_mcp::expand::expand(content, clients, catalog) {
        Ok(content) => Ok(Message { content, ..prompt }),
        Err(err) => {
            let message = err.to_string();
            notice(bus, session, message.clone());
            Err(match err {
                ExpandError::MissingArgument { .. } | ExpandError::Placeholder { .. } => {
                    LoopError::InvalidPrompt { message }
                }
                _ => LoopError::Other { message },
            })
        }
    }
}

fn notice(bus: &Bus, session: SessionId, text: String) {
    bus.publish(
        session,
        HostEvent::Notice {
            level: NoticeLevel::Error,
            text,
            transient: false,
        },
    );
}

/// What a request the engine made for itself used, such as the one that
/// titles a session.
pub(super) struct Charge {
    model: String,
    usage: TokenUsage,
    cost: Option<AttemptCost>,
}

impl Charge {
    /// The charge for a request that used `usage` on `model` of `provider`.
    pub(super) fn new(provider: &dyn Provider, model: &str, usage: TokenUsage) -> Self {
        Self {
            model: format!("{}/{model}", provider.metadata().id),
            usage,
            cost: attempt_cost(&usage, kage_provider::model_cost(provider, model)),
        }
    }

    /// Adds the charge to the totals of its session and records it there.
    pub(super) fn settle(
        &self,
        totals: &mut Usage,
        numbers: &SharedNumbers,
        recorder: Option<&mut Recorder>,
    ) -> Result<(), kage_session::SessionError> {
        add_usage(totals, &self.usage, self.cost);
        lock(numbers).usage = *totals;
        let event = LoopEvent::ExtraUsage { usage: self.usage };
        recorder.map_or(Ok(()), |recorder| {
            recorder.observe(&event, &self.model, self.cost.map(|cost| cost.amount))
        })
    }
}

#[derive(Clone, Copy)]
struct AttemptCost {
    amount: f64,
    estimated: bool,
}

fn attempt_cost(usage: &TokenUsage, price: Option<ModelCost>) -> Option<AttemptCost> {
    let price = price?;
    let amount = TokenCost::from_usage(
        usage,
        price.input,
        price.output,
        price.cache_read,
        price.cache_write,
    )
    .total;
    (amount.is_finite() && amount >= 0.0).then_some(AttemptCost {
        amount,
        estimated: price.uses_cache_rate_fallback(usage),
    })
}

/// Bring `usage` up to date with `event`, whose tokens cost `amount`.
/// Whether the event changed it.
fn account(usage: &mut Usage, event: &LoopEvent, amount: Option<AttemptCost>) -> bool {
    match event {
        LoopEvent::MessageEnd { usage: turn, .. } => {
            usage.context_used = turn.input + turn.output + turn.cache_read + turn.cache_write;
            usage.context_estimated = false;
            add_usage(usage, turn, amount);
        }
        LoopEvent::ExtraUsage { usage: turn } => add_usage(usage, turn, amount),
        LoopEvent::Compaction { estimate, .. } if *estimate > 0 => {
            usage.context_used = *estimate;
            usage.context_estimated = true;
        }
        _ => return false,
    }
    true
}

/// Fold an attempt's usage and captured cost into the session totals
/// without changing the context estimate.
fn add_usage(usage: &mut Usage, turn: &TokenUsage, amount: Option<AttemptCost>) {
    let total = &mut usage.total;
    total.input += turn.input;
    total.output += turn.output;
    total.cache_read += turn.cache_read;
    total.cache_write += turn.cache_write;
    if let Some(cost) = amount {
        usage.cost += cost.amount;
        let status = if cost.estimated {
            CostStatus::Estimated
        } else {
            CostStatus::Recorded
        };
        usage.cost_status = usage.cost_status.merge(status);
    } else {
        usage.cost_status = usage.cost_status.merge(CostStatus::Incomplete);
    }
}

/// Control hooks every run starts from: the permission gate, the
/// session's steering queue, its inbox of agent reports and an agent's
/// turn limit.
struct RunHooks {
    session: SessionId,
    bus: Arc<Bus>,
    checkpoint: Option<Arc<Turn>>,
    gate: PermissionGate,
    steering: Steering,
    inbox: Inbox,
    turns: Option<TurnLimit>,
}

/// An agent run's turn limit: at the limit the agent is warned and gets
/// one more turn, and a further turn with tool calls ends the run.
struct TurnLimit {
    max: u32,
    /// The warning, until the next turn reads it.
    warning: Option<&'static str>,
    warned: bool,
    /// Set once the limit is reached, for the run's report.
    hit: Arc<AtomicBool>,
}

impl RunHooks {
    /// Every inbox entry, joined with blank lines, so a burst of
    /// reports lands in one message.
    fn drain_inbox(&self) -> Option<String> {
        let entries: Vec<String> = lock(&self.inbox).drain(..).collect();
        (!entries.is_empty()).then(|| entries.join("\n\n"))
    }
}

impl Hooks for RunHooks {
    fn read_rules(&self) -> BTreeMap<String, PermissionAction> {
        self.gate.read_rules()
    }

    fn before_tool_call(
        &mut self,
        id: &kage_core::ToolCallId,
        name: &str,
        input: &mut serde_json::Value,
    ) -> Option<ToolOutput> {
        let refused = self.gate.before_tool_call(id, name, input);
        if refused.is_none()
            && let Some(warning) = self.checkpoint.as_ref().and_then(|turn| turn.wait())
        {
            notice(&self.bus, self.session, warning);
        }
        refused
    }

    fn get_steering(&mut self) -> Option<Vec<Content>> {
        if let Some(warning) = self.turns.as_mut().and_then(|t| t.warning.take()) {
            return Some(vec![Content::Text {
                text: warning.to_owned(),
            }]);
        }
        lock(&self.steering)
            .pop_front()
            .or_else(|| self.drain_inbox().map(|text| vec![Content::Text { text }]))
    }

    fn should_stop_after_turn(&mut self, summary: &kage_loop::TurnSummary) -> bool {
        let Some(limit) = self.turns.as_mut() else {
            return false;
        };
        if !summary.had_tool_calls || summary.index + 1 < limit.max {
            return false;
        }
        limit.hit.store(true, Ordering::Relaxed);
        if limit.warned {
            return true;
        }
        limit.warned = true;
        limit.warning = Some(TURN_LIMIT_WARNING);
        false
    }

    fn get_followup(&mut self) -> Option<String> {
        self.drain_inbox()
    }
}

#[cfg(test)]
mod tests {
    use kage_core::StopReason;
    use kage_core::permissions::PermissionsConfig;
    use kage_core::protocol::Event;
    use kage_provider::ProviderEvent;
    use kage_provider::testing::MockProvider;

    use super::*;

    #[test]
    fn rejected_usage_preserves_estimates_and_counts_shared_budget_once() {
        let spend = Arc::new(Spend::default());
        let root = SessionId::new();
        let bus = Arc::new(Bus::new());
        let (events_tx, events) = mpsc::channel();
        bus.subscribe(Box::new(move |envelope| {
            events_tx.send(envelope.clone()).unwrap();
        }));
        let (done, inputs) = mpsc::channel();
        let mut usage = Usage {
            context_used: 57,
            context_estimated: true,
            ..Usage::default()
        };
        let (end, cut) = (StopReason::EndTurn, StopReason::MaxTokens);
        for (index, stop_reason) in [end, cut, end, end].into_iter().enumerate() {
            let valid = index == 2;
            let tokens = TokenUsage {
                input: 7,
                output: 3,
                cache_read: 11,
                cache_write: 13,
            };
            let delta = if valid {
                ProviderEvent::TextDelta { delta: "ok".into() }
            } else {
                ProviderEvent::ThinkingDelta {
                    delta: "thinking".into(),
                }
            };
            let mut run = Run {
                checkpoint: None,
                session: SessionId::new(),
                work: Work::Prompt(kage_provider::testing::user_msg("hi")),
                provider: Arc::new(MockProvider::replaying(vec![
                    Ok(ProviderEvent::MessageStart),
                    Ok(delta),
                    Ok(ProviderEvent::MessageEnd {
                        stop_reason,
                        usage: tokens,
                    }),
                ])),
                tools: ToolRegistry::new(),
                cx: AgentContext::new("m", ""),
                recorder: None,
                usage,
                loop_cfg: LoopConfig {
                    max_provider_retries: u32::from(stop_reason == StopReason::MaxTokens),
                    ..LoopConfig::default()
                },
                cancel: CancelFlag::new(),
                gate: PermissionGate::new(PermissionsConfig::default()),
                steering: Arc::new(Mutex::new(VecDeque::new())),
                inbox: Arc::new(Mutex::new(VecDeque::new())),
                plugins: None,
                mcp: None,
                bus: Arc::clone(&bus),
                limits: Limits {
                    budget: Some(Budget {
                        spend: Arc::clone(&spend),
                        tokens: 30,
                        root,
                    }),
                    ..Limits::default()
                },
                worktree: None,
                numbers: SharedNumbers::default(),
            };
            let finished = run.execute(&done);
            assert_eq!(finished.outcome == RunOutcome::Completed, valid);
            usage = finished.usage;
            assert_eq!(
                spend.tokens.load(Ordering::Relaxed),
                10 * (index as u64 + 1)
            );
            assert_eq!(spend.is_spent(), index >= 2);
            assert_eq!(usage.context_used, if index < 2 { 57 } else { 34 });
            assert_eq!(usage.context_estimated, index < 2);
            let updates: Vec<_> = events
                .try_iter()
                .filter_map(|envelope| match envelope.event {
                    Event::Host(HostEvent::UsageUpdated { usage }) => Some(usage),
                    _ => None,
                })
                .collect();
            assert_eq!(updates, [usage]);
            let notifications: Vec<_> = inputs.try_iter().collect();
            assert_eq!(notifications.len(), usize::from(index == 2));
            let of_root = |n: &Input| matches!(n, Input::BudgetSpent { root: id } if *id == root);
            assert!(notifications.iter().all(of_root));
        }
        assert_eq!(usage.total.input, 28);
        assert_eq!(usage.total.output, 12);
        assert_eq!(usage.total.cache_read, 44);
        assert_eq!(usage.total.cache_write, 52);
    }

    #[test]
    fn a_panicking_checkpoint_still_reports_the_run_and_keeps_the_checkout() {
        let dir = tempfile::tempdir().unwrap();
        let worktree = Arc::new(Worktree::panicking_checkpoint(dir.path().join("checkout")));
        let (done, inputs) = mpsc::channel();
        let run = Run {
            checkpoint: None,
            session: SessionId::new(),
            work: Work::Prompt(kage_provider::testing::user_msg("hi")),
            provider: Arc::new(MockProvider::replaying(vec![
                Ok(ProviderEvent::MessageStart),
                Ok(ProviderEvent::TextDelta { delta: "ok".into() }),
                Ok(ProviderEvent::MessageEnd {
                    stop_reason: StopReason::EndTurn,
                    usage: TokenUsage::default(),
                }),
            ])),
            tools: ToolRegistry::new(),
            cx: AgentContext::new("m", ""),
            recorder: None,
            usage: Usage::default(),
            numbers: SharedNumbers::default(),
            loop_cfg: LoopConfig::default(),
            cancel: CancelFlag::new(),
            gate: PermissionGate::new(PermissionsConfig::default()),
            steering: Arc::new(Mutex::new(VecDeque::new())),
            inbox: Arc::new(Mutex::new(VecDeque::new())),
            plugins: None,
            mcp: None,
            bus: Arc::new(Bus::new()),
            limits: Limits::default(),
            worktree: Some(Arc::clone(&worktree)),
        };
        run.spawn(done);
        let Input::Finished(finished) = inputs
            .recv_timeout(Duration::from_secs(5))
            .expect("no run result")
        else {
            panic!("expected a finished run");
        };
        assert_eq!(finished.outcome, RunOutcome::Completed);
        let note = finished.note.expect("a checkpoint note");
        assert!(note.contains("kept"), "{note}");
        assert!(
            worktree.is_kept(),
            "the checkout was not marked to survive the drop"
        );
    }
}
