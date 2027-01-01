//! The state a [`Client`](crate::Client) mirrors: the agent identity
//! and capabilities the handshake delivered, the open sessions with
//! their grouped transcripts, and the recorded-session directory.
//!
//! Every field is only ever written because a frame carried it, so a
//! view rendering this state shows exactly what the agent said and
//! nothing it did not.

use kage_core::protocol::FileChange;
use std::collections::BTreeMap;

use serde_json::Value;

use kage_acp_wire::{
    AgentCapabilities, BlobContent, ContentBlock, Cost, Implementation, McpServerStatus,
    PermissionOption, PermissionOptionKind, PromptRef, RunPhase, RunUpdate, SessionConfigOption,
    SessionInfo, StopReason, SubagentSessionCapabilities, SubagentState, SubagentSwarm, SwarmMeta,
    ToolCallContent, ToolCallLocation, ToolCallStatus, ToolCallUpdate, ToolKind, TurnFieldUpdate,
    TurnReason, UsageTokens,
};
use kage_core::display::Display;
use kage_core::protocol::TurnField;
use kage_core::user_text::Injected;

use crate::display::decode;
use crate::frame::RequestId;
use crate::paste::Paste;

/// What the client knows after the frames it handled.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct State {
    /// The negotiated protocol version, once `initialize` answered.
    pub protocol_version: Option<i64>,
    /// The agent's identity, once `initialize` answered.
    pub agent: Option<Implementation>,
    /// The agent's capabilities, once `initialize` answered.
    pub capabilities: Option<AgentCapabilities>,
    /// The directory a session opened with an empty `cwd` runs in, as
    /// a kage agent reported it at `initialize`.
    pub agent_cwd: Option<String>,
    /// The config options a new session opens with, as a kage agent
    /// reported them at `initialize` and with each list of its models.
    pub agent_defaults: Vec<kage_acp_wire::SessionConfigOption>,
    /// Whether the current host advertised external session creation.
    pub external_sessions: bool,
    /// Whether both peers agreed at `initialize` to exchange typed
    /// display details on tool content.
    pub display_details: bool,
    /// The sessions this connection holds or hears updates for, by id.
    pub sessions: BTreeMap<String, Session>,
    /// The recorded sessions a `session/list` answered with, in page
    /// order. A page whose entries are already listed replaces them.
    pub directory: Vec<SessionInfo>,
    /// The plugin UI of the project this connection attached to with
    /// `_kage/ui/attach`, as its snapshot and updates delivered it.
    pub plugin_ui: Option<PluginUi>,
    /// The `_kage/ui/dialog` requests the agent asked this connection
    /// and nobody answered yet, in arrival order. A plugin dialog is
    /// asked of the client running its command, attached or not.
    pub dialogs: Vec<DialogAsk>,
}

impl State {
    /// Whether the agent accepts a `session/prompt` marked
    /// [`kage_acp_wire::PromptDelivery::Steer`] while a run is in
    /// flight: only what `initialize` advertised.
    #[must_use]
    pub fn steer_available(&self) -> bool {
        self.capabilities.as_ref().is_some_and(|caps| caps.steer)
    }

    /// What `call`, one of this connection's tool calls, has to show, one
    /// entry per content block with text. The texts are those
    /// [`ToolCallItem::text`] joins. Details are present only when the
    /// peers had agreed to them before the content arrived and this build
    /// can read them.
    #[must_use]
    pub fn displays(&self, call: &ToolCallItem) -> Vec<Display> {
        call.content
            .iter()
            .filter_map(|content| decode(content, self.display_details))
            .collect()
    }

    /// The open or heard-from session `id`.
    #[must_use]
    pub fn session(&self, id: &str) -> Option<&Session> {
        self.sessions.get(id)
    }

    /// Stores the unsent prompt of `session_id`, replacing any earlier
    /// draft. A session the state has not heard of holds no draft, so
    /// the call reports false.
    pub fn set_draft(&mut self, session_id: &str, draft: Draft) -> bool {
        let Some(session) = self.sessions.get_mut(session_id) else {
            return false;
        };
        session.draft = Some(draft);
        true
    }

    /// The unsent prompt stored for `session_id`.
    #[must_use]
    pub fn draft(&self, session_id: &str) -> Option<&Draft> {
        self.sessions
            .get(session_id)
            .and_then(|session| session.draft.as_ref())
    }

    /// Every open permission ask with the session that holds it, in
    /// session id order, asks in arrival order within a session. The
    /// approval surface renders this queue; the asking session id
    /// travels with each ask so the card can name its context.
    #[must_use]
    pub fn open_asks(&self) -> Vec<(&str, &PermissionAsk)> {
        self.sessions
            .values()
            .flat_map(|session| {
                session
                    .permissions
                    .iter()
                    .map(move |ask| (session.id.as_str(), ask))
            })
            .collect()
    }

    /// How `session_id` presents itself on an approval: the subagent's
    /// name when another session announced it as a child, else the
    /// session title. `None` when the state knows neither, in which
    /// case the card names no byline rather than inventing one.
    #[must_use]
    pub fn asker_byline(&self, session_id: &str) -> Option<String> {
        for session in self.sessions.values() {
            if let Some(agent) = session.agents.get(session_id) {
                return Some(match &agent.name {
                    Some(name) => format!("sub agent \u{b7} {name}"),
                    None => "sub agent".to_owned(),
                });
            }
        }
        self.sessions
            .get(session_id)
            .and_then(|session| session.title.clone())
    }
}

/// The plugin UI a connection attached to, as the `_kage/ui` snapshot
/// and its updates delivered it. The keymap and the highlight table
/// stay as the wire carried them: their shape is the host's to
/// define, and a view reads them against the protocol document.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct PluginUi {
    /// The attachment's id, the request id of the `_kage/ui/attach`
    /// that filled this UI. Its updates carry the same id back.
    pub attach_id: u64,
    /// The project whose plugins declare this UI.
    pub cwd: String,
    /// Counts this connection's snapshot and updates: an update
    /// applies only on top of the snapshot or update one generation
    /// before it.
    pub generation: u64,
    /// Every key mapping, in table order, as the wire carried it.
    pub keymap: Vec<Value>,
    /// The keys of the desktop app, as the wire carried them.
    pub desktop_keymap: Vec<Value>,
    /// The highlight table, as the wire carried it.
    pub highlights: Value,
    /// Every engine and UI option by name, with its current value.
    pub options: BTreeMap<String, Value>,
    /// Where each option's value came from: `default`, `file`,
    /// `runtime` or `package`.
    pub option_sources: BTreeMap<String, String>,
    /// The commands plugins registered or override.
    pub commands: Vec<kage_acp_wire::UiCommand>,
    /// Status line entries plugins set, by key.
    pub status: BTreeMap<String, String>,
    /// The regions plugins lay out, by slot name, as the wire carried
    /// them.
    pub slots: BTreeMap<String, Value>,
    /// The block kinds plugins render.
    pub block_kinds: Vec<String>,
    /// Whether a plugin completes input, so a view asks before
    /// showing its own completions.
    pub autocomplete: bool,
    /// Whether a plugin watches terminal input, so a view asks before
    /// acting on a key.
    pub terminal_hooks: bool,
}

/// One open `_kage/ui/dialog`: a plugin asked this connection to show
/// it, and the answer travels back on `request_id` with
/// [`Client::reply_dialog`](crate::Client::reply_dialog).
#[derive(Debug, Clone, PartialEq)]
pub struct DialogAsk {
    /// The request the answer completes.
    pub request_id: RequestId,
    /// `ui.select`, `ui.confirm`, `ui.input` or `ui.editor`.
    pub kind: String,
    /// The fields the plugin passed, by name.
    pub payload: Value,
}

/// One session: a run the client is driving, a subagent it hears, or a
/// session it asked to open. Updates create a session entry the first
/// time they name it, so a subagent's transcript exists before and
/// without the client opening it.
// The flags each answer a different question (opened by the client,
// prompt unanswered, turn in flight, compaction in flight); a state
// machine would not hold, since they legitimately overlap.
#[allow(clippy::struct_excessive_bools)]
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Session {
    /// The id every frame about this session carries.
    pub id: String,
    /// Whether the client opened the session itself with `session/new`,
    /// `session/load` or `session/resume`, as opposed to hearing about
    /// it through updates alone.
    pub opened: bool,
    /// The session that announced this one as its subagent. A child
    /// session is reached through its parent, never listed on its own.
    pub parent: Option<String>,
    /// The working directory the session was opened with.
    pub cwd: Option<String>,
    /// The configured external ACP agent that owns this session. It takes
    /// prompts, cancellation and permission answers, but no kage model,
    /// mode, plan, fork or file changes.
    pub external_agent: Option<String>,
    /// The display title, as `session_info_update` last set it.
    pub title: Option<String>,
    /// ISO 8601 time of the last activity, as the agent reported it.
    pub updated_at: Option<String>,
    /// The grouped transcript so far, oldest first.
    pub items: Vec<TranscriptItem>,
    /// Context fill and cost, as `usage_update` last reported it.
    pub usage: Usage,
    /// The active mode id, as `current_mode_update` or the mode config
    /// option last reported it.
    pub mode: Option<String>,
    /// The session's config options, as the agent last reported them.
    pub config_options: Vec<SessionConfigOption>,
    /// The slash commands `available_commands_update` last listed.
    pub commands: Vec<Value>,
    /// Per-server MCP reachability, as `_kage/mcp_status` reported it.
    pub mcp: BTreeMap<String, McpServerStatus>,
    /// The permission asks waiting for a decision, oldest first.
    pub permissions: Vec<PermissionAsk>,
    /// Prompts held back because a run was in flight and the agent
    /// cannot steer, oldest first.
    pub queue: Vec<QueuedPrompt>,
    /// Steers sent to the run in flight that it did not read yet, oldest
    /// first. They join the transcript with its next turn.
    pub steers: Vec<PendingSteer>,
    /// Prompts a lost connection left without an answer.
    pub unconfirmed: Vec<Unconfirmed>,
    /// Whether a prompt the client sent is still unanswered.
    pub running: bool,
    /// Whether a `_kage/turn` started and has not ended yet.
    pub in_turn: bool,
    /// Whether a `_kage/run` started and has not ended yet, whichever
    /// client prompted it. A run spans every turn it takes.
    pub in_run: bool,
    /// What the run in flight received from the model so far, which
    /// [`Self::received`] counts in tokens.
    pub incoming: Option<Received>,
    /// The end of the last run, when it ended before any reply. It joins
    /// the transcript with the first field a package sets on it.
    pub unanswered: Option<TranscriptItem>,
    /// Whether the agent is summarizing older turns right now: a
    /// `_kage/compaction_started` opened and no `_kage/compaction`
    /// has closed it yet.
    pub compacting: bool,
    /// The subagents announced on this session, by session id.
    pub agents: BTreeMap<String, Subagent>,
    /// The plan entries the latest `plan` update carried.
    pub plan: Option<Vec<Value>>,
    /// Why the last answered prompt ended.
    pub last_stop: Option<StopReason>,
    /// The composer text the user typed here and has not sent, kept
    /// across switches away from the session.
    pub draft: Option<Draft>,
    /// Why the session is read-only here, as the agent's read-only notice
    /// put it: another kage process records it, so it takes no prompts.
    pub read_only: Option<String>,
    /// The cursor of the next older page of the transcript, which the
    /// load left out to open quickly, or `None` when `items` start at the
    /// session's start. [`crate::Client::load_older`] fetches that page.
    pub older: Option<u64>,
    /// How many items older pages put before the ones the load brought,
    /// so `index - prepended` names an item the same way before and after
    /// a page lands.
    pub prepended: usize,
    /// Whether [`crate::Client::unload`] dropped the transcript, which
    /// [`crate::Client::reload`] brings back. Updates still keep the rest
    /// of the session current, and the items they carry collect from
    /// empty, so a run streaming meanwhile shows whole until it ends and
    /// the latest window can come back.
    pub unloaded: bool,
}

impl Session {
    /// Whether a run is under way, whichever client started it.
    #[must_use]
    pub fn in_flight(&self) -> bool {
        self.running || self.in_run || self.in_turn
    }

    /// The tokens the run in flight received from the model so far, its
    /// thinking included, or `None` between runs and before the first one
    /// arrives. What still streams is estimated from its length until the
    /// provider reports the exact count.
    #[must_use]
    pub fn received(&self) -> Option<u64> {
        let output = self.usage.tokens.map(|tokens| tokens.output);
        let tokens = self.incoming.as_ref()?.tokens(output);
        (tokens > 0).then_some(tokens)
    }

    /// Takes a usage report. New output tokens settle the estimate of
    /// what the run in flight received.
    pub(crate) fn report_usage(&mut self, usage: Usage) {
        let output = |usage: &Usage| usage.tokens.map(|tokens| tokens.output);
        let before = output(&self.usage);
        self.usage = usage;
        if let (Some(incoming), Some(after)) = (&mut self.incoming, output(&self.usage))
            && before != Some(after)
        {
            incoming.count(after);
        }
    }

    /// Sets or removes a field of a turn. Returns whether the transcript
    /// has that turn.
    pub(crate) fn set_turn_field(&mut self, update: TurnFieldUpdate) -> bool {
        let unanswered = self.unanswered.take_if(|end| {
            matches!(end, TranscriptItem::TurnEnd { turn: Some(name), .. } if *name == update.turn)
        });
        self.items.extend(unanswered);
        let fields = self.items.iter_mut().rev().find_map(|item| match item {
            TranscriptItem::TurnEnd {
                turn: Some(name),
                fields,
                ..
            } if *name == update.turn => Some(fields),
            _ => None,
        });
        let field = TurnField {
            package: update.package,
            name: update.name,
            text: update.text,
        };
        fields.map(|fields| field.put(fields)).is_some()
    }

    /// Ends the calls that are still open once nothing works on the session,
    /// because a call that was stopped in the middle gets no result.
    pub(crate) fn end_calls(&mut self) {
        for item in &mut self.items {
            if let TranscriptItem::ToolCall(call) = item
                && matches!(
                    call.status,
                    ToolCallStatus::Pending | ToolCallStatus::InProgress
                )
            {
                call.status = ToolCallStatus::Failed;
            }
        }
    }

    /// Marks a `_kage/run` started or ended, which starts the count of
    /// what it received anew. An end names the turn it closes.
    pub(crate) fn mark_run(&mut self, run: RunUpdate) {
        let started = run.phase == RunPhase::Start;
        self.in_run = started;
        self.unanswered = None;
        if !started {
            self.end_calls();
        }
        if run.turn.is_some() {
            let since_prompt = self.items.iter_mut().rev();
            let end = since_prompt
                .take_while(|item| !matches!(item, TranscriptItem::User { .. }))
                .find_map(|item| match item {
                    TranscriptItem::TurnEnd { turn, .. } => Some(turn),
                    _ => None,
                });
            match end {
                Some(turn) => *turn = run.turn,
                None => {
                    self.unanswered = Some(TranscriptItem::TurnEnd {
                        reason: None,
                        at: run.at,
                        took_ms: run.took_ms,
                        turn: run.turn,
                        fields: Vec::new(),
                    });
                }
            }
        }
        let output = self.usage.tokens.map(|tokens| tokens.output);
        self.incoming = started.then(|| Received::since(output));
    }

    /// Puts the waiting steers into the transcript: the run reads them as
    /// its next turn starts.
    pub(crate) fn take_steers(&mut self) -> bool {
        let taken = !self.steers.is_empty();
        self.items
            .extend(self.steers.drain(..).map(|steer| TranscriptItem::User {
                content: crate::paste::shown(&steer.prompt),
                steered: true,
            }));
        taken
    }

    /// Takes back the newest steer with the text of `prompt` that the
    /// agent did not read. One that stood in the transcript already, since
    /// a turn started while it was under way, leaves it.
    pub(crate) fn withdraw_steer(&mut self, prompt: &[ContentBlock]) -> Option<Vec<ContentBlock>> {
        let text = first_text(prompt);
        let waiting = |steer: &PendingSteer| first_text(&steer.prompt) == text;
        if let Some(at) = self.steers.iter().rposition(waiting) {
            return Some(self.steers.remove(at).prompt);
        }
        let at = self.items.iter().rposition(|item| {
            matches!(item, TranscriptItem::User { content, steered: true }
                if first_text(content) == first_text(&crate::paste::shown(prompt)))
        })?;
        self.items.remove(at);
        Some(prompt.to_vec())
    }

    /// Notes that the answers to `prompts` are lost with the connection,
    /// oldest first.
    pub(crate) fn leave_unconfirmed(&mut self, prompts: Vec<Vec<ContentBlock>>) {
        let same: Vec<String> = prompts.iter().map(|prompt| shown_text(prompt)).collect();
        let counted = self.trailing(&same);
        let unconfirmed = prompts.into_iter().zip(&same).map(|(prompt, text)| {
            let sent = same.iter().filter(|other| *other == text).count();
            let all = counted.iter().filter(|other| *other == text).count();
            Unconfirmed {
                before: all.saturating_sub(sent),
                prompt,
            }
        });
        self.unconfirmed = unconfirmed.collect();
    }

    /// Takes the unconfirmed prompts that the transcript, which the agent
    /// sent again, does not hold: they never reached it.
    pub(crate) fn take_lost(&mut self) -> Vec<Vec<ContentBlock>> {
        let unconfirmed = std::mem::take(&mut self.unconfirmed);
        let same: Vec<String> = unconfirmed
            .iter()
            .map(|sent| shown_text(&sent.prompt))
            .collect();
        let mut held = self.trailing(&same);
        let mut lost = Vec::new();
        for (sent, text) in unconfirmed.into_iter().zip(&same) {
            let all = held.iter().filter(|other| *other == text).count();
            match held.iter().position(|other| other == text) {
                Some(at) if all > sent.before => {
                    held.remove(at);
                }
                _ => lost.push(sent.prompt),
            }
        }
        lost
    }

    /// The texts of the prompts at the end of the transcript, back to the
    /// last one that is not among `texts`.
    fn trailing(&self, texts: &[String]) -> Vec<String> {
        let prompts = self.items.iter().rev().filter_map(|item| match item {
            TranscriptItem::User { content, .. } => {
                Some(first_text(content).unwrap_or_default().to_owned())
            }
            _ => None,
        });
        prompts.take_while(|text| texts.contains(text)).collect()
    }

    /// An empty session record for `id`.
    #[must_use]
    pub fn new(id: impl Into<String>) -> Self {
        Self {
            id: id.into(),
            ..Session::default()
        }
    }

    /// Records `entries` as the session's plan. The plan already in the
    /// transcript is replaced in place, even when later items follow
    /// it, so an update does not add a second plan.
    pub(crate) fn set_plan(&mut self, entries: Vec<Value>) {
        self.plan = Some(entries.clone());
        match self.items.iter_mut().rev().find_map(|item| match item {
            TranscriptItem::Plan { entries } => Some(entries),
            _ => None,
        }) {
            Some(existing) => *existing = entries,
            None => self.items.push(TranscriptItem::Plan { entries }),
        }
    }

    /// Replaces the session's config options. A mode option among them
    /// names the active mode, so [`Self::mode`] follows its value.
    pub(crate) fn replace_config_options(&mut self, options: Vec<SessionConfigOption>) {
        self.config_options = options;
        if let Some(option) = self
            .config_options
            .iter()
            .find(|option| option.id == "mode")
            .filter(|option| !option.current_value.is_empty())
        {
            self.mode = Some(option.current_value.clone());
        }
    }

    /// The prompt at transcript `index` as the agent finds it again:
    /// its first text block, when the prompt has one, and how many
    /// earlier and later prompts were the same kind with the same text.
    /// The later count holds even when older history is not loaded, so
    /// the agent prefers it. `None` when the item is not a prompt.
    #[must_use]
    pub fn prompt_ref(&self, index: usize) -> Option<PromptRef> {
        let item = self.items.get(index)?;
        if !matches!(item, TranscriptItem::User { .. }) {
            return None;
        }
        let text = prompt_text(item);
        let same = |items: &[TranscriptItem]| {
            let count = items
                .iter()
                .filter(|other| matches!(other, TranscriptItem::User { .. }))
                .filter(|other| prompt_text(other) == text)
                .count();
            u32::try_from(count).unwrap_or(u32::MAX)
        };
        Some(PromptRef {
            text: text.map(str::to_owned),
            occurrence: same(&self.items[..index]),
            later: Some(same(&self.items[index + 1..])),
        })
    }

    /// Counts a streamed chunk toward what the run in flight received.
    pub(crate) fn receive_text(&mut self, chunk: &ContentBlock) {
        if let (Some(received), Some(text)) = (&mut self.incoming, chunk.as_text()) {
            received.text(text);
        }
    }

    /// Appends a streamed message or thought chunk, merging it into
    /// the trailing item when `merge` permits it and the kind matches.
    pub(crate) fn append_chunk(&mut self, chunk: &ContentBlock, assistant: bool, merge: bool) {
        if let (ContentBlock::Image(blob) | ContentBlock::Audio(blob), true) = (chunk, assistant) {
            self.items.push(TranscriptItem::Media {
                mime: blob.mime_type.clone(),
                data: blob.data.clone(),
            });
            return;
        }
        let Some(text) = chunk.as_text() else {
            return;
        };
        let extends = match self.items.last() {
            Some(TranscriptItem::Assistant { .. }) => assistant,
            Some(TranscriptItem::Thinking { .. }) => !assistant,
            _ => false,
        };
        if merge && extends {
            if let Some(
                TranscriptItem::Assistant { text: held }
                | TranscriptItem::Thinking { text: held, .. },
            ) = self.items.last_mut()
            {
                held.push_str(text);
            }
        } else {
            self.items.push(if assistant {
                TranscriptItem::Assistant {
                    text: text.to_owned(),
                }
            } else {
                TranscriptItem::Thinking {
                    text: text.to_owned(),
                    took_ms: None,
                }
            });
        }
    }
}

/// What a run received from the model: the tokens the provider counted,
/// and the length of what streamed since its last count.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Received {
    /// The session's output tokens when the run started, or the first
    /// total reported since when none was known.
    before: Option<u64>,
    /// Bytes of reply and thinking text.
    text: u64,
    /// Bytes of each tool call's arguments, by call id.
    calls: Vec<(String, u64)>,
}

impl Received {
    /// A run that starts when the session has `output` tokens.
    fn since(output: Option<u64>) -> Self {
        Self {
            before: output,
            ..Self::default()
        }
    }

    /// Counts a piece of reply or thinking text.
    fn text(&mut self, text: &str) {
        self.text += text.len() as u64;
    }

    /// Counts the arguments of a call the model began to write.
    pub(crate) fn call(&mut self, id: &str, input: Option<&Value>) {
        self.calls
            .push((id.to_owned(), input.map_or(0, text_bytes)));
    }

    /// Counts the arguments of call `id` again as more of them arrive.
    /// One the provider already counted stays out.
    pub(crate) fn grow_call(&mut self, id: &str, input: &Value) {
        if let Some((_, bytes)) = self.calls.iter_mut().find(|(call, _)| call == id) {
            *bytes = text_bytes(input);
        }
    }

    /// Drops what streamed since the last count: a failed attempt.
    pub(crate) fn discard(&mut self) {
        self.text = 0;
        self.calls.clear();
    }

    /// Takes the provider's count, a session total of `output` tokens, in
    /// place of the estimate.
    fn count(&mut self, output: u64) {
        if self.before.is_some() {
            self.discard();
        } else {
            self.before = Some(output);
        }
    }

    fn tokens(&self, output: Option<u64>) -> u64 {
        const BYTES_PER_TOKEN: u64 = 4;
        let counted = match (output, self.before) {
            (Some(output), Some(before)) => output.saturating_sub(before),
            _ => 0,
        };
        let streamed = self.text + self.calls.iter().map(|(_, bytes)| bytes).sum::<u64>();
        counted + streamed / BYTES_PER_TOKEN
    }
}

/// The length of the keys and text in `value`, without the punctuation
/// around them.
fn text_bytes(value: &Value) -> u64 {
    match value {
        Value::String(text) => text.len() as u64,
        Value::Array(items) => items.iter().map(text_bytes).sum(),
        Value::Object(fields) => fields
            .iter()
            .map(|(key, value)| key.len() as u64 + text_bytes(value))
            .sum(),
        Value::Null | Value::Bool(_) | Value::Number(_) => 1,
    }
}

/// Context fill and cost as `usage_update` reported them.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Usage {
    /// Tokens currently in context.
    pub used: u64,
    /// Context window size in tokens.
    pub size: u64,
    /// Cumulative cost, when the agent priced the model.
    pub cost: Option<Cost>,
    /// Cumulative token totals, when the agent is kage.
    pub tokens: Option<UsageTokens>,
}

impl Usage {
    /// Pricing quality of the cumulative cost, defaulting to recorded
    /// when the agent supplies no pricing metadata.
    #[must_use]
    pub fn cost_status(&self) -> kage_acp_wire::CostStatus {
        self.tokens
            .as_ref()
            .map(|tokens| tokens.cost_status)
            .unwrap_or_default()
    }

    /// The share of the context window in use, in `0.0 ..= 1.0`. A
    /// session with no reported window fills nothing.
    #[must_use]
    #[allow(clippy::cast_precision_loss)]
    pub fn fill(&self) -> f64 {
        if self.size == 0 {
            return 0.0;
        }
        self.used.min(self.size) as f64 / self.size as f64
    }
}

/// One open permission ask: the agent's `session/request_permission`
/// request waiting for the user's verdict.
#[derive(Debug, Clone, PartialEq)]
pub struct PermissionAsk {
    /// The id the reply answers. A number when this client assigned
    /// it, a string when the agent did.
    pub request_id: RequestId,
    /// The tool call awaiting the verdict.
    pub tool_call: ToolCallUpdate,
    /// The choices offered.
    pub options: Vec<PermissionOption>,
    /// The plan document a plan-mode review asks about, from the
    /// request's `_meta.kage.planReview`.
    pub plan: Option<String>,
    /// The question an `ask_user_question` call asks, from the
    /// request's `_meta.kage.question`. Its choices are the options
    /// `choice-<n>`.
    pub question: Option<kage_acp_wire::QuestionPrompt>,
}

/// The tool input keys that name a call's primary argument, most
/// specific first: what an ask and its decision are about.
pub const SUBJECT_KEYS: [&str; 5] = ["command", "path", "pattern", "url", "description"];

impl PermissionAsk {
    /// What the ask is about: the primary argument of the tool input,
    /// else the tool title, else the call id.
    #[must_use]
    pub fn subject(&self) -> String {
        let input = self.tool_call.raw_input.as_ref();
        SUBJECT_KEYS
            .iter()
            .find_map(|key| input?.get(*key)?.as_str())
            .map(str::to_owned)
            .or_else(|| self.tool_call.title.clone())
            .unwrap_or_else(|| self.tool_call.tool_call_id.clone())
    }

    /// What an answer to this ask may carry beside the option it picks.
    /// `None` for an ask of another agent than kage.
    #[must_use]
    pub fn approval(&self) -> Option<&kage_acp_wire::ApprovalMeta> {
        self.tool_call.meta.as_ref()?.kage.approval.as_deref()
    }

    /// What the call would change in its file, as the host of the session
    /// read it. `None` for a new file, for a call that changes none, and
    /// for an ask of another agent than kage.
    #[must_use]
    pub fn change(&self) -> Option<FileChange> {
        let kage = &self.tool_call.meta.as_ref()?.kage;
        let change = FileChange {
            diff: kage.diff.clone(),
            note: kage.diff_note.clone(),
        };
        (change != FileChange::default()).then_some(change)
    }

    /// The id of the first option of `kind`, when the ask offers one.
    #[must_use]
    pub fn option_of(&self, kind: PermissionOptionKind) -> Option<&str> {
        self.options
            .iter()
            .find(|option| option.kind == kind)
            .map(|option| option.option_id.as_str())
    }
}

/// The most one prompt may take on the wire, with its text, its pastes and
/// its images together: 6 MiB. A host closes a connection that sends it a
/// message above 8 MiB.
pub const MAX_PROMPT_BYTES: usize = 6 * 1024 * 1024;

/// The most bytes of an image that fits a prompt, where base64 adds a third.
pub const MAX_IMAGE_BYTES: usize = MAX_PROMPT_BYTES / 4 * 3;

/// Whether one prompt can carry `parts`: its text, the texts of its pastes
/// and the base64 data of its images. See [`MAX_PROMPT_BYTES`].
#[must_use]
pub fn fits_one_prompt<'a>(parts: impl IntoIterator<Item = &'a str>) -> bool {
    let encoded = |byte: u8| match byte {
        b'"' | b'\\' | b'\n' | b'\r' | b'\t' => 2,
        0..0x20 => 6,
        _ => 1,
    };
    let bytes = parts.into_iter().flat_map(str::bytes);
    bytes.map(encoded).sum::<usize>() <= MAX_PROMPT_BYTES
}

/// A prompt the user has not sent: its text, the long pastes whose
/// placeholders stand in it, and the images that go along.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Draft {
    /// The text as the prompt box shows it.
    pub text: String,
    /// The pastes held out of the text.
    pub pastes: Vec<Paste>,
    /// The images sent after the text.
    pub images: Vec<BlobContent>,
}

impl Draft {
    /// The draft that sends `blocks` again: their text, with the pastes
    /// that went as files held out of it, and their images.
    #[must_use]
    pub fn from_blocks(blocks: &[ContentBlock]) -> Self {
        let text: Vec<&str> = blocks
            .iter()
            .filter_map(|block| match block {
                ContentBlock::Text(text) => Some(text.text.as_str()),
                _ => None,
            })
            .collect();
        Self {
            text: text.join("\n"),
            pastes: blocks.iter().filter_map(Paste::from_block).collect(),
            images: blocks
                .iter()
                .filter_map(|block| match block {
                    ContentBlock::Image(image) => Some(image.clone()),
                    _ => None,
                })
                .collect(),
        }
    }

    /// This draft with `below` under it. The pastes of this one take
    /// numbers `below` does not use.
    #[must_use]
    pub fn above(mut self, below: Self) -> Self {
        if self.text.trim().is_empty() {
            self.images.extend(below.images);
            return Self {
                images: self.images,
                ..below
            };
        }
        let used = below.pastes.iter().map(|paste| paste.id).max().unwrap_or(0);
        self.pastes.sort_by_key(|paste| std::cmp::Reverse(paste.id));
        for paste in &mut self.pastes {
            let old = paste.placeholder();
            paste.id += used;
            self.text = self.text.replace(&old, &paste.placeholder());
        }
        self.pastes.reverse();
        self.images.extend(below.images);
        if below.text.trim().is_empty() {
            return self;
        }
        Self {
            text: format!("{}\n\n{}", self.text, below.text),
            pastes: [self.pastes, below.pastes].concat(),
            images: self.images,
        }
    }

    /// Whether this prompt is small enough to send.
    #[must_use]
    pub fn fits(&self) -> bool {
        let pastes = self
            .pastes
            .iter()
            .filter(|paste| self.text.contains(&paste.placeholder()))
            .map(|paste| &*paste.text);
        let images = self.images.iter().map(|image| image.data.as_str());
        fits_one_prompt([self.text.as_str()].into_iter().chain(pastes).chain(images))
    }

    /// The blocks a client sends for this prompt: its text, the pastes
    /// that go as files, then the images. The text of any other paste takes
    /// the place of its placeholder. Images alone go without a text block,
    /// because providers refuse an empty one.
    #[must_use]
    pub fn blocks(&self) -> Vec<ContentBlock> {
        let (files, inline): (Vec<Paste>, Vec<Paste>) =
            self.pastes.iter().cloned().partition(Paste::is_file);
        let text = crate::paste::expand(&self.text, &inline);
        let files = files
            .iter()
            .filter(|paste| text.contains(&paste.placeholder()))
            .map(Paste::block)
            .collect::<Vec<_>>();
        let mut blocks = Vec::new();
        if !text.is_empty() || self.images.is_empty() {
            blocks.push(ContentBlock::text(text));
        }
        blocks.extend(files);
        blocks.extend(self.images.iter().cloned().map(ContentBlock::Image));
        blocks
    }
}

impl From<&str> for Draft {
    fn from(text: &str) -> Self {
        Self {
            text: text.to_owned(),
            ..Self::default()
        }
    }
}

/// A prompt the client holds because a run was in flight and the agent
/// cannot steer. The client sends it itself, plain, once the run ends.
#[derive(Debug, Clone, PartialEq)]
pub struct QueuedPrompt {
    /// The prompt content.
    pub prompt: Vec<ContentBlock>,
}

/// A steer the run in flight did not read yet.
#[derive(Debug, Clone, PartialEq)]
pub struct PendingSteer {
    /// The request that sent it.
    pub request: u64,
    /// The prompt content.
    pub prompt: Vec<ContentBlock>,
}

/// A prompt whose answer was lost with the connection, so only the
/// transcript the agent sends again tells whether it arrived.
#[derive(Debug, Clone, PartialEq)]
pub struct Unconfirmed {
    /// The prompt content.
    pub prompt: Vec<ContentBlock>,
    /// How many prompts with the same text stood right before it.
    pub before: usize,
}

/// One subagent of a session. The first `subagent_update` for an id
/// announces it; later updates change the fields they carry.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Subagent {
    /// Short label, such as the agent kind.
    pub name: Option<String>,
    /// Summary of the delegated work.
    pub task: Option<String>,
    /// Operations the client may perform on the child.
    pub capabilities: Option<SubagentSessionCapabilities>,
    /// Lifecycle state. A child never given one is running.
    pub state: Option<SubagentState>,
    /// The swarm batch the child belongs to, when a `swarm` call started
    /// it: batch id, item, launch index and batch size.
    pub swarm: Option<SubagentSwarm>,
    /// Why the child paused, while it is paused.
    pub reason: Option<String>,
    /// The parent's `agent` or `swarm` call that started the child.
    pub tool_call_id: Option<String>,
    /// Tokens, cost and run time the child reported, latest first.
    pub usage: Option<kage_acp_wire::SubagentUsage>,
    /// The model the child runs, as `provider/model`.
    pub model: Option<String>,
    /// The thinking level the child's runs send, such as `high`.
    pub thinking: Option<String>,
    /// Whether the child runs in the background.
    pub background: bool,
}

impl Subagent {
    /// Applies the fields `update` carries. A field the update omits
    /// stays as it was, so a late state never wipes the announcement.
    pub(crate) fn merge(&mut self, update: &kage_acp_wire::SubagentUpdate) {
        if update.name.is_some() {
            self.name.clone_from(&update.name);
        }
        if update.task.is_some() {
            self.task.clone_from(&update.task);
        }
        if update.capabilities.is_some() {
            self.capabilities.clone_from(&update.capabilities);
        }
        if update.state.is_some() {
            self.state.clone_from(&update.state);
            // A reason belongs to the state it explained.
            if update.state != Some(SubagentState::Paused) {
                self.reason = None;
            }
        }
        if update.swarm.is_some() {
            self.swarm.clone_from(&update.swarm);
        }
        if update.tool_call_id.is_some() {
            self.tool_call_id.clone_from(&update.tool_call_id);
        }
        if update.reason.is_some() {
            self.reason.clone_from(&update.reason);
        }
        if update.usage.is_some() {
            self.usage.clone_from(&update.usage);
        }
        if update.model.is_some() {
            self.model.clone_from(&update.model);
        }
        if update.thinking.is_some() {
            self.thinking.clone_from(&update.thinking);
        }
        // Only the announcement says so; later updates leave it out.
        self.background |= update.background;
    }
}

/// One grouped transcript entry. Consecutive message chunks of a kind
/// merge into the trailing item, tool call updates merge into the call
/// they name, and a plan update replaces the plan item before it.
#[derive(Debug, Clone, PartialEq)]
pub enum TranscriptItem {
    /// One user prompt: the blocks this client sent, or the blocks an
    /// echo or a replay carried, text first.
    User {
        /// The prompt's blocks.
        content: Vec<ContentBlock>,
        /// Whether it steered a run in flight instead of starting one.
        steered: bool,
    },
    /// Text kage put in the conversation for the model, such as the report
    /// of an agent, which nobody typed.
    Injected(Injected),
    /// Assistant reply text.
    Assistant {
        /// The text so far.
        text: String,
    },
    /// Media the assistant produced, such as an image, between the
    /// reply text around it.
    Media {
        /// MIME type, such as `image/png`.
        mime: String,
        /// The bytes, base64-encoded.
        data: String,
    },
    /// Assistant reasoning text.
    Thinking {
        /// The text so far.
        text: String,
        /// How long it took, as recorded, on a replayed thought.
        took_ms: Option<u64>,
    },
    /// A tool call, with everything reported about it since.
    ToolCall(ToolCallItem),
    /// A turn boundary the run closed.
    TurnEnd {
        /// Why the turn ended: whether tool calls follow.
        reason: Option<TurnReason>,
        /// When the run ended, in seconds since the Unix epoch, as
        /// recorded on a replayed run end.
        at: Option<i64>,
        /// How long the run took, as recorded on a replayed run end.
        took_ms: Option<u64>,
        /// The name of the turn, once its run ended.
        turn: Option<String>,
        /// What packages tell about the turn.
        fields: Vec<TurnField>,
    },
    /// A message for the user outside the conversation.
    Notice {
        /// Severity.
        tone: kage_acp_wire::NoticeTone,
        /// Message text.
        text: String,
    },
    /// Older context turns were summarized.
    Compaction {
        /// Recent turns kept verbatim.
        kept: u64,
        /// Context fill before the compaction, when the agent
        /// reported it.
        before: Option<u64>,
        /// Context fill by the first turn after, when that turn's
        /// usage arrived inside the same run.
        after: Option<u64>,
        /// Number of older turns the summary replaced, when the agent
        /// reported it.
        summarized: Option<u64>,
        /// The summary text that replaced the older turns, still
        /// framed for the model, when the agent reported it.
        summary: Option<String>,
    },
    /// The agent's plan. Only one plan item stays in the transcript; a
    /// later plan replaces the latest one.
    Plan {
        /// Plan entries, as the wire carried them.
        entries: Vec<Value>,
    },
    /// A permission ask was answered from this client: what it was
    /// about and what was chosen. A one-line record; an ask withdrawn
    /// through `$/cancel_request` leaves no record, because this
    /// client never chose.
    Decision {
        /// What the ask was about: the tool call title, or its id when
        /// the agent sent no title.
        subject: String,
        /// The chosen option's label, as offered, or that the ask was
        /// dismissed without a choice.
        label: String,
        /// Whether the choice lets the tool call proceed.
        allowed: bool,
        /// The feedback text the answer carried, when it did.
        feedback: Option<String>,
    },
}

/// A tool call and the updates it has collected so far.
#[derive(Debug, Clone, PartialEq)]
pub struct ToolCallItem {
    /// Correlation id every update for this call carries.
    pub tool_call_id: String,
    /// Human title, usually the tool name.
    pub title: String,
    /// Programmatic tool name, when provided.
    pub name: Option<String>,
    /// Affected file locations, when provided.
    pub locations: Option<Vec<ToolCallLocation>>,
    /// Tool kind hint.
    pub kind: ToolKind,
    /// Lifecycle status.
    pub status: ToolCallStatus,
    /// The tool input, as last reported.
    pub input: Option<Value>,
    /// The swarm batch a `swarm` call announced under
    /// `_meta.kage.swarm`: its members and prompt template.
    pub swarm: Option<SwarmMeta>,
    /// Rich content, replaced by every update that carries content:
    /// streamed output tails, diffs, terminal references.
    pub content: Vec<ToolCallContent>,
    /// Structured output, when the call finished with one.
    pub raw_output: Option<Value>,
    /// How long it ran, as recorded, on a replayed call.
    pub took_ms: Option<u64>,
}

impl ToolCallItem {
    /// The text the call's content blocks contribute: the output tail
    /// the agent last streamed, an embedded resource's text, and a
    /// resource link as its name and uri. Diff and terminal content
    /// adds none.
    #[must_use]
    pub fn text(&self) -> String {
        self.content
            .iter()
            .filter_map(|content| match content {
                ToolCallContent::Content(chunk) => Self::block_text(&chunk.content),
                _ => None,
            })
            .collect::<Vec<_>>()
            .join("\n")
    }

    /// The text one content block contributes: text itself, an
    /// embedded resource's text, and a resource link as its name and
    /// uri. An embedded resource's blob has no text to show.
    #[must_use]
    pub fn block_text(block: &ContentBlock) -> Option<String> {
        match block {
            ContentBlock::Text(text) => Some(text.text.clone()),
            ContentBlock::ResourceLink(link) => Some(format!("{} ({})", link.name, link.uri)),
            ContentBlock::Resource(embedded) => embedded
                .resource
                .get("text")
                .and_then(Value::as_str)
                .map(str::to_owned),
            _ => None,
        }
    }

    /// Applies the fields `update` carries. Content replaces, so a
    /// streamed output tail does not grow without bound, and a field
    /// the update omits stays as it was.
    pub(crate) fn merge(&mut self, update: &ToolCallUpdate) {
        if let Some(title) = &update.title {
            self.title.clone_from(title);
        }
        if update.name.is_some() {
            self.name.clone_from(&update.name);
        }
        if update.locations.is_some() {
            self.locations.clone_from(&update.locations);
        }
        if let Some(kind) = update.kind {
            self.kind = kind;
        }
        if let Some(status) = update.status {
            self.status = status;
        }
        if update.raw_input.is_some() {
            self.input.clone_from(&update.raw_input);
        }
        if let Some(content) = &update.content {
            self.content.clone_from(content);
        }
        if update.raw_output.is_some() {
            self.raw_output.clone_from(&update.raw_output);
        }
        if let Some(meta) = &update.meta {
            if meta.kage.swarm.is_some() {
                self.swarm.clone_from(&meta.kage.swarm);
            }
            if meta.kage.duration_ms.is_some() {
                self.took_ms = meta.kage.duration_ms;
            }
        }
    }
}

/// The first text block of a prompt item.
fn prompt_text(item: &TranscriptItem) -> Option<&str> {
    match item {
        TranscriptItem::User { content, .. } => first_text(content),
        _ => None,
    }
}

/// The first text block of a prompt.
fn first_text(prompt: &[ContentBlock]) -> Option<&str> {
    prompt.iter().find_map(ContentBlock::as_text)
}

/// The first text of a prompt as the transcript shows it.
fn shown_text(prompt: &[ContentBlock]) -> String {
    first_text(&crate::paste::shown(prompt))
        .unwrap_or_default()
        .to_owned()
}

#[cfg(test)]
mod tests {
    use super::*;
    use kage_acp_wire::{DiffContent, MessageChunk};

    #[test]
    fn a_draft_over_another_sends_the_images_of_both_after_the_text() {
        let image = |data: &str| {
            ContentBlock::Image(BlobContent {
                data: data.into(),
                mime_type: "image/png".into(),
                uri: None,
            })
        };
        let alone = Draft::from_blocks(&[image("A")]);
        assert_eq!(alone.blocks(), [image("A")]);
        let below = Draft::from_blocks(&[image("B")]);
        let both = Draft::from("look").above(below).above(Draft::default());
        assert_eq!(both.blocks(), [ContentBlock::text("look"), image("B")]);
        assert_eq!(alone.above(both).blocks().len(), 3);
    }

    #[test]
    fn a_prompt_that_fits_stays_under_what_a_host_accepts() {
        let filled = |text: &str| Draft {
            images: vec![BlobContent {
                data: "A".repeat(MAX_PROMPT_BYTES / 2),
                mime_type: "image/png".into(),
                uri: None,
            }],
            ..Draft::from(text)
        };
        let lines = "\n".repeat(MAX_PROMPT_BYTES / 4);
        let full = filled(&lines);
        assert!(full.fits());
        assert!(serde_json::to_string(&full.blocks()).unwrap().len() < 8 * 1024 * 1024);
        assert!(!filled(&format!("{lines}\n")).fits());

        let paste = Paste::new(1, "x".repeat(MAX_PROMPT_BYTES));
        let held = Draft {
            text: paste.placeholder(),
            pastes: vec![paste],
            ..Draft::default()
        };
        assert!(!held.fits());
        let gone = Draft {
            text: "no paste".into(),
            ..held
        };
        assert!(gone.fits(), "a paste without its placeholder is not sent");
    }

    #[test]
    fn an_image_only_prompt_names_itself_without_text() {
        let image = ContentBlock::Image(kage_acp_wire::BlobContent {
            data: "AAAA".into(),
            mime_type: "image/png".into(),
            uri: None,
        });
        let user_image = |content| TranscriptItem::User {
            content,
            steered: false,
        };
        let mut session = Session::new("s1");
        session.items.push(user_image(vec![image.clone()]));
        session.items.push(TranscriptItem::Assistant {
            text: "nice".into(),
        });
        session.items.push(user_image(vec![image]));
        let first = session.prompt_ref(0).unwrap();
        assert_eq!((first.text, first.occurrence), (None, 0));
        assert_eq!(session.prompt_ref(1), None, "a reply is no prompt");
        let second = session.prompt_ref(2).unwrap();
        assert_eq!(
            (second.text, second.occurrence),
            (None, 1),
            "the earlier image-only prompt counts"
        );
    }

    #[test]
    fn usage_fill_reports_a_fraction_of_the_window() {
        let usage = Usage {
            used: 500,
            size: 1000,
            ..Usage::default()
        };
        assert!((usage.fill() - 0.5).abs() < f64::EPSILON);
        assert!(Usage::default().fill() < f64::EPSILON);
        let over = Usage {
            used: 1500,
            size: 1000,
            ..Usage::default()
        };
        assert!((over.fill() - 1.0).abs() < f64::EPSILON);
    }

    #[test]
    fn chunks_merge_only_into_a_trailing_item_of_their_kind() {
        let mut session = Session::new("s1");
        session.append_chunk(&ContentBlock::text("Hel"), true, true);
        session.append_chunk(&ContentBlock::text("lo"), true, true);
        session.append_chunk(&ContentBlock::text("thinking"), false, true);
        session.append_chunk(&ContentBlock::text(" more"), false, true);
        session.append_chunk(&ContentBlock::text("again"), true, true);
        assert_eq!(
            session.items,
            vec![
                TranscriptItem::Assistant {
                    text: "Hello".into()
                },
                TranscriptItem::Thinking {
                    text: "thinking more".into(),
                    took_ms: None,
                },
                TranscriptItem::Assistant {
                    text: "again".into()
                },
            ]
        );
    }

    #[test]
    fn an_image_chunk_stands_between_the_reply_text_around_it() {
        let mut session = Session::new("s1");
        let image = ContentBlock::Image(crate::wire::BlobContent {
            data: "iVBO".into(),
            mime_type: "image/png".into(),
            uri: None,
        });
        session.append_chunk(&ContentBlock::text("here"), true, true);
        session.append_chunk(&image, true, true);
        session.append_chunk(&ContentBlock::text("done"), true, true);
        session.append_chunk(&image, false, true);
        assert_eq!(
            session.items,
            vec![
                TranscriptItem::Assistant {
                    text: "here".into()
                },
                TranscriptItem::Media {
                    mime: "image/png".into(),
                    data: "iVBO".into(),
                },
                TranscriptItem::Assistant {
                    text: "done".into()
                },
            ],
            "an image in a thought chunk is not the reply's"
        );
    }

    #[test]
    fn tool_call_updates_replace_content_and_patch_fields() {
        let mut call = ToolCallItem {
            tool_call_id: "c1".into(),
            title: "shell".into(),
            name: None,
            locations: None,
            kind: ToolKind::Execute,
            status: ToolCallStatus::InProgress,
            input: None,
            swarm: None,
            content: vec![ToolCallContent::Content(MessageChunk {
                content: ContentBlock::text("line 1\nline 2"),
                meta: None,
            })],
            raw_output: None,
            took_ms: None,
        };
        assert_eq!(call.text(), "line 1\nline 2");
        call.merge(&ToolCallUpdate {
            tool_call_id: "c1".into(),
            status: Some(ToolCallStatus::Completed),
            content: Some(vec![ToolCallContent::Content(MessageChunk {
                content: ContentBlock::text("line 2\nline 3"),
                meta: None,
            })]),
            raw_output: Some(serde_json::json!({"exit_code": 0})),
            ..ToolCallUpdate::default()
        });
        assert_eq!(call.status, ToolCallStatus::Completed);
        assert_eq!(call.text(), "line 2\nline 3");
        assert_eq!(call.raw_output, Some(serde_json::json!({"exit_code": 0})));
        let diff = ToolCallContent::Diff(DiffContent {
            path: "a.rs".into(),
            old_text: None,
            new_text: "fn a() {}".into(),
        });
        call.merge(&ToolCallUpdate {
            tool_call_id: "c1".into(),
            content: Some(vec![diff.clone()]),
            ..ToolCallUpdate::default()
        });
        assert_eq!(call.content, vec![diff]);
        assert_eq!(call.status, ToolCallStatus::Completed, "status untouched");
    }

    #[test]
    fn a_tool_update_with_empty_content_clears_it() {
        let mut call = ToolCallItem {
            tool_call_id: "c1".into(),
            title: "shell".into(),
            name: None,
            locations: None,
            kind: ToolKind::Execute,
            status: ToolCallStatus::InProgress,
            input: None,
            swarm: None,
            content: vec![ToolCallContent::Content(MessageChunk {
                content: ContentBlock::text("stale output"),
                meta: None,
            })],
            raw_output: None,
            took_ms: None,
        };
        call.merge(&ToolCallUpdate {
            tool_call_id: "c1".into(),
            content: Some(Vec::new()),
            ..ToolCallUpdate::default()
        });
        assert!(call.content.is_empty(), "an explicit empty list clears");
        assert_eq!(call.status, ToolCallStatus::InProgress, "status untouched");

        call.merge(&ToolCallUpdate {
            tool_call_id: "c1".into(),
            content: Some(vec![ToolCallContent::Content(MessageChunk {
                content: ContentBlock::text("fresh output"),
                meta: None,
            })]),
            ..ToolCallUpdate::default()
        });
        call.merge(&ToolCallUpdate {
            tool_call_id: "c1".into(),
            status: Some(ToolCallStatus::Completed),
            ..ToolCallUpdate::default()
        });
        assert_eq!(call.text(), "fresh output", "an omitted field keeps it");
    }

    #[test]
    fn permission_asks_find_options_by_kind() {
        let ask = PermissionAsk {
            request_id: RequestId::Number(1),
            tool_call: ToolCallUpdate::default(),
            options: vec![
                kage_acp_wire::PermissionOption {
                    option_id: "allow".into(),
                    name: "Allow".into(),
                    kind: PermissionOptionKind::AllowOnce,
                },
                kage_acp_wire::PermissionOption {
                    option_id: "reject".into(),
                    name: "Reject".into(),
                    kind: PermissionOptionKind::RejectOnce,
                },
            ],
            plan: None,
            question: None,
        };
        assert_eq!(
            ask.option_of(PermissionOptionKind::AllowOnce),
            Some("allow")
        );
        assert_eq!(ask.option_of(PermissionOptionKind::AllowAlways), None);
    }
}
