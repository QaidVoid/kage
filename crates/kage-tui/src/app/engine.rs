//! Applying engine events to the App: buffer, modeline, notices,
//! permission prompts, and the agent sessions started under the main
//! session.

use super::*;

use kage_core::protocol::{
    AgentState, Delivery, Envelope, Event, HostEvent, NoticeLevel, PermissionGrant, RequestId,
    RunOutcome,
};
use kage_core::{Content, LoopEvent, MediaSource, Role, SessionId, ToolCallId};

use crate::view::tool_view::{
    BodyLine, EditDiff, EditSide, LineKind, ToolPhase, agent_stats, describe, file_edit_diff,
};

/// A permission request waiting for, or shown in, the approval prompt.
#[derive(Clone, Debug)]
pub(crate) struct PendingApproval {
    /// Id to answer with.
    pub(crate) request_id: RequestId,
    /// The session that asked.
    pub(crate) session: SessionId,
    /// The asking agent's name and task. `None` when the main session
    /// asked.
    pub(crate) agent: Option<(String, String)>,
    /// The gated tool call, whose row shows the approval state.
    pub(crate) tool_call_id: Option<String>,
    /// Tool name.
    pub(crate) tool: String,
    /// The full tool input the panel summarizes.
    pub(crate) input: serde_json::Value,
    /// What an allow answer covers.
    pub(crate) grant: PermissionGrant,
}

impl App {
    /// Receive the engine events this App renders.
    pub fn set_engine_events(&mut self, rx: std::sync::mpsc::Receiver<Envelope>) {
        self.engine_rx = Some(rx);
    }

    /// Apply every queued engine event and show a waiting permission
    /// prompt if the screen is free. Returns whether anything changed.
    pub(crate) fn drain_engine_events(&mut self) -> bool {
        let mut changed = false;
        if let Some(rx) = self.engine_rx.take() {
            while let Ok(envelope) = rx.try_recv() {
                self.apply_envelope(envelope);
                changed = true;
            }
            self.engine_rx = Some(rx);
        }
        self.open_next_permission() || changed
    }

    pub(crate) fn apply_envelope(&mut self, envelope: Envelope) {
        if let Event::Host(HostEvent::PromptWithdrawn { delivery, content }) = &envelope.event {
            self.pending_withdrawn(envelope.session, *delivery, content.clone());
            return;
        }
        if let Event::Host(HostEvent::Undone { prompt }) = &envelope.event {
            let note = match prompt {
                Some(prompt) => {
                    self.restore_prompt_into_draft(self.focus, prompt.clone());
                    "rewound: the prompt is back in the editor"
                }
                None => "rewound",
            };
            self.toast(NoticeLevel::Info, note.into());
            return;
        }
        if let Event::Host(HostEvent::PromptList { prompts }) = &envelope.event {
            self.show_rewind_picker(prompts.clone());
            return;
        }
        if let Event::Host(HostEvent::UsageReport(report)) = &envelope.event {
            self.usage_report = Some(report.clone());
            return;
        }
        if let Event::Host(HostEvent::SessionAdopted) = &envelope.event {
            self.session_adopted(envelope.session);
            return;
        }
        if let Event::Host(HostEvent::OpenFailed) = &envelope.event {
            self.opening = None;
            self.expected_session_changes = 0;
            return;
        }
        if let Event::Host(HostEvent::CompactionEnded) = &envelope.event {
            self.compacting = None;
            return;
        }
        if let Event::Host(
            HostEvent::SessionChanged { .. }
            | HostEvent::TitleChanged { .. }
            | HostEvent::RunEnded { .. }
            | HostEvent::AgentSpawned { .. },
        ) = &envelope.event
        {
            self.plugin_sessions_stale = true;
        }
        if let Event::Host(HostEvent::SessionChanged { .. }) = &envelope.event
            && self.agents.get(envelope.session).is_none()
            && self.active_session != Some(envelope.session)
            && (self.active_session.is_none() || self.expected_session_changes > 0)
        {
            self.active_session = Some(envelope.session);
            self.status_session_id = Some(envelope.session.to_string().chars().take(8).collect());
            self.expected_session_changes = self.expected_session_changes.saturating_sub(1);
        }
        let main = *self.active_session.get_or_insert(envelope.session);
        if envelope.session != main {
            let read_only = self.focused_read_only();
            if self.agents.apply(&envelope) && self.agents.root_of(envelope.session) == main {
                if read_only != self.focused_read_only() {
                    self.discard_native_input();
                }
                self.apply_agent_envelope(envelope);
            }
            return;
        }
        match envelope.event {
            Event::Loop(event) => {
                if let LoopEvent::MessageAppended { message } = &event
                    && message.role == Role::User
                    && crate::events::typed_by_the_user(message)
                {
                    self.pending_delivered(None);
                }
                crate::events::apply_loop_event(&mut lock(&self.root_buffer), &event);
                match &event {
                    LoopEvent::CompactionStarted { summarized, kept } => {
                        self.compacting = Some((*summarized, *kept));
                    }
                    LoopEvent::Compaction { before, .. } => {
                        self.compacting = None;
                        self.pending_compaction_before = Some(*before);
                    }
                    // An error while the indicator is up is the
                    // compaction failing: close it so the modeline
                    // does not claim a compaction that is over.
                    LoopEvent::Error { .. } => self.compacting = None,
                    _ => {}
                }
                if let LoopEvent::ToolCallEnd { id, .. } = &event {
                    self.card_ended(main, id);
                    self.annotate_edits(&self.root_buffer);
                }
            }
            Event::Host(event) => self.apply_host_event(event),
        }
    }

    /// Drop the pending row of the prompt the engine just delivered to
    /// `session` (`None` for the main session). Rows are counted, not
    /// matched by text, since an `input` plugin may rewrite a prompt.
    /// The engine delivers steers first.
    fn pending_delivered(&mut self, session: Option<SessionId>) {
        let rows = || {
            self.pending
                .iter()
                .enumerate()
                .filter(|(_, (s, _))| *s == session)
        };
        let at = rows()
            .find(|(_, (_, p))| !p.queued)
            .or_else(|| rows().next())
            .map(|(at, _)| at);
        if let Some(at) = at {
            self.pending.remove(at);
        }
    }

    /// Apply a withdrawn pending prompt: drop the recalled row of
    /// `session` and put its text and images back into the editor,
    /// above any draft. Rejected prompts return even if no row was
    /// registered. A `None` content means the engine's queue was already
    /// empty; an existing row stays until its delivery lands.
    fn pending_withdrawn(
        &mut self,
        session: SessionId,
        delivery: Delivery,
        content: Option<Vec<Content>>,
    ) {
        // Rows of the main session are keyed `None`.
        let main = self.active_session.is_none_or(|active| active == session);
        let key = if main { None } else { Some(session) };
        let queued = delivery == Delivery::Queue;
        let Some(at) = self
            .pending
            .iter()
            .rposition(|(s, p)| *s == key && p.queued == queued)
        else {
            if let Some(content) = content {
                self.restore_prompt_into_draft(key, content);
            }
            return;
        };
        let Some(content) = content else {
            self.toast(
                NoticeLevel::Warning,
                "that prompt was already delivered".into(),
            );
            return;
        };
        self.pending.remove(at);
        self.restore_prompt_into_draft(key, content);
    }

    /// Returns a prompt to its originating draft without changing focus.
    pub(crate) fn restore_prompt_into_draft(
        &mut self,
        session: Option<SessionId>,
        content: Vec<Content>,
    ) {
        if session == self.focus {
            self.invalidate_draft_bindings();
            Self::restore_prompt_into_editor(&mut self.input, content);
            return;
        }
        let target = self.drafts.remove(&session).unwrap_or_default();
        let mut background = crate::input::InputState::new();
        background.swap_draft(target);
        Self::restore_prompt_into_editor(&mut background, content);
        let restored = background.swap_draft(Draft::default());
        self.drafts.insert(session, restored);
    }

    /// Put a prompt's text and images back into the editor, above any
    /// draft: the recall and undo paths share this.
    fn restore_prompt_into_editor(input: &mut crate::input::InputState, content: Vec<Content>) {
        let mut text = String::new();
        for item in content {
            match item {
                Content::Text { text: part } => {
                    if !text.is_empty() {
                        text.push('\n');
                    }
                    text.push_str(&part);
                }
                Content::Image { source, mime } => {
                    let bytes = match &source {
                        MediaSource::Base64 { data } => data.len() * 3 / 4,
                        MediaSource::Blob { size, .. } => usize::try_from(*size).unwrap_or(0),
                        MediaSource::Url { .. } => 0,
                    };
                    input.attach_image(crate::image::AttachedImage {
                        source,
                        mime,
                        label: "recall".to_owned(),
                        bytes,
                    });
                }
                _ => {}
            }
        }
        if !text.is_empty() {
            let above = if input.text().is_empty() {
                text
            } else {
                format!("{text}\n\n")
            };
            input.splice(0, 0, &above);
        }
    }

    /// Show the main session's new model, thinking, mode and working
    /// state in the status line and footer.
    fn state_changed(&mut self, state: kage_core::protocol::SessionState) {
        if let Some(model) = &self.status_model {
            lock(model).clone_from(&state.model);
        }
        if let Some(usage) = &self.session_usage {
            let mut usage = lock(usage);
            usage.model = state.model;
            usage.thinking_level = state.thinking_effective;
            usage.thinking_auto = state.thinking.is_none();
            usage.thinking_levels = state.thinking_levels;
            usage.input = state.input;
            usage.permission_mode = state.permission_mode;
            usage.swarm = state.swarm;
            usage.plan = state.plan;
            usage.shells = state.shells;
            usage.working = state.working;
            usage.modes = state.modes;
            usage.mode_value = state.mode_value;
        }
    }

    fn apply_host_event(&mut self, event: HostEvent) {
        match event {
            HostEvent::StateChanged { state } => self.state_changed(state),
            HostEvent::UsageUpdated { usage: totals } => {
                if let Some(usage) = &self.session_usage {
                    let mut usage = lock(usage);
                    usage.input_tokens = totals.total.input;
                    usage.output_tokens = totals.total.output;
                    usage.cache_read_tokens = totals.total.cache_read;
                    usage.cache_write_tokens = totals.total.cache_write;
                    usage.current_context = totals.context_used;
                    usage.context_estimated = totals.context_estimated;
                    usage.context_window = totals.context_window;
                    usage.total_cost = totals.cost;
                    usage.cost_status = totals.cost_status;
                }
                if !totals.context_estimated
                    && let Some(before) = self.pending_compaction_before.take()
                {
                    self.pair_compaction_tokens(before, totals.context_used);
                }
            }
            HostEvent::Notice {
                level,
                text,
                transient: true,
            } => self.toast(level, text),
            HostEvent::Notice { level, text, .. } => push_notice(&self.root_buffer, level, text),
            HostEvent::SessionChanged {
                timeline,
                compacted_agents,
                ..
            } => self.session_changed(&timeline, &compacted_agents),
            HostEvent::ShellOutput { command, tail } => {
                show_running_shell(&self.root_buffer, &command, &tail);
            }
            HostEvent::ShellFinished {
                command,
                output,
                exit_code,
            } => push_shell(&self.root_buffer, &command, &output, exit_code),
            HostEvent::PermissionRequested {
                request_id,
                tool_call_id,
                tool,
                input,
                grant,
                ..
            } => {
                let session = self.active_session.unwrap_or_default();
                self.push_approval(PendingApproval {
                    request_id,
                    session,
                    agent: None,
                    tool_call_id: tool_call_id.map(|id| id.to_string()),
                    tool,
                    input,
                    grant,
                });
            }
            HostEvent::PermissionResolved { request_id }
            | HostEvent::QuestionClosed { request_id } => self.drop_permission(request_id),
            HostEvent::QuestionAsked {
                request_id,
                tool_call_id,
                questions,
            } => self.question_asked(request_id, tool_call_id, &questions),
            HostEvent::RunStarted => self.run_started = Some(Instant::now()),
            HostEvent::RunEnded { outcome } => {
                self.run_started = None;
                self.compacting = None;
                self.pending_compaction_before = None;
                self.end_run(self.active_session.unwrap_or_default(), &outcome);
                self.end_swarm_oneshot();
            }
            HostEvent::McpServers { servers } => self.set_mcp_servers(servers),
            // Handled before this dispatch, in `apply_envelope`.
            HostEvent::PromptWithdrawn { .. }
            | HostEvent::Undone { .. }
            | HostEvent::PromptList { .. }
            | HostEvent::UsageReport(_)
            | HostEvent::SessionAdopted
            | HostEvent::OpenFailed
            | HostEvent::CompactionEnded
            | HostEvent::TitleChanged { .. }
            | HostEvent::AgentSpawned { .. }
            | HostEvent::AgentPaused { .. }
            | HostEvent::RunTime { .. } => {}
        }
    }

    /// Fold the post-compaction fill into the newest bare compaction
    /// card. A zero fill carries no usable post-compaction size, so the
    /// pairing waits for the next usage update instead.
    fn pair_compaction_tokens(&mut self, before: u64, context_used: u64) {
        if context_used == 0 {
            self.pending_compaction_before = Some(before);
            return;
        }
        crate::events::amend_compaction_with_usage(
            &mut lock(&self.root_buffer),
            before,
            context_used,
        );
    }

    /// Apply an envelope of an agent under the main session to that
    /// agent's buffer, and refresh its card when the event changes what
    /// the card shows.
    fn apply_agent_envelope(&mut self, envelope: Envelope) {
        let session = envelope.session;
        if let Event::Host(HostEvent::SessionChanged { timeline, .. }) = &envelope.event {
            self.permission_queue.retain(|a| a.session != session);
            if self
                .pending_permission
                .as_ref()
                .is_some_and(|a| a.session == session)
            {
                self.advance_approvals();
            }
            if let Some(buffer) = self.agent_buffers.get(&session).map(Arc::clone) {
                let messages: Vec<_> = timeline
                    .iter()
                    .filter_map(|item| match item {
                        kage_core::protocol::TimelineItem::Message(message) => {
                            Some(Arc::clone(message))
                        }
                        kage_core::protocol::TimelineItem::Compaction(_) => None,
                    })
                    .collect();
                let durations = crate::events::tool_durations(&messages);
                {
                    let mut buf = lock(&buffer);
                    buf.clear();
                    crate::events::populate_from_history(&mut buf, timeline, &durations);
                    buf.trim_scrollback();
                }
                self.annotate_edits(&buffer);
                if self.focus == Some(session) {
                    self.reset_session_ui();
                    self.draw_snapshot = None;
                    lock(&buffer).invalidate_all_heights();
                }
            }
            return;
        }
        let reopened = self.evicted_agents.contains(&session)
            && matches!(envelope.event, Event::Host(HostEvent::RunStarted));
        if matches!(&envelope.event, Event::Host(HostEvent::AgentSpawned { .. })) || reopened {
            self.agent_buffers
                .insert(session, crate::events::shared_buffer());
            self.evicted_agents.remove(&session);
        }
        let Some(buffer) = self.agent_buffers.get(&session).map(Arc::clone) else {
            return;
        };
        let card = match envelope.event {
            Event::Loop(event) => {
                if let LoopEvent::MessageAppended { message } = &event
                    && message.role == Role::User
                    && crate::events::typed_by_the_user(message)
                {
                    self.pending_delivered(Some(session));
                }
                crate::events::apply_loop_event(&mut lock(&buffer), &event);
                if let LoopEvent::ToolCallEnd { id, .. } = &event {
                    self.card_ended(session, id);
                    self.annotate_edits(&buffer);
                }
                matches!(
                    event,
                    LoopEvent::ToolCallStart { .. }
                        | LoopEvent::ToolCallArgsDelta { .. }
                        | LoopEvent::ToolExecutionStart { .. }
                        | LoopEvent::ToolCallEnd { .. }
                )
            }
            Event::Host(event) => self.apply_agent_host_event(session, &buffer, event),
        };
        // The paint loop trims only the on-screen buffer, so an agent's
        // own scrollback is trimmed here: a background child that never
        // gets focused stays bounded too.
        lock(&buffer).trim_scrollback();
        if card {
            self.update_card(session);
        }
        self.evict_finished_agents();
    }

    /// Drop the buffers of finished agents off screen. A busy session
    /// would otherwise hold every agent's whole transcript in memory;
    /// opening one reads it back from its session file. Without a
    /// loader nothing could read it back, so every buffer stays.
    fn evict_finished_agents(&mut self) {
        if self.agent_loader.is_none() {
            return;
        }
        let finished: Vec<SessionId> = self
            .agent_buffers
            .keys()
            .copied()
            .filter(|session| Some(*session) != self.focus)
            .filter(|session| {
                self.agents.get(*session).is_some_and(|node| {
                    matches!(
                        node.state,
                        AgentState::Done | AgentState::Failed | AgentState::Cancelled
                    )
                })
            })
            .collect();
        for session in finished {
            self.agent_buffers.remove(&session);
            self.evicted_agents.insert(session);
        }
    }

    /// Apply a host event of agent `session`, whose buffer is `buffer`.
    /// Its state and usage only reach the agent tree, never the footer.
    /// Returns whether the agent's card may have changed.
    fn apply_agent_host_event(
        &mut self,
        session: SessionId,
        buffer: &SharedBuffer,
        event: HostEvent,
    ) -> bool {
        match event {
            HostEvent::PermissionRequested {
                request_id,
                tool_call_id,
                tool,
                input,
                grant,
                ..
            } => {
                let agent = self
                    .agents
                    .get(session)
                    .map(|node| (node.agent.clone(), node.description.clone()));
                self.push_approval(PendingApproval {
                    request_id,
                    session,
                    agent,
                    tool_call_id: tool_call_id.map(|id| id.to_string()),
                    tool,
                    input,
                    grant,
                });
                true
            }
            HostEvent::PermissionResolved { request_id } => {
                self.drop_permission(request_id);
                true
            }
            HostEvent::RunStarted => {
                self.set_card_phase(session, ToolPhase::Running);
                true
            }
            HostEvent::RunEnded { outcome } => {
                self.end_run(session, &outcome);
                self.set_card_time(session);
                true
            }
            HostEvent::Notice {
                level,
                text,
                transient: true,
            } => {
                let agent = self
                    .agents
                    .get(session)
                    .map_or("agent", |n| n.agent.as_str());
                let text = format!("{agent}: {text}");
                self.toast(level, text);
                false
            }
            HostEvent::Notice { level, text, .. } => {
                push_notice(buffer, level, text);
                false
            }
            HostEvent::ShellOutput { command, tail } => {
                show_running_shell(buffer, &command, &tail);
                false
            }
            HostEvent::ShellFinished {
                command,
                output,
                exit_code,
            } => {
                push_shell(buffer, &command, &output, exit_code);
                false
            }
            HostEvent::AgentSpawned { .. } => {
                self.set_card_phase(session, ToolPhase::Queued);
                true
            }
            HostEvent::UsageUpdated { .. } | HostEvent::RunTime { .. } => true,
            // Handled before this dispatch, in `apply_envelope`.
            HostEvent::PromptWithdrawn { .. }
            | HostEvent::Undone { .. }
            | HostEvent::PromptList { .. }
            | HostEvent::UsageReport(_)
            | HostEvent::StateChanged { .. }
            | HostEvent::TitleChanged { .. }
            | HostEvent::SessionChanged { .. }
            | HostEvent::SessionAdopted
            | HostEvent::OpenFailed
            | HostEvent::CompactionEnded
            | HostEvent::McpServers { .. }
            | HostEvent::AgentPaused { .. }
            // Only the main session asks questions.
            | HostEvent::QuestionAsked { .. }
            | HostEvent::QuestionClosed { .. } => false,
        }
    }

    /// The buffer that shows `session`: an agent's own buffer, else the
    /// main one.
    fn buffer_of(&self, session: SessionId) -> SharedBuffer {
        self.agent_buffers
            .get(&session)
            .map_or_else(|| Arc::clone(&self.root_buffer), Arc::clone)
    }

    /// Lists the agents a resumed conversation started, at every depth:
    /// `root`'s own agents come from `compacted` and `messages`, and
    /// each agent's own agents from that agent's stored transcript,
    /// read through the agent loader. Their transcripts are not kept;
    /// opening one reads it again.
    fn restore_agents(
        &mut self,
        root: SessionId,
        compacted: &[Arc<kage_core::Message>],
        messages: &[Arc<kage_core::Message>],
    ) {
        self.agents
            .restore(root, compacted.iter().chain(messages).map(AsRef::as_ref));
        let Some(load) = self.agent_loader.as_ref() else {
            return;
        };
        let mut pending: Vec<SessionId> = self
            .agents
            .under(root)
            .into_iter()
            .map(|(_, node)| node.session)
            .collect();
        let mut seen = std::collections::HashSet::new();
        while let Some(session) = pending.pop() {
            if !seen.insert(session) {
                continue;
            }
            let Some(own) = load(session) else {
                continue;
            };
            self.agents.restore(
                session,
                own.compacted_agents
                    .iter()
                    .chain(&own.messages)
                    .map(AsRef::as_ref),
            );
            pending.extend(
                self.agents
                    .under(session)
                    .into_iter()
                    .map(|(_, node)| node.session),
            );
        }
    }

    /// Point the transcript, the working row, the header and the input
    /// at agent `session`, when it is an agent under the main session.
    /// An agent of a resumed session first loads its stored transcript,
    /// which ends with the error a failed agent stopped on.
    pub(crate) fn focus_agent(&mut self, session: SessionId) {
        if !self.agent_buffers.contains_key(&session)
            && (self.evicted_agents.contains(&session)
                || self.agents.get(session).is_some_and(|n| n.restored))
        {
            let Some(crate::app::StoredAgent { messages, .. }) =
                self.agent_loader.as_ref().and_then(|load| load(session))
            else {
                self.notify("the agent's transcript could not be read");
                return;
            };
            let buffer = crate::events::shared_buffer();
            {
                let mut buf = lock(&buffer);
                let durations = crate::events::tool_durations(&messages);
                let timeline: Vec<kage_core::protocol::TimelineItem> = messages
                    .iter()
                    .map(|message| kage_core::protocol::TimelineItem::Message(Arc::clone(message)))
                    .collect();
                crate::events::populate_from_history(&mut buf, &timeline, &durations);
                if let Some(error) = self
                    .agents
                    .get(session)
                    .filter(|node| node.state == AgentState::Failed)
                    .and_then(|node| node.error.clone())
                {
                    buf.push_custom("kage:error", error, false);
                }
                buf.trim_scrollback();
            }
            self.annotate_edits(&buffer);
            self.agent_buffers.insert(session, buffer);
            self.evicted_agents.remove(&session);
        }
        if self.agent_buffers.contains_key(&session) {
            self.set_focus(Some(session));
        }
    }

    /// Go back one level from the agent on screen: to its parent when
    /// that is an agent, else to the main view.
    pub(crate) fn leave_agent(&mut self) {
        let parent = self
            .focus
            .and_then(|session| self.agents.get(session))
            .map(|node| node.parent)
            .filter(|parent| self.agents.get(*parent).is_some());
        match parent {
            Some(parent) => self.focus_agent(parent),
            None => self.set_focus(None),
        }
    }

    /// Show agent `focus`, or the main session for `None` (or an unknown
    /// agent). Each view keeps its own draft, and each buffer its own
    /// scroll, folds and block focus, so coming back finds the view as
    /// it was left. The search, the mouse selection, the context menu
    /// and the completion popup start over.
    pub(crate) fn set_focus(&mut self, focus: Option<SessionId>) {
        let target = focus.and_then(|s| self.agent_buffers.get(&s).map(|b| (s, Arc::clone(b))));
        let focus = target.as_ref().map(|(s, _)| *s);
        if focus == self.focus {
            return;
        }
        self.reset_session_ui();
        let draft = self.drafts.remove(&focus).unwrap_or_default();
        let left = self.input.swap_draft(draft);
        self.drafts.insert(self.focus, left);
        self.focus = focus;
        self.buffer = target.map_or_else(|| Arc::clone(&self.root_buffer), |(_, b)| b);
        self.draw_snapshot = None;
        lock(&self.buffer).invalidate_all_heights();
        self.evict_finished_agents();
    }

    /// Drop the per-view UI state a switch or a resume must not
    /// carry over: the search, the mouse selection and drag anchor,
    /// the context menu and the completion popup.
    pub(crate) fn reset_session_ui(&mut self) {
        self.discard_native_input();
        self.search_line = None;
        self.search_origin = None;
        self.search_pattern = None;
        self.refresh_search_matches();
        self.clear_selection();
        self.mouse_drag_anchor = None;
        self.context_menu = None;
        self.input_completion = None;
    }

    /// Whether agent `session` shares its call row with sibling
    /// agents of one swarm batch, so the row belongs to the `swarm`
    /// call and the children must not write onto it.
    fn row_is_batch(&self, node: &kage_core::protocol::AgentNode) -> bool {
        self.agents
            .under(node.parent)
            .into_iter()
            .filter(|(depth, n)| *depth == 1 && n.tool_call_id == node.tool_call_id)
            .count()
            > 1
    }

    /// Write agent `session`'s card into the `agent` tool row of its
    /// parent: what the agent does now, then its tool count and tokens.
    fn update_card(&self, session: SessionId) {
        let Some(node) = self.agents.get(session) else {
            return;
        };
        if self.row_is_batch(node) {
            // The row belongs to the `swarm` call and stays bare. A
            // card written before the batch formed, when the first
            // child still seemed alone, is stale: clear it.
            lock(&self.buffer_of(node.parent)).set_tool_progress(&node.tool_call_id.0, "");
            return;
        }
        let asking = self
            .pending_permission
            .iter()
            .chain(&self.permission_queue)
            .find(|a| a.session == session);
        let activity = if node.state == AgentState::Queued {
            "queued".to_owned()
        } else if let Some(approval) = asking {
            let label = describe(&approval.tool, &approval.input);
            let subject = if approval.tool == "shell" {
                format!("$ {}", label.target)
            } else {
                format!("{} {}", label.verb, label.target)
            };
            format!("Waiting for approval: {}", subject.trim_end())
        } else {
            agent_activity(&lock(&self.buffer_of(session)))
        };
        let tokens = node.usage.total.input + node.usage.total.output;
        let card = format!("{activity}\n{}", agent_stats(node.tool_calls, tokens));
        lock(&self.buffer_of(node.parent)).set_tool_progress(&node.tool_call_id.0, card);
    }

    /// Move agent `session`'s card to `phase`: queued while the running
    /// limit holds the agent back, running from its run's start, so the
    /// card's timer counts the agent's own run like its other views. A
    /// card whose result is in stays as it is.
    fn set_card_phase(&self, session: SessionId, phase: ToolPhase) {
        let Some(node) = self.agents.get(session) else {
            return;
        };
        // The row belongs to the `swarm` call, so the children never
        // rewrite its phase or time.
        let batch = self.row_is_batch(node);
        if batch {
            return;
        }
        // A spawn while the call already runs must not drag a running
        // row back to queued.
        if phase == ToolPhase::Queued
            && lock(&self.buffer_of(node.parent))
                .tool_phase(&node.tool_call_id.0)
                .is_some_and(|current| current == ToolPhase::Running)
        {
            return;
        }
        lock(&self.buffer_of(node.parent)).set_tool_phase(&node.tool_call_id.0, phase);
    }

    /// The result of `parent`'s call `id` arrived. When it started an
    /// agent, its card takes the agent's time.
    fn card_ended(&self, parent: SessionId, id: &ToolCallId) {
        let agent = self
            .agents
            .under(parent)
            .into_iter()
            .rev()
            .find(|(depth, node)| *depth == 1 && node.tool_call_id == *id)
            .map(|(_, node)| node.session);
        if let Some(agent) = agent {
            self.set_card_time(agent);
        }
    }

    /// Show agent `session`'s own run time on its finished card, the
    /// time the overlay, the pinned list and the breadcrumb show. Only
    /// the newest agent of its parent's call id owns the card, since
    /// providers may reuse call ids across turns.
    fn set_card_time(&self, session: SessionId) {
        let Some(node) = self.agents.get(session) else {
            return;
        };
        // The row belongs to the `swarm` call; child times belong on
        // the cards, and the row times the whole call.
        if self.row_is_batch(node) {
            return;
        }
        let owner = self
            .agents
            .under(node.parent)
            .into_iter()
            .rev()
            .find(|(depth, n)| *depth == 1 && n.tool_call_id == node.tool_call_id)
            .map(|(_, n)| n.session);
        if let (Some(elapsed), Some(true)) = (node.elapsed(), owner.map(|o| o == session)) {
            let ms = u64::try_from(elapsed.as_millis()).unwrap_or(u64::MAX);
            lock(&self.buffer_of(node.parent)).set_tool_duration(&node.tool_call_id.0, ms);
        }
    }

    fn toast(&self, level: NoticeLevel, text: String) {
        if let Some(toasts) = &self.toasts {
            let kind = match level {
                NoticeLevel::Info => ToastKind::Info,
                NoticeLevel::Success => ToastKind::Success,
                NoticeLevel::Warning => ToastKind::Warning,
                NoticeLevel::Error => ToastKind::Error,
            };
            toast::push_toast(
                toasts,
                Toast::with_kind(text, kind, toast::DEFAULT_TOAST_DURATION),
            );
        }
    }

    /// Queue `approval` for the panel and show its call as waiting. An
    /// edit whose file lacks the text to replace shows that note in
    /// place of a diff.
    fn push_approval(&mut self, approval: PendingApproval) {
        if let Some(id) = &approval.tool_call_id {
            let missing = self
                .edit_preview(&approval.tool, &approval.input)
                .filter(|diff| diff.added + diff.removed == 0);
            let shared = self.buffer_of(approval.session);
            let mut buffer = lock(&shared);
            buffer.set_tool_phase(id, ToolPhase::Waiting);
            if let Some(diff) = missing {
                buffer.set_tool_diff(id, diff);
            }
        }
        self.permission_queue.push_back(approval);
    }

    /// Close out a finished run of `session`: drop its approvals and
    /// stop its streaming and its tool rows. Other sessions' approvals
    /// stay. A run that completed settles the calls its agent never
    /// confirmed as done; an aborted run marks them interrupted. A
    /// focused agent turns read-only when its run ends, so the
    /// completion popup anchored to its input goes with it.
    fn end_run(&mut self, session: SessionId, outcome: &RunOutcome) {
        if self.focus == Some(session) {
            self.input_completion = None;
        }
        self.permission_queue.retain(|a| a.session != session);
        if self
            .pending_permission
            .as_ref()
            .is_some_and(|a| a.session == session)
        {
            self.advance_approvals();
        }
        let buffer = self.buffer_of(session);
        let mut buf = lock(&buffer);
        buf.finish_attempt();
        if matches!(outcome, RunOutcome::Completed) {
            buf.settle_run_tools();
        }
        buf.interrupt_running_tools();
    }

    /// Show the oldest waiting permission request once the screen is
    /// free. Returns whether a panel opened. An open inline band
    /// closes first, so an approval always wins over it, except the
    /// agents list, which shows above the approval.
    fn open_next_permission(&mut self) -> bool {
        if !self.permission_queue.is_empty() && self.ivy_surface != Some(IvySurface::Agents) {
            self.close_ivy();
        }
        if self.modal_open() {
            return false;
        }
        self.show_next_approval()
    }

    /// Close the panel on screen and show the next waiting request, if
    /// any.
    fn advance_approvals(&mut self) {
        self.approval_panel = None;
        self.pending_permission = None;
        self.show_next_approval();
    }

    fn show_next_approval(&mut self) -> bool {
        let Some(approval) = self.permission_queue.pop_front() else {
            return false;
        };
        let agent = approval
            .agent
            .as_ref()
            .map(|(name, task)| (name.as_str(), task.as_str()));
        let panel = crate::overlay::ApprovalPanel::new(
            &approval.tool,
            &approval.input,
            agent,
            Instant::now(),
        )
        .with_grant(&approval.grant)
        .with_diff(self.edit_preview(&approval.tool, &approval.input));
        if let Some(notice) = panel.parse_notice() {
            self.toast(NoticeLevel::Warning, format!("{}: {notice}", approval.tool));
        }
        self.invalidate_draft_bindings();
        self.approval_panel = Some(panel);
        self.pending_permission = Some(approval);
        true
    }

    /// The change a waiting `edit` call would make, as whole lines of
    /// its file, or a note that the file lacks the text to replace.
    /// `None` when the file cannot be read.
    fn edit_preview(&self, tool: &str, input: &serde_json::Value) -> Option<EditDiff> {
        if tool != "edit" {
            return None;
        }
        let path = input.get("path").and_then(serde_json::Value::as_str)?;
        let content = self.read_workdir_file(path)?;
        Some(
            file_edit_diff(input, &content, EditSide::Before).unwrap_or_else(|| EditDiff {
                lines: vec![BodyLine {
                    kind: LineKind::Marker,
                    text: format!("the text to replace is not in {path}"),
                }],
                ..EditDiff::default()
            }),
        )
    }

    /// Give the finished edits in `buffer` line diffs from their files.
    fn annotate_edits(&self, buffer: &SharedBuffer) {
        lock(buffer).annotate_edits(|path| self.read_workdir_file(path));
    }

    /// The text of `path`, relative to the working directory.
    fn read_workdir_file(&self, path: &str) -> Option<String> {
        let dir = self.completion_workdir.as_deref()?;
        std::fs::read_to_string(dir.join(path)).ok()
    }

    /// Forget a request that was answered elsewhere or abandoned. Its
    /// tool call goes back to the queue until the loop runs it.
    fn drop_permission(&mut self, request_id: RequestId) {
        let mut dropped = Vec::new();
        self.permission_queue.retain(|a| {
            let keep = a.request_id != request_id;
            if !keep {
                dropped.push((a.session, a.tool_call_id.clone()));
            }
            keep
        });
        if self
            .pending_permission
            .as_ref()
            .is_some_and(|a| a.request_id == request_id)
        {
            dropped.extend(
                self.pending_permission
                    .take()
                    .map(|a| (a.session, a.tool_call_id)),
            );
            self.advance_approvals();
        }
        for (session, id) in dropped {
            if let Some(id) = id {
                lock(&self.buffer_of(session)).set_tool_phase(&id, ToolPhase::Queued);
            }
        }
    }

    /// Show the conversation the main session switched to, with its
    /// agents, and forget the views of the one it left.
    fn session_changed(
        &mut self,
        timeline: &[kage_core::protocol::TimelineItem],
        compacted_agents: &[std::sync::Arc<kage_core::Message>],
    ) {
        // The common resume keeps the main view focused, so
        // `set_focus`'s same-view early return would skip these
        // resets; run them explicitly. The live draft belongs to the
        // old session and goes too, along with any agent view.
        self.reset_session_ui();
        self.clear_approvals();
        self.draft_generation = self.draft_generation.wrapping_add(1);
        self.opening = None;
        let _ = self.input.swap_draft(Draft::default());
        self.drafts.clear();
        self.focus = None;
        self.buffer = Arc::clone(&self.root_buffer);
        self.draw_snapshot = None;
        lock(&self.buffer).invalidate_all_heights();
        self.pending.clear();
        self.agents.clear();
        self.agent_buffers.clear();
        self.evicted_agents.clear();
        self.swarm_oneshot = None;
        self.pending_compaction_before = None;
        let messages: Vec<std::sync::Arc<kage_core::Message>> = timeline
            .iter()
            .filter_map(|item| match item {
                kage_core::protocol::TimelineItem::Message(message) => Some(Arc::clone(message)),
                kage_core::protocol::TimelineItem::Compaction(_) => None,
            })
            .collect();
        self.restore_agents(
            self.active_session.unwrap_or_default(),
            compacted_agents,
            &messages,
        );
        let durations = crate::events::tool_durations(&messages);
        {
            let mut buf = lock(&self.root_buffer);
            buf.clear();
            crate::events::populate_from_history(&mut buf, timeline, &durations);
        }
        self.annotate_edits(&self.root_buffer);
        self.on_session_changed();
    }

    /// Queue the questions an `ask_user_question` call of the main
    /// session asks, for the approval panel to ask in turn.
    fn question_asked(
        &mut self,
        request_id: RequestId,
        tool_call_id: Option<kage_core::ToolCallId>,
        questions: &[kage_core::protocol::Question],
    ) {
        let session = self.active_session.unwrap_or_default();
        self.push_approval(PendingApproval {
            request_id,
            session,
            agent: None,
            tool_call_id: tool_call_id.map(|id| id.to_string()),
            tool: kage_core::protocol::ASK_USER_QUESTION_TOOL.to_owned(),
            input: serde_json::json!({ "questions": questions }),
            grant: PermissionGrant::Tool,
        });
    }

    /// Drop the approval panel and every request waiting for it. A
    /// session switch takes the panels with it, so a request of the
    /// session left can never be answered from the new one.
    pub(crate) fn clear_approvals(&mut self) {
        self.approval_panel = None;
        self.pending_permission = None;
        self.permission_queue.clear();
    }

    /// Whether `session` is still part of the conversation on screen:
    /// the main session, or an agent under it.
    fn approval_session_current(&self, session: SessionId) -> bool {
        self.active_session == Some(session) || self.agents.get(session).is_some()
    }

    /// Send the answers to the questions on screen and show the next
    /// waiting request. A request of a session no longer on screen is
    /// ignored.
    pub(crate) fn answer_question(&mut self, answers: Option<Vec<Vec<String>>>) {
        if !self
            .pending_permission
            .as_ref()
            .is_some_and(|asked| self.approval_session_current(asked.session))
        {
            return;
        }
        let Some(asked) = self.pending_permission.take() else {
            return;
        };
        let _ = self.send_request(RunRequest::AnswerQuestion {
            request_id: asked.request_id,
            answers,
        });
        self.advance_approvals();
    }

    /// Answer the request on screen, unless it belongs to a session no
    /// longer on screen. Allowing the tool for the session or always
    /// also approves the waiting requests for the same tool in the same
    /// session, which the new rule covers. Plan mode asks before every
    /// command, so its requests are never batched.
    pub(crate) fn answer_permission(&mut self, decision: PermissionDecision) {
        if !self
            .pending_permission
            .as_ref()
            .is_some_and(|approval| self.approval_session_current(approval.session))
        {
            return;
        }
        let Some(approval) = self.pending_permission.take() else {
            return;
        };
        let mut answered = vec![(approval.clone(), decision)];
        if !self.plan_mode()
            && matches!(
                decision,
                PermissionDecision::AllowSession | PermissionDecision::AllowAlways
            )
        {
            let (same, rest) = std::mem::take(&mut self.permission_queue)
                .into_iter()
                .partition(|a| a.tool == approval.tool && a.session == approval.session);
            self.permission_queue = rest;
            answered.extend(
                same.into_iter()
                    .map(|a: PendingApproval| (a, PermissionDecision::AllowOnce)),
            );
        }
        for (approval, decision) in answered {
            let _ = self.send_request(RunRequest::ResolvePermission {
                request_id: approval.request_id,
                decision,
            });
            if let Some(id) = &approval.tool_call_id {
                let phase = if decision == PermissionDecision::Deny {
                    ToolPhase::Denied
                } else {
                    ToolPhase::Approved
                };
                lock(&self.buffer_of(approval.session)).set_tool_phase(id, phase);
            }
        }
        self.advance_approvals();
    }

    /// Deny the request on screen, then send `text` as a prompt to the
    /// session that asked, so it reads the denial and the instruction
    /// together at the next turn boundary. The draft and its
    /// attachments stay.
    pub(crate) fn answer_with_feedback(&mut self, text: String) {
        let agent = self
            .pending_permission
            .as_ref()
            .filter(|a| a.agent.is_some())
            .map(|a| a.session);
        self.answer_permission(PermissionDecision::Deny);
        self.send_prompt(text, Vec::new(), false, agent);
    }
}

/// Show a non-transient notice as a block in `buffer`.
fn push_notice(buffer: &SharedBuffer, level: NoticeLevel, text: String) {
    let kind = match level {
        NoticeLevel::Error => "kage:error",
        NoticeLevel::Info | NoticeLevel::Warning | NoticeLevel::Success => "kage:notify",
    };
    lock(buffer).push_custom(kind, text, false);
}

fn push_shell(buffer: &SharedBuffer, command: &str, output: &str, exit_code: Option<i32>) {
    crate::events::finish_shell(&mut lock(buffer), command, output, exit_code);
}

fn show_running_shell(buffer: &SharedBuffer, command: &str, tail: &str) {
    crate::events::show_running_shell(&mut lock(buffer), command, tail);
}

/// What an agent's card says it does: its running tool, else its latest
/// tool, described with the verb of the tool's phase.
pub(super) fn agent_activity(buffer: &crate::Buffer) -> String {
    let mut latest = None;
    for block in buffer.blocks().iter().rev() {
        match block.as_ref() {
            crate::Block::ToolCall {
                name, input, phase, ..
            } => {
                if *phase == ToolPhase::Running {
                    latest = Some((name, input, *phase));
                    break;
                }
                latest.get_or_insert((name, input, *phase));
            }
            crate::Block::ToolResult { .. } => {}
            _ if latest.is_some() => break,
            _ => {}
        }
    }
    let Some((name, input, phase)) = latest else {
        return "Working".to_owned();
    };
    let label = describe(name, input);
    format!("{} {}", label.verb_for(phase, false), label.target)
        .trim_end()
        .to_owned()
}
