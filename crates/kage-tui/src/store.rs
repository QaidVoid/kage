//! The TUI's store over an ACP connection.
//!
//! [`Store`] wraps the sans-IO [`kage_client::Client`]: the connection
//! feeds it the frames a kage agent sends and drains the [`Frame`]s to
//! answer, and the mirrored [`State`] is what the TUI draws. Every
//! `session/update` also folds into that session's [`SharedBuffer`],
//! the blocks the renderer walks, so live frames and the host's
//! replayed history run through one reducer that produces the same
//! shapes the engine path does in `events.rs`. A prompt echoes to the
//! other clients only, so the connection's own prompts never arrive
//! as frames: whoever submits one adds its bubble, as the engine path
//! does. The `_kage/ui` snapshot's plugin data is carried too:
//! [`Store::plugin_commands`] and [`Store::plugin_keymap`] translate
//! it into the shapes the command registry and the key router
//! consume.

use std::collections::{BTreeMap, HashSet};
use std::time::Instant;

use chrono::{DateTime, Local};
use kage_client::wire::{
    CompactionPhase, CompactionUpdate, ContentBlock, HISTORY_NOTICE_KIND, MessagePhase, NoticeTone,
    NoticeUpdate, SessionNotification, SessionUpdate, ToolCallContent, ToolCallMeta,
    ToolCallStatus, TurnFieldUpdate, TurnPhase, UiCommand, UiCommandArg,
};
use kage_client::{Change, Client, Frame, State, ToolCallItem};
use kage_core::keymap::{Keymap, MappingData};
use kage_core::protocol::{CompactionCounts, TurnField};
use kage_core::sync::lock;
use serde::Deserialize;
use serde_json::Value;

use crate::buffer::Buffer;
use crate::command::{OwnedArgSpec, PluginCommand};
use crate::events::{
    SharedBuffer, compaction_text, produced_media_label, provider_retry_text, push_user_text,
    shared_buffer,
};
use crate::notifications::SharedNotifications;
use crate::view::tool_view::ToolPhase;
use kage_core::protocol::NoticeLevel;

/// How far back a session's transcript has been paged.
#[derive(Debug, Default)]
struct HistoryState {
    cursor: Option<u64>,
    exhausted: bool,
    loading: bool,
    /// The request id of the page in flight, so an answer from a page
    /// the session no longer wants is dropped rather than landed.
    request: Option<u64>,
}

/// The TUI's mirror of one ACP connection: the client's state, plus
/// the buffer each session folds into.
#[derive(Default)]
pub struct Store {
    client: Client,
    notifications: SharedNotifications,
    buffers: BTreeMap<String, SharedBuffer>,
    history: BTreeMap<String, HistoryState>,
    /// Where diagnostics are logged, when the host wired one. The
    /// branches that would otherwise drop output silently name
    /// themselves here.
    host_log: Option<kage_plugin::SharedHostLog>,
    /// Session ids whose missing buffer was logged, so a subagent's
    /// updates, which fold nowhere by design, warn once each.
    no_buffer_warned: HashSet<String>,
    /// The keymap the attached `_kage/ui` builds into. Kept between
    /// rebuilds so its generation keeps rising and readers that cache
    /// on it notice each new snapshot.
    plugin_keymap: Keymap,
}

impl Store {
    /// A store that has sent nothing and heard nothing.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Replace the shared notification state with the application's handle.
    /// Transient host notices are recorded there instead of in the conversation.
    pub fn set_notifications(&mut self, notifications: SharedNotifications) {
        self.notifications = notifications;
    }

    /// Add a line to the conversation for something the host's packages
    /// or its background work reported.
    pub fn announce(&self, tone: NoticeTone, text: &str) {
        lock(&self.notifications).announce(notice_level(tone), "runtime", text);
    }

    /// Point diagnostics at a host log sink. Without one, a session
    /// update that folds nowhere stays silent.
    pub fn set_host_log(&mut self, host_log: kage_plugin::SharedHostLog) {
        self.host_log = Some(host_log);
    }

    /// Handles one incoming frame: the client mirrors the agent into
    /// its state, and a `session/update` folds into its session's
    /// buffer, which a replaced session gets fresh. Only a session
    /// shown through [`Self::shared_buffer`] or [`Self::reset_session`]
    /// has a buffer; the updates of any other, such as a subagent whose
    /// view the App builds itself, fold nowhere, and the first update
    /// of each such session is logged to the host log, when one is
    /// wired. Transient notices only enter shared notifications and
    /// leave client state untouched. Reports what moved.
    pub fn absorb(&mut self, frame: Frame) -> Vec<Change> {
        if let Frame::Notification { method, params } = &frame
            && method == "session/update"
            && let Ok(note) = serde_json::from_value::<SessionNotification>(params.clone())
        {
            if let SessionUpdate::Notice(notice) = &note.update
                && notice.transient
            {
                let mut notifications = lock(&self.notifications);
                if notice.tone == NoticeTone::Error {
                    notifications.report(NoticeLevel::Error, "host", &notice.text);
                } else {
                    notifications.flash(notice_level(notice.tone), "host", &notice.text);
                }
                return Vec::new();
            }
            if let SessionUpdate::SessionInfoUpdate(info) = &note.update
                && let Some(cursor) = info.history_cursor
            {
                self.seed_history_cursor(&note.session_id, cursor, info.history_end);
            }
            if !self.buffers.contains_key(&note.session_id) {
                if self.no_buffer_warned.insert(note.session_id.clone())
                    && let Some(log) = &self.host_log
                {
                    lock(log).log(
                        kage_plugin::LogLevel::Warn,
                        &format!(
                            "session {} has no buffer; {} update folded nowhere",
                            note.session_id,
                            update_kind(&note.update)
                        ),
                    );
                }
                return self.client.handle(frame);
            }
            if matches!(note.update, SessionUpdate::SessionReplaced(_)) {
                self.reset_session(&note.session_id);
            } else {
                apply_update(
                    &mut lock(&self.shared_buffer(&note.session_id)),
                    &note.update,
                );
            }
            let changes = self.client.handle(frame);
            let received = self
                .state()
                .session(&note.session_id)
                .and_then(kage_client::Session::received);
            lock(&self.shared_buffer(&note.session_id)).set_received(received);
            return changes;
        }
        self.client.handle(frame)
    }

    /// The frames to send, in the order they were produced, drained by
    /// the call.
    pub fn take_outgoing(&mut self) -> Vec<Frame> {
        self.client.take_outgoing()
    }

    /// The client the store mirrors, for the connection to issue its
    /// commands through: prompts, answers and the rest.
    pub fn client(&mut self) -> &mut Client {
        &mut self.client
    }

    /// The state as the handled frames left it.
    #[must_use]
    pub fn state(&self) -> &State {
        self.client.state()
    }

    /// The buffer `session_id` folds into, made on first use, which
    /// shows the session: only a shown session's updates are folded.
    /// Hand it to the renderer and keep absorbing: frames that land
    /// later show up in it.
    pub fn shared_buffer(&mut self, session_id: &str) -> SharedBuffer {
        self.buffers
            .entry(session_id.to_owned())
            .or_insert_with(shared_buffer)
            .clone()
    }

    /// A fresh buffer for `session_id`, dropping what it held: a
    /// replaced or reloaded session replays over a clean slate.
    /// Handles taken before keep the old blocks, so hand the returned
    /// one to the renderer.
    pub fn reset_session(&mut self, session_id: &str) -> SharedBuffer {
        let fresh = shared_buffer();
        self.buffers.insert(session_id.to_owned(), fresh.clone());
        self.history.remove(session_id);
        fresh
    }

    /// Drops the buffer of `session_id`, a session this side closed.
    /// Handles taken before keep its blocks.
    pub fn forget_session(&mut self, session_id: &str) {
        self.buffers.remove(session_id);
        self.history.remove(session_id);
    }

    /// The cursor of `session_id`'s next older page, `None` before the
    /// first page or once the start is reached.
    #[must_use]
    pub fn history_cursor(&self, session_id: &str) -> Option<u64> {
        if let Some(buffer) = self.buffers.get(session_id) {
            let buffer = lock(buffer);
            if buffer.history_seeded() {
                return buffer.history_cursor();
            }
        }
        self.history.get(session_id).and_then(|state| state.cursor)
    }

    /// Seeds the cursor of `session_id`'s next older page from the
    /// window a load replayed, so the first page starts just before
    /// that window even when the session grew since. `end` is the
    /// cursor just after the window, where a trim that drops it moves
    /// the next page. A cursor of `0` means the window began at the
    /// start, so no older page exists.
    fn seed_history_cursor(&mut self, session_id: &str, cursor: u64, end: Option<u64>) {
        let cursor = (cursor > 0).then_some(cursor);
        let state = self.history.entry(session_id.to_owned()).or_default();
        state.cursor = cursor;
        state.exhausted = cursor.is_none();
        state.loading = false;
        state.request = None;
        if let Some(buffer) = self.buffers.get(session_id) {
            lock(buffer).seed_history(cursor, end);
        }
    }

    /// Whether `session_id` has no older transcript left to load. A
    /// page the buffer still holds names the next cursor, so trimming
    /// that page away reopens the history it had reached the start of.
    #[must_use]
    pub fn history_exhausted(&self, session_id: &str) -> bool {
        if let Some(buffer) = self.buffers.get(session_id) {
            let buffer = lock(buffer);
            if buffer.history_seeded() && buffer.history_cursor().is_some() {
                return false;
            }
        }
        self.history
            .get(session_id)
            .is_some_and(|state| state.exhausted)
    }

    /// Claims the next older page of `session_id`, so one scroll does
    /// not send the same request twice. False when a page is already
    /// in flight, the start was reached, or the opening window has not
    /// seeded the buffer yet, so a scroll before the session load
    /// completes is a no-op. A trim that dropped the page which
    /// reached the start leaves a cursor in the buffer, so that page
    /// can be fetched again. Pair the claim with
    /// [`Self::record_history_request`] once the request has its id.
    pub fn begin_history_load(&mut self, session_id: &str) -> bool {
        if self
            .history
            .get(session_id)
            .is_some_and(|state| state.loading)
        {
            return false;
        }
        let (cursor, exhausted) = self
            .history
            .get(session_id)
            .map_or((None, false), |state| (state.cursor, state.exhausted));
        let seeded = self
            .buffers
            .get(session_id)
            .is_some_and(|buffer| lock(buffer).history_seeded());
        if !seeded || (cursor.is_none() && !exhausted) {
            return false;
        }
        if exhausted {
            let reopened = self.buffers.get(session_id).is_some_and(|buffer| {
                let buffer = lock(buffer);
                buffer.history_seeded() && buffer.history_cursor().is_some()
            });
            if !reopened {
                return false;
            }
        }
        let state = self.history.entry(session_id.to_owned()).or_default();
        state.loading = true;
        state.request = None;
        state.exhausted = false;
        true
    }

    /// Names the request the claimed page went out under, so only its
    /// answer can land. A page requested before a reset or a new
    /// opening window no longer matches and is dropped.
    pub fn record_history_request(&mut self, session_id: &str, request: u64) {
        let state = self.history.entry(session_id.to_owned()).or_default();
        if state.loading {
            state.request = Some(request);
        }
    }

    /// Whether `session_id` still has an older-page request in flight.
    /// A reset session drops the claim, so a page that lands afterwards
    /// is stale and must not be prepended to the fresh transcript.
    #[must_use]
    pub fn is_history_loading(&self, session_id: &str) -> bool {
        self.history
            .get(session_id)
            .is_some_and(|state| state.loading)
    }

    /// Records a landed page's cursor and releases the load claim. False
    /// when `request` is not the page the session is waiting for, so a
    /// stale answer leaves the state untouched.
    pub fn finish_history_load(
        &mut self,
        session_id: &str,
        request: u64,
        cursor: Option<u64>,
    ) -> bool {
        let Some(state) = self.history.get_mut(session_id) else {
            return false;
        };
        if !state.loading || state.request != Some(request) {
            return false;
        }
        state.loading = false;
        state.request = None;
        state.cursor = cursor;
        state.exhausted = cursor.is_none();
        true
    }

    /// Releases a failed page's claim so a later scroll tries again. A
    /// stale failure leaves the claim of the page still wanted alone.
    pub fn abort_history_load(&mut self, session_id: &str, request: u64) {
        if let Some(state) = self.history.get_mut(session_id)
            && state.request == Some(request)
        {
            state.loading = false;
            state.request = None;
            state.exhausted = state.cursor.is_none();
        }
    }

    /// Puts one older page of `session_id`'s transcript in front of
    /// its buffer, naming the cursor the page begins at, and removes a
    /// leading opening-window notice the page makes wrong. Reports
    /// whether any block was added.
    pub fn prepend_history(
        &mut self,
        session_id: &str,
        updates: &[SessionUpdate],
        cursor: Option<u64>,
    ) -> bool {
        if !self.buffers.contains_key(session_id) {
            return false;
        }
        let mut scratch = Buffer::new();
        for update in updates {
            apply_update(&mut scratch, update);
        }
        let blocks = scratch.take();
        let count = blocks.len();
        let shared = self.shared_buffer(session_id);
        let mut buffer = lock(&shared);
        buffer.remove_leading_custom(HISTORY_NOTICE_KIND);
        if count == 0 {
            buffer.note_history_page(0, cursor);
            return false;
        }
        buffer.prepend_blocks(blocks);
        buffer.note_history_page(count, cursor);
        true
    }

    /// Ends every still-running tool call in every buffer: the
    /// connection closed, so no update will finish them.
    pub fn interrupt_running(&mut self) {
        for buffer in self.buffers.values() {
            let mut buffer = lock(buffer);
            buffer.finish_attempt();
            buffer.interrupt_running_tools();
        }
    }

    /// The plugin commands the attached `_kage/ui` offers, in the
    /// shapes the command registry consumes. Empty without an
    /// attachment.
    #[must_use]
    pub fn plugin_commands(&self) -> Vec<PluginCommand> {
        let Some(ui) = self.state().plugin_ui.as_ref() else {
            return Vec::new();
        };
        ui.commands.iter().map(plugin_command).collect()
    }

    /// The keymap the attached `_kage/ui` offers, rebuilt from the
    /// snapshot's mappings. `None` without an attachment, or when the
    /// mappings do not rebuild, so a broken snapshot cannot half
    /// replace what the App routes with. The generation rises with
    /// every rebuilt snapshot, so a changed one never reads as the
    /// table a consumer already cached.
    pub fn plugin_keymap(&mut self) -> Option<Keymap> {
        let ui = self.state().plugin_ui.as_ref()?;
        let mappings = ui
            .keymap
            .iter()
            .map(MappingData::deserialize)
            .collect::<Result<Vec<_>, _>>()
            .ok()?;
        // `replace_with` builds the whole table before it swaps it in,
        // so a mapping that fails leaves the previous state alone.
        self.plugin_keymap.replace_with(&mappings).ok()?;
        Some(self.plugin_keymap.clone())
    }
}

/// Fold one `session/update` into `buf`, the shapes the engine path
/// produces in `events.rs`. Kinds the transcript does not draw, such
/// as command lists, leave it alone. A `tool_call_update` without
/// `raw_input` keeps the input it showed.
fn apply_update(buf: &mut Buffer, update: &SessionUpdate) {
    match update {
        SessionUpdate::Message(message) => match message.phase {
            MessagePhase::Start => buf.start_attempt(&message.message_id),
            MessagePhase::End => buf.end_attempt(&message.message_id),
        },
        SessionUpdate::ProviderRetry(retry) => {
            if let Some(id) = retry.message_id.as_deref() {
                buf.discard_attempt(Some(id));
            }
            buf.replace_or_push_custom(
                "kage:retry",
                provider_retry_text(
                    retry.attempt,
                    retry.max_attempts,
                    retry.wait_secs,
                    retry.wait_ms,
                    retry.requested_secs,
                    &retry.error,
                ),
            );
        }
        SessionUpdate::UserMessageChunk(chunk) => push_chunk(buf, &chunk.content),
        SessionUpdate::AgentMessageChunk(chunk) => match chunk.content.as_text() {
            Some(text) => buf.stream_assistant_delta(text, Instant::now()),
            None => {
                if let ContentBlock::Image(blob) | ContentBlock::Audio(blob) = &chunk.content {
                    buf.push_provider_media(produced_media_label(
                        &blob.mime_type,
                        blob.data.len() / 4 * 3,
                    ));
                }
            }
        },
        SessionUpdate::AgentThoughtChunk(chunk) => {
            if let Some(text) = chunk.content.as_text() {
                buf.append_thinking_delta(text);
            }
        }
        SessionUpdate::ToolCall(call) => {
            buf.upsert_tool_call(
                call.tool_call_id.clone(),
                call.title.clone(),
                call.raw_input.clone().unwrap_or(Value::Null),
            );
            if !is_terminal(Some(call.status)) {
                set_status(buf, &call.tool_call_id, Some(call.status));
            }
            buf.set_edit_result(&call.tool_call_id, call.raw_output.as_ref());
            land_result(
                buf,
                &call.tool_call_id,
                Some(call.status),
                &call.content,
                meta_duration(call.meta.as_ref()),
            );
        }
        SessionUpdate::ToolCallUpdate(update) => apply_tool_update(buf, update),
        SessionUpdate::Plan(plan) => push_plan(buf, &plan.entries),
        SessionUpdate::Shell(shell) if shell.finished => crate::events::finish_shell(
            buf,
            &shell.command,
            shell.output.as_deref().unwrap_or_default(),
            shell.exit_code,
        ),
        SessionUpdate::Shell(shell) => crate::events::show_running_shell(
            buf,
            &shell.command,
            shell.tail.as_deref().unwrap_or_default(),
        ),
        SessionUpdate::Turn(turn) if turn.phase == TurnPhase::End => {
            buf.finish_attempt();
            close_turn(buf, turn.turn.as_ref(), turn.took_ms, turn.at);
        }
        SessionUpdate::Run(run) => close_turn(buf, run.turn.as_ref(), run.took_ms, run.at),
        SessionUpdate::TurnField(update) => set_turn_field(buf, update),
        SessionUpdate::Notice(notice) => push_notice(buf, notice),
        SessionUpdate::Compaction(compaction) => push_compaction(buf, compaction),
        _ => {}
    }
}

/// Close a turn that says how long it took.
fn close_turn(buf: &mut Buffer, turn: Option<&String>, took_ms: Option<u64>, at: Option<i64>) {
    if let Some(took) = took_ms {
        let at = at.and_then(|at| DateTime::from_timestamp(at, 0));
        buf.close_turn(turn.cloned(), took, at.map_or_else(Local::now, Into::into));
    }
}

fn set_turn_field(buf: &mut Buffer, update: &TurnFieldUpdate) {
    let field = TurnField {
        package: update.package.clone(),
        name: update.name.clone(),
        text: update.text.clone(),
    };
    buf.set_turn_field(&update.turn, field);
}

/// Record a compaction that finished.
fn push_compaction(buf: &mut Buffer, compaction: &CompactionUpdate) {
    if compaction.phase != CompactionPhase::Complete {
        return;
    }
    let counts = compaction.summarized.map(|summarized| CompactionCounts {
        summarized: usize::try_from(summarized).unwrap_or(0),
        kept: usize::try_from(compaction.kept.unwrap_or(0)).unwrap_or(0),
    });
    let tokens = match (compaction.before, compaction.after) {
        (Some(before), Some(after)) => Some((before, after)),
        _ => None,
    };
    buf.push_custom(
        "kage:compaction",
        compaction_text(counts, tokens, compaction.summary.as_deref().unwrap_or("")),
        true,
    );
}

/// Refresh a tool call's arguments, progress and terminal result.
fn apply_tool_update(buf: &mut Buffer, update: &kage_client::wire::ToolCallUpdate) {
    if let Some(input) = &update.raw_input {
        match &update.title {
            Some(title) => {
                buf.upsert_tool_call(update.tool_call_id.clone(), title.clone(), input.clone());
            }
            None => {
                buf.refresh_tool_input(update.tool_call_id.clone(), input.clone());
            }
        }
    }
    if !is_terminal(update.status) {
        set_status(buf, &update.tool_call_id, update.status);
        if let Some(content) = &update.content {
            buf.set_tool_progress(&update.tool_call_id, content_text(content));
        }
    }
    buf.set_edit_result(&update.tool_call_id, update.raw_output.as_ref());
    land_result(
        buf,
        &update.tool_call_id,
        update.status,
        update.content.as_deref().unwrap_or_default(),
        meta_duration(update.meta.as_ref()),
    );
}

/// The call id prefix of the `todo_list` rows [`push_plan`] adds.
const PLAN_CALL_PREFIX: &str = "acp-plan-";

/// An ACP `plan` is the agent's todo list, so it shows as one: a
/// `todo_list` row the todo strip reads, the way kage's own calls
/// render. kage's engine mirrors each of its `todo_list` calls as a
/// plan, so a session with such calls already shows every list it
/// sends. Otherwise a plan that changes nothing on the strip, or an
/// empty one before any list was shown, adds nothing.
fn push_plan(buf: &mut Buffer, entries: &[Value]) {
    let own_calls = buf.blocks().iter().any(|block| {
        matches!(
            block.as_ref(),
            crate::buffer::Block::ToolCall { name, call_id, .. }
                if name == crate::view::todo::TODO_TOOL && !call_id.starts_with(PLAN_CALL_PREFIX)
        )
    });
    if own_calls {
        return;
    }
    let todos: Vec<Value> = entries
        .iter()
        .filter_map(|entry| {
            let title = entry.get("content")?.as_str()?.trim();
            if title.is_empty() {
                return None;
            }
            let status = match entry.get("status").and_then(Value::as_str) {
                Some("completed") => "done",
                Some("in_progress") => "in_progress",
                _ => "pending",
            };
            Some(serde_json::json!({"title": title, "status": status}))
        })
        .collect();
    let shown = crate::view::todo::from_blocks(buf.blocks());
    if todos.is_empty() && shown.progress().is_none() {
        return;
    }
    let input = serde_json::json!({ "todos": todos });
    if crate::view::todo::from_input(&input).is_some_and(|strip| strip == shown) {
        return;
    }
    let id = format!("{PLAN_CALL_PREFIX}{}", buf.blocks().len());
    buf.push_tool_call(id.clone(), crate::view::todo::TODO_TOOL, input);
    buf.set_tool_phase(&id, ToolPhase::Done);
}

/// A user chunk: text becomes the user bubble, anything else falls to
/// [`push_media`].
fn push_chunk(buf: &mut Buffer, content: &ContentBlock) {
    match content.as_text() {
        Some(text) => push_user_text(buf, text.to_owned()),
        None => push_media(buf, content),
    }
}

/// An image or audio chunk becomes a labelled block; other non-text
/// content does not read in the transcript.
fn push_media(buf: &mut Buffer, content: &ContentBlock) {
    let (ContentBlock::Image(blob) | ContentBlock::Audio(blob)) = content else {
        return;
    };
    let label = produced_media_label(&blob.mime_type, blob.data.len() / 4 * 3);
    buf.push_custom("kage:image", label, false);
}

/// Move the call to the phase its wire status renders as. A status
/// this build does not know stays queued, so an unknown state cannot
/// look like a result. A running call stays as it started, so its timer
/// keeps counting.
fn set_status(buf: &mut Buffer, call_id: &str, status: Option<ToolCallStatus>) {
    let Some(status) = status else {
        return;
    };
    let phase = match status {
        ToolCallStatus::Pending | ToolCallStatus::Unknown => ToolPhase::Queued,
        ToolCallStatus::InProgress => ToolPhase::Running,
        ToolCallStatus::Completed => ToolPhase::Done,
        ToolCallStatus::Failed => ToolPhase::Failed,
    };
    if phase == ToolPhase::Running && buf.tool_phase(call_id) == Some(ToolPhase::Running) {
        return;
    }
    buf.set_tool_phase(call_id, phase);
}

/// Whether `status` ends the call. Its result sets the final phase,
/// which keeps a denial a denial rather than a failure.
fn is_terminal(status: Option<ToolCallStatus>) -> bool {
    matches!(
        status,
        Some(ToolCallStatus::Completed | ToolCallStatus::Failed)
    )
}

/// Push the call's result once its status says it has one, then the
/// image and audio its content carried, as the engine path does after
/// a result. Only an open call takes one, so a repeated terminal
/// update adds nothing.
fn land_result(
    buf: &mut Buffer,
    call_id: &str,
    status: Option<ToolCallStatus>,
    content: &[ToolCallContent],
    took_ms: Option<u64>,
) {
    let Some(status) = status else {
        return;
    };
    if !matches!(status, ToolCallStatus::Completed | ToolCallStatus::Failed)
        || buf.tool_phase(call_id).is_none()
    {
        return;
    }
    buf.push_tool_result_with_duration(
        call_id,
        content_text(content),
        status == ToolCallStatus::Failed,
        took_ms,
    );
    for item in content {
        if let ToolCallContent::Content(chunk) = item {
            push_media(buf, &chunk.content);
        }
    }
}

/// The text across the content's chunks: text itself, an embedded
/// resource's text, and a resource link as its name and uri. Diffs and
/// terminals do not read as text.
fn content_text(content: &[ToolCallContent]) -> String {
    content
        .iter()
        .filter_map(|item| match item {
            ToolCallContent::Content(chunk) => ToolCallItem::block_text(&chunk.content),
            _ => None,
        })
        .collect::<Vec<_>>()
        .join("\n")
}

/// The `durationMs` a kage agent reports about its own call, when it
/// does.
fn meta_duration(meta: Option<&ToolCallMeta>) -> Option<u64> {
    meta.and_then(|meta| meta.kage.duration_ms)
}

/// Translate one snapshot command into the shape the command registry
/// consumes.
fn plugin_command(command: &UiCommand) -> PluginCommand {
    PluginCommand {
        name: command.name.clone(),
        aliases: command.aliases.clone(),
        is_override: command.overrides,
        description: command.description.clone(),
        args: command.args.iter().map(plugin_arg).collect(),
    }
}

/// Translate one snapshot argument spec. A kind this TUI does not
/// know takes optional free text, so the command still runs.
fn plugin_arg(arg: &UiCommandArg) -> OwnedArgSpec {
    match arg {
        UiCommandArg::Text {
            name,
            optional,
            hint,
        } => OwnedArgSpec::Text {
            name: name.clone(),
            optional: *optional,
            hint: hint.clone(),
        },
        UiCommandArg::Choice {
            name,
            values,
            optional,
        } => OwnedArgSpec::Choice {
            name: name.clone(),
            values: values.clone(),
            optional: *optional,
        },
        UiCommandArg::Path { name, optional } => OwnedArgSpec::Path {
            name: name.clone(),
            optional: *optional,
        },
        UiCommandArg::Session { name, optional } => OwnedArgSpec::Session {
            name: name.clone(),
            optional: *optional,
        },
        UiCommandArg::Flag { name } => OwnedArgSpec::Flag { name: name.clone() },
        UiCommandArg::Unknown => OwnedArgSpec::Text {
            name: "arg".to_owned(),
            optional: true,
            hint: String::new(),
        },
    }
}

/// The `sessionUpdate` tag of `update`, for diagnostics.
fn update_kind(update: &SessionUpdate) -> String {
    serde_json::to_value(update)
        .ok()
        .and_then(|value| {
            value
                .get("sessionUpdate")
                .and_then(Value::as_str)
                .map(str::to_owned)
        })
        .unwrap_or_else(|| "unknown".to_owned())
}

/// Adds a notice that belongs to the conversation. An informational one
/// takes the place of another of its kind right before it.
fn push_notice(buf: &mut Buffer, notice: &NoticeUpdate) {
    let level = notice_level(notice.tone);
    match (level, notice.kind.as_deref()) {
        (NoticeLevel::Error, _) | (NoticeLevel::Warning, None) => {
            buf.push_custom(crate::notifications::block_kind(level), &notice.text, false);
        }
        (_, kind) => buf.replace_or_push_custom(kind.unwrap_or("kage:notify"), &notice.text),
    }
}

const fn notice_level(tone: NoticeTone) -> NoticeLevel {
    match tone {
        NoticeTone::Info => NoticeLevel::Info,
        NoticeTone::Warn => NoticeLevel::Warning,
        NoticeTone::Error => NoticeLevel::Error,
        NoticeTone::Success => NoticeLevel::Success,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::buffer::{Block, MAX_BLOCKS};
    use kage_client::{PermissionDecision, RequestId};
    use kage_core::keymap::RhsData;
    use serde_json::json;
    use std::sync::{Arc, Mutex};

    /// A sink recording its log lines, for the diagnostics tests.
    #[derive(Clone, Default)]
    struct RecordingLog(Arc<Mutex<Vec<String>>>);

    impl kage_plugin::HostLog for RecordingLog {
        fn notify(&mut self, _message: &str) {}

        fn log(&mut self, _level: kage_plugin::LogLevel, message: &str) {
            self.0.lock().unwrap().push(message.to_owned());
        }
    }

    /// A store with its diagnostics pointed at a recorded log.
    fn store_with_log() -> (Store, Arc<Mutex<Vec<String>>>) {
        let recorded = Arc::new(Mutex::new(Vec::new()));
        let log = RecordingLog(Arc::clone(&recorded));
        let mut store = Store::new();
        store.set_host_log(Arc::new(Mutex::new(
            Box::new(log) as Box<dyn kage_plugin::HostLog + Send>
        )));
        (store, recorded)
    }

    /// A session whose buffer the store never took has its updates
    /// logged once, naming the session and the update kind.
    #[test]
    fn an_update_without_a_buffer_is_logged_once() {
        let (mut store, recorded) = store_with_log();
        let text = json!({"content": {"type": "text", "text": "hi"}});
        store.absorb(update("agent-1", "agent_message_chunk", &text));
        store.absorb(update("agent-1", "agent_thought_chunk", &text));
        let lines = lock(&recorded);
        assert_eq!(lines.len(), 1);
        assert!(lines[0].contains("agent-1"));
        assert!(lines[0].contains("agent_message_chunk"));
    }

    /// A shown session folds its updates and logs nothing.
    #[test]
    fn a_shown_session_logs_nothing() {
        let (mut store, recorded) = store_with_log();
        store.shared_buffer("s1");
        store.absorb(update(
            "s1",
            "agent_message_chunk",
            &json!({"content": {"type": "text", "text": "hi"}}),
        ));
        assert!(lock(&recorded).is_empty());
        assert_eq!(lock(&store.shared_buffer("s1")).blocks().len(), 1);
    }

    /// A store showing `session`, as the pump shows the session on
    /// screen.
    fn shown(session: &str) -> Store {
        let mut store = Store::new();
        store.shared_buffer(session);
        store
    }

    /// A `session/update` notification for `session`.
    fn update(session: &str, kind: &str, fields: &Value) -> Frame {
        let mut params = json!({"sessionId": session, "update": {"sessionUpdate": kind}});
        let object = params["update"].as_object_mut().unwrap();
        for (key, value) in fields.as_object().unwrap() {
            object.insert(key.clone(), value.clone());
        }
        Frame::Notification {
            method: "session/update".to_owned(),
            params,
        }
    }

    /// The kinds of the blocks a session folded into.
    fn kinds(buffer: &Buffer) -> Vec<String> {
        buffer
            .blocks()
            .iter()
            .map(|block| match block.as_ref() {
                Block::User { .. } => "user".to_owned(),
                Block::Assistant { .. } => "assistant".to_owned(),
                Block::Thinking { .. } => "thinking".to_owned(),
                Block::ToolCall { name, .. } => format!("call:{name}"),
                Block::ToolResult { name, .. } => format!("result:{name}"),
                Block::Custom { kind, .. } => kind.clone(),
                Block::Turn { .. } => "turn".to_owned(),
            })
            .collect()
    }

    /// The progress text of the first tool call in `buffer`.
    fn progress(buffer: &Buffer) -> String {
        buffer
            .blocks()
            .iter()
            .find_map(|block| match block.as_ref() {
                Block::ToolCall { progress, .. } => Some(progress.clone()),
                _ => None,
            })
            .expect("a tool call")
    }

    #[test]
    fn answers_to_the_user_flash_and_only_failures_become_lines() {
        for (tone, level) in [
            ("info", NoticeLevel::Info),
            ("warn", NoticeLevel::Warning),
            ("error", NoticeLevel::Error),
            ("success", NoticeLevel::Success),
        ] {
            let mut store = shown("s1");
            let notifications = crate::shared_notifications();
            store.set_notifications(notifications.clone());
            let before = store.state().clone();
            let changes = store.absorb(update(
                "s1",
                "_kage/notice",
                &json!({"tone": tone, "text": "answer", "transient": true}),
            ));
            assert!(changes.is_empty());
            assert_eq!(store.state(), &before);
            assert!(kinds(&lock(&store.shared_buffer("s1"))).is_empty());
            let mut state = lock(&notifications);
            assert_eq!(state.history[0].level, level);
            let failed = level == NoticeLevel::Error;
            assert_eq!(state.current_flash().is_none(), failed, "{tone}");
            assert_eq!(state.take_lines().len(), usize::from(failed), "{tone}");
        }
    }

    #[test]
    fn contextual_notices_remain_inline_without_notifications() {
        for transient in [None, Some(false)] {
            for (tone, block_kind) in [
                ("info", "kage:notify"),
                ("warn", "kage:warning"),
                ("error", "kage:error"),
            ] {
                let mut store = shown("s1");
                let notifications = crate::shared_notifications();
                store.set_notifications(notifications.clone());
                let mut fields = json!({"tone": tone, "text": "contextual detail"});
                if let Some(transient) = transient {
                    fields["transient"] = json!(transient);
                }
                store.absorb(update("s1", "_kage/notice", &fields));
                let buffer = store.shared_buffer("s1");
                assert_eq!(kinds(&lock(&buffer)), [block_kind]);
                assert!(matches!(
                    store.state().session("s1").unwrap().items.as_slice(),
                    [kage_client::TranscriptItem::Notice { text, .. }] if text == "contextual detail"
                ));
                assert!(lock(&notifications).history.is_empty());
            }
        }
    }

    #[test]
    fn retry_without_message_id_preserves_the_active_attempt() {
        let mut store = shown("s1");
        store.absorb(update(
            "s1",
            "_kage/message",
            &json!({"messageId": "active", "phase": "start"}),
        ));
        store.absorb(update(
            "s1",
            "agent_message_chunk",
            &json!({"content": {"type": "text", "text": "keep output"}}),
        ));
        store.absorb(update(
            "s1",
            "_kage/provider_retry",
            &json!({
                "attempt": 1, "maxAttempts": 3, "waitSecs": 0, "waitMs": 25, "error": "busy",
            }),
        ));
        let handle = store.shared_buffer("s1");
        assert_eq!(kinds(&lock(&handle)), ["assistant", "kage:retry"]);
        assert!(
            matches!(lock(&handle).blocks()[0].as_ref(), Block::Assistant { text, .. } if text == "keep output")
        );
        store.absorb(update(
            "s1",
            "_kage/provider_retry",
            &json!({
                "messageId": "active", "attempt": 2, "maxAttempts": 3,
                "waitSecs": 0, "waitMs": 25, "error": "busy",
            }),
        ));
        assert_eq!(kinds(&lock(&handle)), ["kage:retry"]);
    }

    #[test]
    fn terminal_turn_and_disconnect_retain_output_without_stale_ownership() {
        for disconnect in [false, true] {
            let mut store = shown("s1");
            store.absorb(update(
                "s1",
                "_kage/message",
                &json!({"messageId": "old", "phase": "start"}),
            ));
            store.absorb(update(
                "s1",
                "agent_message_chunk",
                &json!({"content": {"type": "text", "text": "retained partial"}}),
            ));
            if disconnect {
                store.interrupt_running();
            } else {
                store.absorb(update("s1", "_kage/turn", &json!({"phase": "end"})));
            }
            let handle = store.shared_buffer("s1");
            lock(&handle).discard_attempt(None);
            assert!(
                matches!(lock(&handle).blocks()[0].as_ref(), Block::Assistant { text, live: false } if text == "retained partial")
            );
            store.absorb(update(
                "s1",
                "_kage/provider_retry",
                &json!({
                    "messageId": "old", "attempt": 1, "maxAttempts": 3,
                    "waitSecs": 0, "waitMs": 25, "error": "busy",
                }),
            ));
            assert_eq!(kinds(&lock(&handle)), ["assistant", "kage:retry"]);
        }
    }

    #[test]
    fn provider_retry_rolls_back_mixed_attempt_without_losing_completed_output() {
        let mut store = shown("s1");
        for (kind, fields) in [
            (
                "user_message_chunk",
                json!({"content": {"type": "text", "text": "prompt"}}),
            ),
            (
                "_kage/message",
                json!({"messageId": "same", "phase": "start"}),
            ),
            (
                "agent_message_chunk",
                json!({"content": {"type": "text", "text": "complete"}}),
            ),
            (
                "tool_call",
                json!({"toolCallId": "call", "title": "read", "status": "pending", "rawInput": {"path": "old"}}),
            ),
            (
                "_kage/message",
                json!({"messageId": "same", "phase": "end"}),
            ),
            (
                "_kage/message",
                json!({"messageId": "same", "phase": "start"}),
            ),
            (
                "agent_thought_chunk",
                json!({"content": {"type": "text", "text": "thinking"}}),
            ),
            (
                "agent_message_chunk",
                json!({"content": {"type": "text", "text": "discard"}}),
            ),
            (
                "agent_message_chunk",
                json!({"content": {"type": "image", "mimeType": "image/png", "data": "YWJj"}}),
            ),
            (
                "tool_call",
                json!({"toolCallId": "call", "title": "read", "status": "pending", "rawInput": {"path": "bad"}}),
            ),
            (
                "_kage/notice",
                json!({"tone": "info", "text": "keep notice"}),
            ),
        ] {
            store.absorb(update("s1", kind, &fields));
        }
        store.absorb(update(
            "s1",
            "_kage/provider_retry",
            &json!({
                "messageId": "same", "attempt": 1, "maxAttempts": 3,
                "waitSecs": 0, "waitMs": 25, "error": "busy",
            }),
        ));
        let handle = store.shared_buffer("s1");
        {
            let buffer = lock(&handle);
            assert_eq!(
                kinds(&buffer),
                [
                    "user",
                    "assistant",
                    "call:read",
                    "kage:notify",
                    "kage:retry"
                ]
            );
            assert!(
                matches!(buffer.blocks()[1].as_ref(), Block::Assistant { text, live: false } if text == "complete")
            );
            assert!(
                matches!(buffer.blocks()[2].as_ref(), Block::ToolCall { input, .. } if input["path"] == "old")
            );
        }
        store.absorb(update(
            "s1",
            "_kage/message",
            &json!({"messageId": "same", "phase": "start"}),
        ));
        store.absorb(update("s1", "tool_call", &json!({
            "toolCallId": "call", "title": "read", "status": "pending", "rawInput": {"path": "good"},
        })));
        store.absorb(update(
            "s1",
            "_kage/message",
            &json!({"messageId": "same", "phase": "end"}),
        ));
        store.absorb(update(
            "s1",
            "_kage/provider_retry",
            &json!({
                "messageId": "same", "attempt": 2, "maxAttempts": 3,
                "waitSecs": 1, "waitMs": 1000, "error": "busy",
            }),
        ));
        assert!(lock(&handle).blocks().iter().any(|block| matches!(block.as_ref(), Block::ToolCall { input, .. } if input["path"] == "good")));
    }

    #[test]
    fn a_session_folds_into_the_blocks_the_engine_path_renders() {
        let mut store = shown("s1");
        store.absorb(update(
            "s1",
            "agent_message_chunk",
            &json!({"content": {"type": "text", "text": "working on it"}}),
        ));
        store.absorb(update(
            "s1",
            "tool_call",
            &json!({
                "toolCallId": "c1",
                "title": "shell",
                "kind": "execute",
                "status": "in_progress",
                "rawInput": {"command": "ls -la"},
            }),
        ));
        store.absorb(update(
            "s1",
            "tool_call_update",
            &json!({
                "toolCallId": "c1",
                "status": "completed",
                "content": [{"type": "content", "content": {"type": "text", "text": "3 files"}}],
            }),
        ));
        store.absorb(update(
            "s1",
            "user_message_chunk",
            &json!({"content": {"type": "text", "text": "thanks"}}),
        ));

        let handle = store.shared_buffer("s1");
        let buffer = lock(&handle);
        assert_eq!(
            kinds(&buffer),
            ["assistant", "call:shell", "result:shell", "user"],
            "{buffer:#?}"
        );
        let blocks = buffer.blocks();
        let Block::ToolCall { phase, .. } = blocks[1].as_ref() else {
            panic!("expected the tool call, got {:#?}", blocks[1]);
        };
        assert_eq!(*phase, ToolPhase::Done);
        let Block::ToolResult {
            output, is_error, ..
        } = blocks[2].as_ref()
        else {
            panic!("expected the tool result, got {:#?}", blocks[2]);
        };
        assert_eq!(output, "3 files");
        assert!(!*is_error);
    }

    #[test]
    fn an_empty_tool_update_clears_progress_and_an_omitted_one_keeps_it() {
        let mut store = shown("s1");
        store.absorb(update(
            "s1",
            "tool_call",
            &json!({
                "toolCallId": "c1",
                "title": "shell",
                "kind": "execute",
                "status": "in_progress",
            }),
        ));
        store.absorb(update(
            "s1",
            "tool_call_update",
            &json!({
                "toolCallId": "c1",
                "content": [{"type": "content", "content": {"type": "text", "text": "step 1"}}],
            }),
        ));
        let handle = store.shared_buffer("s1");
        assert_eq!(progress(&lock(&handle)), "step 1");

        store.absorb(update(
            "s1",
            "tool_call_update",
            &json!({"toolCallId": "c1", "content": []}),
        ));
        assert_eq!(
            progress(&lock(&handle)),
            "",
            "an explicit empty list clears progress"
        );

        store.absorb(update(
            "s1",
            "tool_call_update",
            &json!({
                "toolCallId": "c1",
                "content": [{"type": "content", "content": {"type": "text", "text": "step 2"}}],
            }),
        ));
        store.absorb(update(
            "s1",
            "tool_call_update",
            &json!({"toolCallId": "c1", "status": "in_progress"}),
        ));
        assert_eq!(
            progress(&lock(&handle)),
            "step 2",
            "an omitted field keeps progress"
        );
    }

    /// kage's engine mirrors every `todo_list` call as an ACP plan,
    /// built from the tool's stored list. That list cuts long titles,
    /// and two writes in one message send two plans after both calls
    /// are shown, so the plans are told apart by the session's own
    /// calls, not by their contents.
    #[test]
    fn plans_mirroring_the_sessions_own_todo_calls_add_nothing() {
        let mut store = shown("s1");
        let long = "x".repeat(250);
        for (id, title) in [("c1", long.as_str()), ("c2", "second")] {
            store.absorb(update(
                "s1",
                "tool_call",
                &json!({"toolCallId": id, "title": "todo_list", "status": "pending",
                    "rawInput": {"todos": [{"title": title, "status": "pending"}]}}),
            ));
        }
        let before = kinds(&lock(&store.shared_buffer("s1")));
        for title in [&long[..200], "second"] {
            store.absorb(update(
                "s1",
                "plan",
                &json!({"entries": [{"content": title, "status": "pending"}]}),
            ));
        }
        assert_eq!(kinds(&lock(&store.shared_buffer("s1"))), before);
    }

    /// An external agent's plans are its only todo list: each change
    /// adds a row the strip reads, a resent plan or an empty one before
    /// any list adds nothing, and entries without a title are dropped.
    #[test]
    fn an_external_agents_plans_become_its_todo_list() {
        let mut store = shown("s1");
        let plan = |entries: Value| update("s1", "plan", &json!({ "entries": entries }));
        store.absorb(plan(json!([])));
        assert!(kinds(&lock(&store.shared_buffer("s1"))).is_empty());
        let first = json!([{"content": "read", "status": "completed"},
            {"content": "  ", "status": "pending"},
            {"content": "fix", "status": "in_progress"}]);
        store.absorb(plan(first.clone()));
        store.absorb(plan(first));
        assert_eq!(
            kinds(&lock(&store.shared_buffer("s1"))),
            ["call:todo_list"],
            "a resent plan adds no second row"
        );
        store.absorb(plan(json!([{"content": "read", "status": "completed"},
            {"content": "fix", "status": "completed"}])));
        let handle = store.shared_buffer("s1");
        let buffer = lock(&handle);
        assert_eq!(kinds(&buffer), ["call:todo_list", "call:todo_list"]);
        assert_eq!(
            crate::view::todo::from_blocks(buffer.blocks()).progress(),
            Some((2, 2)),
            "the strip shows the latest plan"
        );
    }

    #[test]
    fn a_replayed_shell_run_shows_as_its_shell_block() {
        let mut store = shown("s1");
        let run = kage_core::message::ShellRun {
            command: "ls".to_owned(),
            exit_code: Some(0),
            output: "a".to_owned(),
        };
        store.absorb(update(
            "s1",
            "user_message_chunk",
            &json!({"content": {"type": "text", "text": run.to_text()}}),
        ));
        assert_eq!(kinds(&lock(&store.shared_buffer("s1"))), ["kage:shell"]);
    }

    #[test]
    fn resource_content_shows_in_the_result() {
        let mut store = shown("s1");
        store.absorb(update(
            "s1",
            "tool_call",
            &json!({
                "toolCallId": "c1",
                "title": "Ran fd",
                "kind": "execute",
            }),
        ));
        store.absorb(update(
            "s1",
            "tool_call_update",
            &json!({
                "toolCallId": "c1",
                "status": "completed",
                "content": [
                    {"type": "content", "content": {"type": "resource",
                        "resource": {"uri": "tool://preview", "mimeType": "text/x-shellscript",
                            "text": "fd -e rs . /tmp | wc -l"}}},
                    {"type": "content", "content": {"type": "resource_link",
                        "name": "lib.rs", "uri": "file:///tmp/lib.rs"}},
                ],
            }),
        ));
        let handle = store.shared_buffer("s1");
        let buffer = lock(&handle);
        let blocks = buffer.blocks();
        let Block::ToolResult {
            output, is_error, ..
        } = blocks[1].as_ref()
        else {
            panic!("expected the tool result, got {:#?}", blocks[1]);
        };
        assert_eq!(
            output,
            "fd -e rs . /tmp | wc -l\nlib.rs (file:///tmp/lib.rs)"
        );
        assert!(!*is_error);
    }

    #[test]
    fn a_failed_call_reads_as_its_error() {
        let mut store = shown("s1");
        store.absorb(update(
            "s1",
            "tool_call",
            &json!({
                "toolCallId": "c1",
                "title": "shell",
                "kind": "execute",
                "status": "failed",
                "content": [{"type": "content", "content": {"type": "text", "text": "boom"}}],
            }),
        ));
        let handle = store.shared_buffer("s1");
        let buffer = lock(&handle);
        let blocks = buffer.blocks();
        let Block::ToolResult { is_error, .. } = blocks[1].as_ref() else {
            panic!("expected the tool result, got {:#?}", blocks[1]);
        };
        assert!(*is_error);
    }

    #[test]
    fn a_finished_call_reports_how_long_it_took() {
        let mut store = shown("s1");
        store.absorb(update(
            "s1",
            "tool_call",
            &json!({
                "toolCallId": "c1",
                "title": "shell",
                "kind": "execute",
                "status": "in_progress",
            }),
        ));
        store.absorb(update(
            "s1",
            "tool_call_update",
            &json!({
                "toolCallId": "c1",
                "status": "completed",
                "content": [{"type": "content", "content": {"type": "text", "text": "3 files"}}],
                "_meta": {"kage": {"durationMs": 1200}},
            }),
        ));
        let handle = store.shared_buffer("s1");
        let buffer = lock(&handle);
        let blocks = buffer.blocks();
        let Block::ToolResult { duration_ms, .. } = blocks[1].as_ref() else {
            panic!("expected the tool result, got {:#?}", blocks[1]);
        };
        assert_eq!(*duration_ms, Some(1200));
    }

    #[test]
    fn the_rest_of_the_vocabulary_lands_in_the_kinds_the_tui_knows() {
        let mut store = shown("s1");
        store.absorb(update(
            "s1",
            "agent_thought_chunk",
            &json!({"content": {"type": "text", "text": "pondering"}}),
        ));
        store.absorb(update(
            "s1",
            "_kage/notice",
            &json!({"tone": "info", "text": "hooks loaded"}),
        ));
        store.absorb(update(
            "s1",
            "_kage/notice",
            &json!({"tone": "error", "text": "the run failed"}),
        ));
        store.absorb(update(
            "s1",
            "plan",
            &json!({"entries": [{"content": "read the code"}, {"content": "write the fix"}]}),
        ));
        store.absorb(update(
            "s1",
            "_kage/compaction",
            &json!({"kept": 4, "summarized": 9, "summary": "the earlier work"}),
        ));

        let handle = store.shared_buffer("s1");
        let buffer = lock(&handle);
        assert_eq!(
            kinds(&buffer),
            [
                "thinking",
                "kage:notify",
                "kage:error",
                "call:todo_list",
                "kage:compaction",
            ],
            "{buffer:#?}"
        );
        let blocks = buffer.blocks();
        let strip = crate::view::todo::from_blocks(blocks);
        assert_eq!(
            strip.progress(),
            Some((0, 2)),
            "the plan reads as the todo list: {strip:?}"
        );
        let Block::Custom { text, .. } = blocks[4].as_ref() else {
            panic!("expected the compaction, got {:#?}", blocks[4]);
        };
        assert!(text.contains("the earlier work"), "{text}");
        assert!(
            !text.contains("tokens"),
            "no usage means no token delta: {text}"
        );
    }

    #[test]
    fn a_compaction_reports_its_token_delta() {
        let mut store = shown("s1");
        store.absorb(update(
            "s1",
            "_kage/compaction",
            &json!({
                "phase": "complete",
                "before": 84000,
                "after": 12000,
                "summarized": 9,
                "kept": 4,
                "summary": "the earlier work",
            }),
        ));
        let handle = store.shared_buffer("s1");
        let buffer = lock(&handle);
        let blocks = buffer.blocks();
        let Block::Custom { text, .. } = blocks[0].as_ref() else {
            panic!("expected the compaction, got {:#?}", blocks[0]);
        };
        assert!(text.contains("9 messages summarized"), "{text}");
        assert!(text.contains("84k"), "{text}");
        assert!(text.contains("12k"), "{text}");
    }

    #[test]
    fn an_answer_flows_back_out_and_leaves_the_transcript() {
        let mut store = shown("s1");
        store.absorb(update(
            "s1",
            "tool_call",
            &json!({
                "toolCallId": "c1",
                "title": "shell",
                "kind": "execute",
                "status": "pending",
            }),
        ));
        store.absorb(Frame::Request {
            id: RequestId::Number(7),
            method: "session/request_permission".to_owned(),
            params: json!({
                "sessionId": "s1",
                "toolCall": {"toolCallId": "c1", "title": "shell", "kind": "execute"},
                "options": [{"optionId": "yes", "name": "Allow", "kind": "allow_once"}],
            }),
        });
        assert_eq!(store.state().session("s1").unwrap().permissions.len(), 1);

        store
            .client()
            .reply_permission("s1", RequestId::Number(7), &PermissionDecision::Allow);
        let outgoing = store.take_outgoing();
        assert!(
            matches!(&outgoing[..], [Frame::Success { id, .. }] if *id == RequestId::Number(7)),
            "the answer goes out as a success frame: {outgoing:#?}"
        );
        assert!(store.state().session("s1").unwrap().permissions.is_empty());

        let handle = store.shared_buffer("s1");
        let buffer = lock(&handle);
        assert_eq!(kinds(&buffer), ["call:shell"], "{buffer:#?}");
    }

    #[test]
    fn a_buffer_taken_earlier_still_sees_later_frames() {
        let mut store = shown("s1");
        store.absorb(update(
            "s1",
            "agent_message_chunk",
            &json!({"content": {"type": "text", "text": "one"}}),
        ));
        let handle = store.shared_buffer("s1");
        store.absorb(update(
            "s1",
            "agent_message_chunk",
            &json!({"content": {"type": "text", "text": " two"}}),
        ));
        let buffer = lock(&handle);
        assert_eq!(kinds(&buffer), ["assistant"], "{buffer:#?}");
        let Block::Assistant { text, .. } = buffer.blocks()[0].as_ref() else {
            panic!(
                "expected the assistant block, got {:#?}",
                buffer.blocks()[0]
            );
        };
        assert_eq!(text, "one two");
    }

    #[test]
    fn a_closed_connection_ends_the_running_calls() {
        let mut store = shown("s1");
        store.shared_buffer("s2");
        for session in ["s1", "s2"] {
            store.absorb(update(
                session,
                "tool_call",
                &json!({
                    "toolCallId": "c1",
                    "title": "shell",
                    "kind": "execute",
                    "status": "in_progress",
                }),
            ));
        }
        store.interrupt_running();
        for session in ["s1", "s2"] {
            let handle = store.shared_buffer(session);
            let buffer = lock(&handle);
            let blocks = buffer.blocks();
            let Block::ToolCall { phase, .. } = blocks[0].as_ref() else {
                panic!("expected the tool call, got {:#?}", blocks[0]);
            };
            assert_eq!(*phase, ToolPhase::Interrupted, "{session}");
        }
    }

    /// A session nothing shows, such as a subagent whose view the App
    /// builds from events, gets no buffer: its transcript is not kept
    /// a second time.
    #[test]
    fn an_unshown_session_gets_no_buffer() {
        let mut store = shown("s1");
        store.absorb(update(
            "child",
            "agent_message_chunk",
            &json!({"content": {"type": "text", "text": "hi"}}),
        ));
        assert!(!store.buffers.contains_key("child"));
    }

    #[test]
    fn a_long_session_folds_every_frame() {
        let mut store = shown("s1");
        for turn in 0..(3 * MAX_BLOCKS) {
            store.absorb(update(
                "s1",
                "user_message_chunk",
                &json!({"content": {"type": "text", "text": format!("turn {turn}")}}),
            ));
        }
        let handle = store.shared_buffer("s1");
        let buffer = lock(&handle);
        let rendered = buffer.blocks().len();
        assert_eq!(
            rendered,
            3 * MAX_BLOCKS,
            "every frame folds; the renderer compacts at draw, as on the engine path"
        );
    }

    fn running_call(store: &mut Store) {
        store.absorb(update(
            "s1",
            "tool_call",
            &json!({
                "toolCallId": "c1",
                "title": "shell",
                "kind": "execute",
                "status": "in_progress",
                "rawInput": {"command": "ls"},
            }),
        ));
    }

    fn finished(status: &str) -> Frame {
        update(
            "s1",
            "tool_call_update",
            &json!({
                "toolCallId": "c1",
                "status": status,
                "content": [{"type": "content", "content": {"type": "text", "text": "out"}}],
            }),
        )
    }

    /// A call the user denied stays denied when its failure arrives,
    /// and its output lands once, in the result, not also as progress.
    #[test]
    fn a_denied_call_stays_denied_and_its_output_lands_once() {
        let mut store = shown("s1");
        running_call(&mut store);
        let handle = store.shared_buffer("s1");
        lock(&handle).set_tool_phase("c1", crate::view::tool_view::ToolPhase::Denied);
        store.absorb(finished("failed"));
        store.absorb(finished("failed"));
        let buffer = lock(&handle);
        let blocks = buffer.blocks();
        let Block::ToolCall {
            phase, progress, ..
        } = blocks[0].as_ref()
        else {
            panic!("expected the call, got {:#?}", blocks[0]);
        };
        assert_eq!(*phase, crate::view::tool_view::ToolPhase::Denied);
        assert!(progress.is_empty(), "{progress}");
        assert_eq!(kinds(&buffer), ["call:shell", "result:shell"], "one result");
    }

    /// A progress update on a running call keeps the time it started.
    #[test]
    fn progress_keeps_a_running_calls_start() {
        let mut store = shown("s1");
        running_call(&mut store);
        let handle = store.shared_buffer("s1");
        let started = |buffer: &Buffer| match buffer.blocks()[0].as_ref() {
            Block::ToolCall { started_at, .. } => *started_at,
            other => panic!("expected the call, got {other:#?}"),
        };
        let before = started(&lock(&handle));
        std::thread::sleep(std::time::Duration::from_millis(5));
        store.absorb(update(
            "s1",
            "tool_call_update",
            &json!({"toolCallId": "c1", "status": "in_progress"}),
        ));
        assert_eq!(started(&lock(&handle)), before);
    }

    #[test]
    fn a_titleless_input_update_keeps_the_tool_row() {
        let mut store = shown("s1");
        store.absorb(update(
            "s1",
            "tool_call",
            &json!({
                "toolCallId": "c1",
                "title": "shell",
                "kind": "execute",
                "status": "in_progress",
                "rawInput": {"command": "echo one"},
            }),
        ));
        // kage's own updates carry input fragments without a title.
        store.absorb(update(
            "s1",
            "tool_call_update",
            &json!({
                "toolCallId": "c1",
                "rawInput": {"command": "echo one; echo two"},
            }),
        ));
        {
            let handle = store.shared_buffer("s1");
            let buffer = lock(&handle);
            let blocks = buffer.blocks();
            let Block::ToolCall { name, input, .. } = blocks[0].as_ref() else {
                panic!("expected the tool call, got {:#?}", blocks[0]);
            };
            assert_eq!(name, "shell", "a titleless update keeps the name");
            assert_eq!(input["command"], "echo one; echo two");
        }

        // A titled update renames the row.
        store.absorb(update(
            "s1",
            "tool_call_update",
            &json!({
                "toolCallId": "c1",
                "title": "shell (fast)",
                "rawInput": {"command": "echo three"},
            }),
        ));
        let handle = store.shared_buffer("s1");
        let buffer = lock(&handle);
        let blocks = buffer.blocks();
        let Block::ToolCall { name, .. } = blocks[0].as_ref() else {
            panic!("expected the tool call, got {:#?}", blocks[0]);
        };
        assert_eq!(name, "shell (fast)");
    }

    #[test]
    fn a_replaced_session_folds_over_a_clean_slate() {
        let mut store = shown("s1");
        store.absorb(update(
            "s1",
            "agent_message_chunk",
            &json!({"content": {"type": "text", "text": "old"}}),
        ));
        store.absorb(update("s1", "_kage/session_replaced", &json!({})));
        store.absorb(update(
            "s1",
            "agent_message_chunk",
            &json!({"content": {"type": "text", "text": "new"}}),
        ));
        let handle = store.shared_buffer("s1");
        let buffer = lock(&handle);
        let blocks = buffer.blocks();
        assert_eq!(blocks.len(), 1, "{buffer:#?}");
        let Block::Assistant { text, .. } = blocks[0].as_ref() else {
            panic!("expected the replayed text, got {:#?}", blocks[0]);
        };
        assert_eq!(text, "new");
    }

    #[test]
    fn media_chunks_become_labelled_rows() {
        let mut store = shown("s1");
        store.absorb(update(
            "s1",
            "user_message_chunk",
            &json!({"content": {"type": "audio", "data": "aGVsbG8=", "mimeType": "audio/wav"}}),
        ));
        store.absorb(update(
            "s1",
            "tool_call",
            &json!({
                "toolCallId": "c1",
                "title": "render",
                "kind": "other",
                "status": "completed",
                "content": [
                    {"type": "content", "content": {"type": "text", "text": "here"}},
                    {"type": "content", "content": {"type": "image", "data": "aGVsbG8=", "mimeType": "image/png"}},
                ],
            }),
        ));
        let handle = store.shared_buffer("s1");
        let buffer = lock(&handle);
        assert_eq!(
            kinds(&buffer),
            ["kage:image", "call:render", "result:render", "kage:image"],
            "{buffer:#?}"
        );
    }

    /// An attached `_kage/ui` over `/proj`, holding `snapshot`.
    fn attached(snapshot: Value) -> Store {
        let mut store = shown("s1");
        let id = store.client().ui_attach("/proj", None);
        store.absorb(Frame::Success {
            id: RequestId::Number(id),
            result: snapshot,
        });
        let _ = store.take_outgoing();
        store
    }

    /// A snapshot body: `fields` merged over the empty snapshot's
    /// fields, which the wire always writes in full.
    fn snapshot(fields: &Value) -> Value {
        let mut base = json!({
            "generation": 0,
            "keymap": [],
            "highlights": null,
            "options": {},
            "optionSources": {},
            "commands": [],
            "status": {},
            "blockKinds": [],
            "autocomplete": false,
            "terminalHooks": false,
        });
        let object = base.as_object_mut().unwrap();
        for (key, value) in fields.as_object().unwrap() {
            object.insert(key.clone(), value.clone());
        }
        base
    }

    #[test]
    fn the_snapshot_commands_translate_into_registry_shapes() {
        let store = attached(snapshot(&json!({
            "commands": [
                {
                    "name": "greet",
                    "aliases": ["hi"],
                    "description": "say hi",
                    "overrides": true,
                    "args": [
                        {"kind": "text", "name": "who", "optional": false, "hint": "a name"},
                        {"kind": "choice", "name": "tone", "values": ["warm", "cool"], "optional": true},
                        {"kind": "flag", "name": "loud"},
                    ],
                },
                {
                    "name": "open",
                    "description": "open a path",
                    "args": [
                        {"kind": "path", "name": "p", "optional": false},
                        {"kind": "session", "name": "s", "optional": true},
                    ],
                },
            ],
        })));
        assert_eq!(
            store.plugin_commands(),
            [
                PluginCommand {
                    name: "greet".to_owned(),
                    aliases: vec!["hi".to_owned()],
                    is_override: true,
                    description: "say hi".to_owned(),
                    args: vec![
                        OwnedArgSpec::Text {
                            name: "who".to_owned(),
                            optional: false,
                            hint: "a name".to_owned(),
                        },
                        OwnedArgSpec::Choice {
                            name: "tone".to_owned(),
                            values: vec!["warm".to_owned(), "cool".to_owned()],
                            optional: true,
                        },
                        OwnedArgSpec::Flag {
                            name: "loud".to_owned(),
                        },
                    ],
                },
                PluginCommand {
                    name: "open".to_owned(),
                    aliases: Vec::new(),
                    is_override: false,
                    description: "open a path".to_owned(),
                    args: vec![
                        OwnedArgSpec::Path {
                            name: "p".to_owned(),
                            optional: false,
                        },
                        OwnedArgSpec::Session {
                            name: "s".to_owned(),
                            optional: true,
                        },
                    ],
                },
            ],
        );
    }

    #[test]
    fn the_snapshot_keymap_rebuilds_into_a_routable_keymap() {
        let store = attached(snapshot(&json!({
            "keymap": [
                {
                    "mode": "n",
                    "lhs": "<C-x>g",
                    "rhs": {"kind": "command", "line": ":echo hi"},
                    "desc": "say hi",
                    "owner": "greet-plugin",
                },
                {
                    "mode": "i",
                    "lhs": "<C-r>",
                    "rhs": {"kind": "not-known-yet", "id": 7},
                    "owner": "greet-plugin",
                },
                {
                    "mode": "n",
                    "lhs": "gn",
                    "rhs": {"kind": "nop"},
                    "owner": "greet-plugin",
                },
                {
                    "mode": "n",
                    "lhs": "zc",
                    "rhs": {"kind": "action", "name": "BeginCommand"},
                    "owner": "greet-plugin",
                },
            ],
        })));
        let mut store = store;
        let keymap = store.plugin_keymap().expect("the mappings rebuild");
        let data = keymap.to_data();
        assert_eq!(data.len(), 4, "{data:#?}");
        assert!(
            data.iter().any(|m| m.mode == "n"
                && m.lhs == "zc"
                && m.rhs
                    == RhsData::Action {
                        name: "BeginCommand".to_owned(),
                        arg: None,
                    }),
            "{data:#?}"
        );
        assert!(
            data.iter().any(|m| m.mode == "n"
                && m.lhs == "<C-x>g"
                && m.rhs
                    == RhsData::Command {
                        line: ":echo hi".to_owned()
                    }),
            "{data:#?}"
        );
        assert!(
            data.iter()
                .any(|m| m.mode == "i" && m.lhs == "<C-r>" && m.rhs == RhsData::Nop),
            "{data:#?}"
        );
    }

    #[test]
    fn a_rebuilt_keymap_keeps_its_generation_rising() {
        let mut store = attached(snapshot(&json!({"keymap": [{
            "mode": "n",
            "lhs": "zc",
            "rhs": {"kind": "action", "name": "BeginCommand"},
            "owner": "greet-plugin",
        }]})));
        let first = store.plugin_keymap().expect("the mappings rebuild");
        let second = store.plugin_keymap().expect("the mappings rebuild");
        assert_eq!(second.generation(), first.generation() + 1);

        // A snapshot that fails to rebuild answers nothing and leaves
        // the table, and its generation, where it was: the next good
        // rebuild takes exactly one step.
        let attach = store.client().ui_attach("/proj", None);
        store.absorb(Frame::Success {
            id: RequestId::Number(attach),
            result: snapshot(&json!({"keymap": [{
                "mode": "n",
                "lhs": "zk",
                "rhs": {"kind": "action", "name": "no_such_action"},
                "owner": "p",
            }]})),
        });
        assert!(store.plugin_keymap().is_none());
        let attach = store.client().ui_attach("/proj", None);
        store.absorb(Frame::Success {
            id: RequestId::Number(attach),
            result: snapshot(&json!({"keymap": [{
                "mode": "n",
                "lhs": "zc",
                "rhs": {"kind": "action", "name": "BeginCommand"},
                "owner": "greet-plugin",
            }]})),
        });
        let third = store.plugin_keymap().expect("the mappings rebuild");
        assert_eq!(third.generation(), second.generation() + 1);
    }

    #[test]
    fn a_broken_snapshot_yields_no_keymap() {
        for keymap in [
            json!([{
                "mode": "n",
                "lhs": "zk",
                "rhs": {"kind": "action", "name": "no_such_action"},
                "owner": "p",
            }]),
            json!([{
                "mode": "q",
                "lhs": "zk",
                "rhs": {"kind": "nop"},
                "owner": "p",
            }]),
            json!([{
                "mode": "n",
                "lhs": "zk",
                "rhs": {"kind": "nop"},
            }]),
        ] {
            let body = json!({"keymap": keymap});
            let mut store = attached(snapshot(&body));
            assert!(
                store.plugin_keymap().is_none(),
                "a broken mapping cannot rebuild: {body}"
            );
        }
    }

    #[test]
    fn without_an_attachment_the_plugin_data_is_empty() {
        let mut store = shown("s1");
        assert!(store.plugin_commands().is_empty());
        assert!(store.plugin_keymap().is_none());
    }

    #[test]
    fn an_older_page_prepends_its_blocks_and_keeps_the_viewport() {
        let mut store = shown("s1");
        store.absorb(update(
            "s1",
            "user_message_chunk",
            &json!({"content": {"type": "text", "text": "new"}}),
        ));
        let buffer = store.shared_buffer("s1");
        assert_eq!(kinds(&lock(&buffer)), ["user"]);
        lock(&buffer).set_scroll(0);

        let page: SessionNotification = serde_json::from_value(json!({
            "sessionId": "s1",
            "update": {
                "sessionUpdate": "user_message_chunk",
                "content": {"type": "text", "text": "old"},
            },
        }))
        .unwrap();
        assert!(store.prepend_history("s1", &[page.update], Some(90)));

        let buffer = lock(&buffer);
        assert_eq!(kinds(&buffer), ["user", "user"]);
        assert!(
            matches!(buffer.blocks()[0].as_ref(), Block::User { text } if text == "old"),
            "the older block is in front"
        );
        assert_eq!(
            buffer.scroll(),
            Some(2),
            "the viewport still shows the same content"
        );
        assert!(!store.prepend_history("missing", &[], None));
    }

    #[test]
    fn following_after_paging_advances_the_cursor_past_the_dropped_page() {
        let mut store = shown("s1");
        store.absorb(update(
            "s1",
            "session_info_update",
            &json!({"historyCursor": 100}),
        ));
        let buffer = store.shared_buffer("s1");
        {
            let mut buf = lock(&buffer);
            buf.set_cap_overrides(4, usize::MAX);
            for i in 0..4 {
                buf.push_user(format!("live {i}"));
            }
        }
        let page: SessionNotification = serde_json::from_value(json!({
            "sessionId": "s1",
            "update": {
                "sessionUpdate": "user_message_chunk",
                "content": {"type": "text", "text": "paged"},
            },
        }))
        .unwrap();
        assert!(store.begin_history_load("s1"));
        store.record_history_request("s1", 1);
        assert!(store.finish_history_load("s1", 1, Some(90)));
        assert!(store.prepend_history("s1", &[page.update], Some(90)));
        assert_eq!(store.history_cursor("s1"), Some(90));

        lock(&buffer).follow();
        assert!(
            lock(&buffer).trim_scrollback() > 0,
            "following re-arms the block cap and drops the page"
        );
        assert_eq!(lock(&buffer).blocks().len(), 4);
        assert_eq!(
            store.history_cursor("s1"),
            Some(100),
            "the dropped page must be fetched again, not skipped"
        );
    }

    #[test]
    fn following_after_the_start_reopens_the_dropped_history() {
        let mut store = shown("s1");
        store.absorb(update(
            "s1",
            "session_info_update",
            &json!({"historyCursor": 100}),
        ));
        let buffer = store.shared_buffer("s1");
        {
            let mut buf = lock(&buffer);
            buf.set_cap_overrides(4, usize::MAX);
            for i in 0..4 {
                buf.push_user(format!("live {i}"));
            }
        }
        let page: SessionNotification = serde_json::from_value(json!({
            "sessionId": "s1",
            "update": {
                "sessionUpdate": "user_message_chunk",
                "content": {"type": "text", "text": "paged"},
            },
        }))
        .unwrap();
        assert!(store.begin_history_load("s1"));
        store.record_history_request("s1", 1);
        assert!(store.finish_history_load("s1", 1, None));
        assert!(store.prepend_history("s1", &[page.update], None));
        assert!(store.history_exhausted("s1"));

        lock(&buffer).follow();
        assert!(
            lock(&buffer).trim_scrollback() > 0,
            "following re-arms the block cap and drops the page"
        );
        assert_eq!(lock(&buffer).blocks().len(), 4);
        assert_eq!(
            store.history_cursor("s1"),
            Some(100),
            "the dropped last page must be fetched again"
        );
        assert!(
            !store.history_exhausted("s1"),
            "a trim past the start reopens the history"
        );
        assert!(
            store.begin_history_load("s1"),
            "the dropped page can be fetched again"
        );
    }

    #[test]
    fn a_failed_page_after_the_start_reopens_can_be_retried() {
        let mut store = shown("s1");
        store.absorb(update(
            "s1",
            "session_info_update",
            &json!({"historyCursor": 100}),
        ));
        let buffer = store.shared_buffer("s1");
        {
            let mut buf = lock(&buffer);
            buf.set_cap_overrides(4, usize::MAX);
            for i in 0..4 {
                buf.push_user(format!("live {i}"));
            }
        }
        let page: SessionNotification = serde_json::from_value(json!({
            "sessionId": "s1",
            "update": {
                "sessionUpdate": "user_message_chunk",
                "content": {"type": "text", "text": "paged"},
            },
        }))
        .unwrap();
        assert!(store.begin_history_load("s1"));
        store.record_history_request("s1", 1);
        assert!(store.finish_history_load("s1", 1, None));
        assert!(store.prepend_history("s1", &[page.update], None));
        lock(&buffer).follow();
        assert!(lock(&buffer).trim_scrollback() > 0);
        assert!(!store.history_exhausted("s1"));
        assert!(store.begin_history_load("s1"));
        store.record_history_request("s1", 2);
        store.abort_history_load("s1", 2);
        assert!(
            store.begin_history_load("s1"),
            "a failed page can be retried after the start reopens"
        );
    }

    #[test]
    fn a_reset_session_drops_its_history_claim() {
        let mut store = shown("s1");
        store.absorb(update(
            "s1",
            "session_info_update",
            &json!({"historyCursor": 100}),
        ));
        assert!(store.begin_history_load("s1"));
        store.record_history_request("s1", 1);
        assert!(store.is_history_loading("s1"));
        store.reset_session("s1");
        assert!(
            !store.is_history_loading("s1"),
            "a page in flight for the old transcript is stale"
        );
    }

    #[test]
    fn a_new_opening_window_drops_a_page_still_in_flight() {
        let mut store = shown("s1");
        store.absorb(update(
            "s1",
            "session_info_update",
            &json!({"historyCursor": 100}),
        ));
        assert!(store.begin_history_load("s1"));
        store.record_history_request("s1", 1);
        store.absorb(update(
            "s1",
            "session_info_update",
            &json!({"historyCursor": 8}),
        ));
        assert!(!store.is_history_loading("s1"));
        assert!(
            !store.finish_history_load("s1", 1, Some(4)),
            "the page from the old window is stale"
        );
        assert_eq!(store.history_cursor("s1"), Some(8));
    }

    #[test]
    fn a_load_seeds_the_cursor_where_its_opening_window_began() {
        let mut store = shown("s1");
        store.absorb(update(
            "s1",
            "session_info_update",
            &json!({"historyCursor": 8}),
        ));
        assert_eq!(store.history_cursor("s1"), Some(8));
        assert!(!store.history_exhausted("s1"));

        let mut store = shown("s1");
        store.absorb(update(
            "s1",
            "session_info_update",
            &json!({"historyCursor": 0}),
        ));
        assert_eq!(store.history_cursor("s1"), None);
        assert!(
            store.history_exhausted("s1"),
            "a window that began at the start has no older page"
        );
    }

    #[test]
    fn trimming_the_opening_window_moves_the_cursor_to_its_end() {
        let mut store = shown("s1");
        let buffer = store.shared_buffer("s1");
        {
            let mut buf = lock(&buffer);
            buf.set_cap_overrides(8, usize::MAX);
            for i in 0..4 {
                buf.push_user(format!("window {i}"));
            }
        }
        store.absorb(update(
            "s1",
            "session_info_update",
            &json!({"historyCursor": 100, "historyEnd": 104}),
        ));
        {
            let mut buf = lock(&buffer);
            for i in 0..4 {
                buf.push_user(format!("live {i}"));
            }
            assert_eq!(
                buf.trim_scrollback(),
                0,
                "the window and the live output still fit"
            );
            buf.push_user("live 4");
            assert!(buf.trim_scrollback() > 0);
        }
        assert_eq!(
            store.history_cursor("s1"),
            Some(104),
            "the next page starts where the dropped window ended"
        );
        assert!(
            !store.history_exhausted("s1"),
            "the dropped window can be paged again"
        );
        assert!(store.begin_history_load("s1"));
    }

    #[test]
    fn paging_before_the_opening_window_is_seeded_is_refused() {
        let mut store = shown("s1");
        assert!(
            !store.begin_history_load("s1"),
            "a scroll before the session load completes is a no-op"
        );
        assert!(!store.is_history_loading("s1"));
        assert_eq!(store.history_cursor("s1"), None);

        store.absorb(update(
            "s1",
            "session_info_update",
            &json!({"historyCursor": 100}),
        ));
        assert!(store.begin_history_load("s1"));
    }

    #[test]
    fn prepending_a_page_removes_the_opening_window_notice() {
        let mut store = shown("s1");
        store.absorb(update(
            "s1",
            "_kage/notice",
            &json!({
                "tone": "info",
                "text": "2 earlier prompts and their replies are not shown",
                "kind": "kage:history_notice",
            }),
        ));
        store.absorb(update(
            "s1",
            "session_info_update",
            &json!({"historyCursor": 100}),
        ));
        let buffer = store.shared_buffer("s1");
        assert_eq!(kinds(&lock(&buffer)), ["kage:history_notice"]);

        let page: SessionNotification = serde_json::from_value(json!({
            "sessionId": "s1",
            "update": {
                "sessionUpdate": "user_message_chunk",
                "content": {"type": "text", "text": "old"},
            },
        }))
        .unwrap();
        assert!(store.prepend_history("s1", &[page.update], Some(90)));
        assert_eq!(
            kinds(&lock(&buffer)),
            ["user"],
            "the notice no longer describes what the transcript shows"
        );
    }

    #[test]
    fn history_pages_claim_once_and_stop_at_the_start() {
        let mut store = shown("s1");
        store.absorb(update(
            "s1",
            "session_info_update",
            &json!({"historyCursor": 150}),
        ));
        assert_eq!(store.history_cursor("s1"), Some(150));
        assert!(!store.history_exhausted("s1"));
        assert!(store.begin_history_load("s1"));
        store.record_history_request("s1", 7);
        assert!(!store.begin_history_load("s1"), "one page at a time");
        assert!(
            !store.finish_history_load("s1", 8, Some(99)),
            "another request's page is stale"
        );
        assert_eq!(store.history_cursor("s1"), Some(150));

        store.abort_history_load("s1", 8);
        assert!(
            store.is_history_loading("s1"),
            "a stale failure leaves the claim alone"
        );
        store.abort_history_load("s1", 7);
        assert!(
            !store.is_history_loading("s1"),
            "a failure releases the claim"
        );

        assert!(store.begin_history_load("s1"));
        store.record_history_request("s1", 9);
        assert!(store.finish_history_load("s1", 9, Some(120)));
        assert!(!store.prepend_history("s1", &[], Some(120)));
        assert_eq!(store.history_cursor("s1"), Some(120));
        assert!(!store.history_exhausted("s1"));

        assert!(store.begin_history_load("s1"));
        store.record_history_request("s1", 10);
        assert!(store.finish_history_load("s1", 10, None));
        assert!(!store.prepend_history("s1", &[], None));
        assert!(store.history_exhausted("s1"));
        assert!(
            !store.begin_history_load("s1"),
            "reaching the start stops the requests"
        );
    }
}
