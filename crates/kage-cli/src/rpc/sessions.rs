//! Listing, loading and resuming recorded sessions.

use std::cmp::Reverse;
use std::collections::{HashMap, HashSet};
use std::ops::Range;
use std::path::{Path, PathBuf};
use std::sync::atomic::Ordering;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use chrono::{DateTime, Utc};
use kage_acp::acp::{
    CompactionPhase, CompactionUpdate, ConfigOptionUpdate, ContentBlock, ListSessionsRequest,
    ListSessionsResponse, McpServer, NoticeTone, NoticeUpdate, PromptRef, SentPromptsUpdate,
    SessionConfigOption, SessionExportResponse, SessionForkRequest, SessionForkResponse,
    SessionHistoryRequest, SessionHistoryResponse, SessionInfo, SessionInfoKage, SessionInfoMeta,
    SessionInfoUpdate, SessionUpdate, SubagentSessionCapabilities, SubagentState, SubagentSwarm,
    SubagentUpdate, ToolCallStatus, ToolCallUpdate, TurnFieldUpdate, TurnPhase, TurnReason,
    TurnUpdate,
};
use kage_acp::agent::AgentPeer;
use kage_acp::agent::{PromptContext, send_update};
use kage_client::wire::{HISTORY_NOTICE_KIND, READ_ONLY_NOTICE_KIND, RELEASED_NOTICE_KIND};
use kage_core::protocol::{
    AgentNode, AgentState, AgentTree, OPENING_WINDOW_BLOCKS, SwarmMember, TimelineItem, TurnField,
};
use kage_core::sync::lock;
use kage_core::user_text::{self, UserText};
use kage_core::{
    Content, LoopEvent, MediaSource, Message, MessageId, Modality, Role, SessionId, ToolCallId,
    ToolOutput,
};
use kage_jsonrpc::RpcError;
use kage_session::{
    EntryId, Outline, RecordedTimeline, ReplayResult, SessionEntry, SessionError, SessionReader,
    SessionWriter,
};

use super::Host;
use super::live::Live;

use super::SessionSettings;
use super::bridge::{SeenCall, to_update, user_chunk};
use super::content::source_block;
use super::mcp::editor_servers;
use super::options::config_options;
use crate::engine::{Recorder, render_session_markdown, unsaved_refusal};
use kage_acp::acp::NewSessionMeta;

/// The memoized [`agent_marker_cached`] verdicts, keyed by file and
/// the (mtime, size) pair.
type MarkerCache = Mutex<
    HashMap<
        PathBuf,
        (
            Option<std::time::SystemTime>,
            u64,
            Option<serde_json::Value>,
        ),
    >,
>;

/// Sessions per `session/list` page.
const LIST_PAGE: usize = 50;

/// Transcript items per `_kage/session/history` page when the client
/// does not ask for a size.
const HISTORY_PAGE: u32 = 256;

/// The most transcript items one `_kage/session/history` page returns,
/// however many the client asks for.
const MAX_HISTORY_PAGE: u32 = 512;

impl super::CliAcpAgent {
    /// Opens the recorded session `client_id` names the way the TUI resumes
    /// one: on its recorded model when that resolves, with its thinking
    /// level and token totals, and with the client's MCP `servers`. With
    /// `ctx`, streams the turn in flight, the title, the live subagents
    /// and the open asks of a session the host already runs, and with
    /// `replay_file` also its recorded history. `meta` carries what a
    /// kage client asks of the session, read the same way a
    /// `session/new`'s is: when the host opens the session, the
    /// settings apply and a `plugins: client` ask hosts the session's
    /// plugins with the client. A session the host already runs keeps
    /// its own settings and hosting; the ask is still validated, so a
    /// bad one is refused the same way a new session's is. A session the
    /// client read before is opened afresh, so one whose recording
    /// process let it go becomes hosted. Returns the session's config
    /// options.
    #[expect(
        clippy::too_many_lines,
        reason = "one recorded-session restoration workflow"
    )]
    pub(super) fn open_recorded(
        &self,
        client_id: &str,
        cwd: &str,
        servers: &[McpServer],
        ctx: Option<&PromptContext>,
        replay_file: bool,
        meta: Option<&NewSessionMeta>,
    ) -> Result<Vec<SessionConfigOption>, RpcError> {
        let settings = SessionSettings::of(meta, self.kage_client.load(Ordering::SeqCst))?;
        let servers = editor_servers(servers)?;
        let path = self.recorded_path(client_id)?;
        require_native_backend(&path)?;
        lock(&self.ids).read_only.remove(client_id);
        if kage_session::is_agent_session(&path) {
            return self.open_agent(client_id, &path, ctx, replay_file);
        }
        let id = crate::engine::session_id_of(&path).ok_or_else(|| {
            RpcError::internal(format!("bad session file name {}", path.display()))
        })?;
        self.check_recording(id, settings.no_record)?;
        if lock(&self.ids).by_engine.contains_key(&id) {
            if replay_file && let Some(ctx) = ctx {
                let replay = self.show_recorded(&path, ctx)?;
                if let Some(title) = replay.title {
                    let _ = ctx.update(SessionUpdate::SessionInfoUpdate(SessionInfoUpdate {
                        title: Some(title),
                        updated_at: None,
                        history_cursor: None,
                        history_end: None,
                    }));
                }
            }
            lock(&self.ids).insert(client_id.to_owned(), id);
            let shown = lock(&self.shown);
            return Ok(shown
                .get(&id)
                .map(|shown| config_options(&self.host.models(), &shown.settings))
                .unwrap_or_default());
        }
        if let Some(settings) = self.host.open_settings(id) {
            return self.attach_live(id, client_id, &path, &settings, replay_file, ctx);
        }
        let live = || self.host.open_settings(id).is_some();
        let opened = match Self::open_hosted(&path, live) {
            Err(_) if !settings.no_record && kage_session::is_locked(&path) => {
                return self.open_held(client_id, &path, ctx, replay_file);
            }
            opened => opened?,
        };
        let (writer, outline) = if let Some((writer, outline)) = opened {
            ((!settings.no_record).then_some(writer), outline)
        } else {
            self.check_recording(id, settings.no_record)?;
            let settings = self
                .host
                .open_settings(id)
                .ok_or_else(|| RpcError::internal("the session closed while it was opening"))?;
            return self.attach_live(id, client_id, &path, &settings, replay_file, ctx);
        };
        let Outline {
            mut replay,
            timeline,
        } = outline;
        let providers = self.host.providers();
        let initial_usage = crate::engine::usage_from_replay(&replay, &providers.registry);
        let replay_has_title = replay.title.is_some();
        if replay_file && let Some(ctx) = ctx {
            let window = self.history_window.load(Ordering::SeqCst);
            // Nothing runs this session, so a call the file never closed
            // ended with the engine that made it.
            for update in recorded_updates(&timeline, window)?
                .into_iter()
                .chain(interrupted_calls(&replay.history))
            {
                let _ = ctx.update(update);
            }
            self.keep_timeline(timeline);
            self.announce_restored(&path, id, &replay, ctx);
            for update in orphaned_agents(&path, id, &replay.history, &providers.registry) {
                let _ = ctx.update(SessionUpdate::SubagentUpdate(update));
            }
            if let Some(title) = replay.title.take() {
                let _ = ctx.update(SessionUpdate::SessionInfoUpdate(SessionInfoUpdate {
                    title: Some(title),
                    updated_at: None,
                    history_cursor: None,
                    history_end: None,
                }));
            }
        }
        let model = if providers.registry.resolve(&replay.model).is_ok() {
            replay.model.clone()
        } else {
            if !replay.model.is_empty() {
                let warning = format!(
                    "rpc: session model {} unavailable; using {} instead",
                    replay.model, providers.default_model
                );
                self.host.log(kage_plugin::LogLevel::Warn, &warning);
            }
            providers.default_model.clone()
        };
        let (mut spec, runtime) =
            self.session_spec(&providers, id, cwd, &model, servers, &settings)?;
        // A session resumed without a recorded title gets one on its
        // next completed run.
        spec.has_title = replay_has_title;
        spec.initial_usage = Some(initial_usage);
        let limits = spec.loop_cfg.output;
        let plan = crate::engine::restore_replay(&mut spec.cx, &mut replay, limits);
        settings.restore(&mut spec, plan);
        spec.swarm = replay.swarm_mode.unwrap_or(false);
        if let Some(writer) = writer {
            spec.recorder = Some(Recorder::new(writer, spec.plugins.clone()));
        }
        Ok(self.open(&providers, client_id.to_owned(), spec, runtime))
    }

    /// Refuses to join session `id`, which the host runs, when it records
    /// and the client asked for no recording, or the other way round.
    fn check_recording(&self, id: SessionId, no_record: bool) -> Result<(), RpcError> {
        match self.host.records(id) {
            Some(true) if no_record => Err(RpcError::new(
                -32602,
                "cannot stop recording a session that is already open; quit it first",
            )),
            Some(false) if !no_record => Err(RpcError::new(
                -32602,
                "this session is open without recording; open it with --no-record or quit it first",
            )),
            _ => Ok(()),
        }
    }

    /// Opens a recorded session for hosting, waiting out the window
    /// between the engine taking the close command and dropping the
    /// writer: a load that lands there finds the file still locked by
    /// this very process. A session locked by a real second kage
    /// stays locked and the error surfaces after the wait. An
    /// unrecorded load goes through the same check and then drops the
    /// writer, so it never hosts a session another kage records.
    fn open_hosted(
        path: &Path,
        live: impl Fn() -> bool,
    ) -> Result<Option<(SessionWriter, Outline)>, RpcError> {
        let deadline = Instant::now() + Duration::from_secs(2);
        loop {
            match SessionWriter::open_native_outline(path) {
                Ok(Some(opened)) => return Ok(Some(opened)),
                Ok(None) => return Err(external_backend_error()),
                Err(SessionError::Locked { .. }) if live() => return Ok(None),
                Err(SessionError::Locked { .. }) if Instant::now() < deadline => {
                    std::thread::sleep(Duration::from_millis(25));
                }
                Err(err) => return Err(RpcError::internal(err.to_string())),
            }
        }
    }

    /// Shows the recorded agent session at `path` without hosting it:
    /// an agent belongs to the call that started it, so a client reads
    /// its transcript but never prompts it. With `replay_file`, streams
    /// its history and title.
    fn open_agent(
        &self,
        client_id: &str,
        path: &Path,
        ctx: Option<&PromptContext>,
        replay_file: bool,
    ) -> Result<Vec<SessionConfigOption>, RpcError> {
        if replay_file && let Some(ctx) = ctx {
            let replay = self.show_recorded(path, ctx)?;
            if let Some(title) = replay.title {
                let _ = ctx.update(SessionUpdate::SessionInfoUpdate(SessionInfoUpdate {
                    title: Some(title),
                    updated_at: None,
                    history_cursor: None,
                    history_end: None,
                }));
            }
        }
        lock(&self.ids).read_only.insert(client_id.to_owned(), None);
        Ok(Vec::new())
    }

    /// Shows the recorded session at `path`, which another kage process
    /// records, without hosting it, for a load that would record it: one
    /// that would not is refused instead, since it asked to run prompts.
    /// The client reads it but cannot prompt
    /// it, and a notice of kind [`READ_ONLY_NOTICE_KIND`] says so. With
    /// `replay_file`, streams its history and title first. What the other
    /// process records later reaches the client as it lands, through
    /// [`follow_held`].
    fn open_held(
        &self,
        client_id: &str,
        path: &Path,
        ctx: Option<&PromptContext>,
        replay_file: bool,
    ) -> Result<Vec<SessionConfigOption>, RpcError> {
        let bytes = std::fs::metadata(path).map_or(0, |meta| meta.len());
        let Outline { replay, timeline } = outline_native(path)?;
        let providers = self.host.providers();
        let usage = held_usage(&replay, &providers.registry);
        let settings = super::options::Settings::recorded(&replay, &providers);
        let limit = self.history_window.load(Ordering::SeqCst);
        let records = timeline.items().len();
        let start = records - window(timeline.items(), limit).0.len();
        let notice = SessionUpdate::Notice(NoticeUpdate {
            tone: NoticeTone::Warn,
            text: "Another kage process is recording this session, so it is read-only here."
                .to_owned(),
            transient: false,
            kind: Some(READ_ONLY_NOTICE_KIND.to_owned()),
        });
        if let Some(ctx) = ctx {
            if replay_file {
                for update in recorded_updates(&timeline, limit)? {
                    let _ = ctx.update(update);
                }
                self.announce_restored(path, replay.header.session, &replay, ctx);
                if let Some(title) = replay.title.clone() {
                    let _ = ctx.update(SessionUpdate::SessionInfoUpdate(SessionInfoUpdate {
                        title: Some(title),
                        ..SessionInfoUpdate::default()
                    }));
                }
            }
            for update in std::iter::once(notice).chain(usage) {
                let _ = ctx.update(update);
            }
        } else {
            for update in std::iter::once(notice).chain(usage) {
                let _ = send_update(&self.peer, client_id, update);
            }
        }
        let shown = Followed {
            bytes,
            records,
            start,
            sent: updates_between(&timeline, start..records)?.len(),
            last: timeline.items().last().cloned(),
            title: replay.title,
            settings: settings.clone(),
        };
        let (stop, stopped) = crossbeam_channel::bounded(0);
        lock(&self.ids)
            .read_only
            .insert(client_id.to_owned(), Some(stop));
        follow_held(
            Arc::clone(&self.host),
            self.peer.clone(),
            client_id.to_owned(),
            path.to_path_buf(),
            shown,
            stopped,
        );
        Ok(config_options(&self.host.models(), &settings))
    }

    /// Shows `ctx` the recorded session at `path`, its latest items and
    /// the agents it started, and returns the rest of what it holds.
    fn show_recorded(&self, path: &Path, ctx: &PromptContext) -> Result<ReplayResult, RpcError> {
        let Outline { replay, timeline } = outline_native(path)?;
        for update in recorded_updates(&timeline, self.history_window.load(Ordering::SeqCst))? {
            let _ = ctx.update(update);
        }
        self.keep_timeline(timeline);
        self.announce_restored(path, replay.header.session, &replay, ctx);
        Ok(replay)
    }

    /// Keeps the timeline a client was just shown, which is most likely the
    /// one whose older pages it asks for next.
    pub(super) fn keep_timeline(&self, timeline: RecordedTimeline) -> Arc<RecordedTimeline> {
        let timeline = Arc::new(timeline);
        *lock(&self.paged) = Some(Arc::clone(&timeline));
        timeline
    }

    /// The timeline of the session at `path` as its file is now, read again
    /// only when the file changed since the last page.
    fn paged_timeline(&self, path: &Path) -> Result<Arc<RecordedTimeline>, RpcError> {
        let paged = lock(&self.paged).clone();
        match paged {
            Some(timeline) if timeline.is_current(path) => Ok(timeline),
            _ => Ok(self.keep_timeline(outline_native(path)?.timeline)),
        }
    }

    /// Tells the client what became of the prompts an earlier connection of
    /// its own sent to the session `client_id` it just opened, when `meta`
    /// asks for some. Those that still wait are its own from then on, so
    /// this runs inside `hold_events`: none is read in between.
    pub(super) fn account_for(
        &self,
        client_id: &str,
        meta: Option<&NewSessionMeta>,
        ctx: &PromptContext,
    ) -> Result<(), RpcError> {
        let asked = meta
            .and_then(|meta| meta.kage.as_ref())
            .map_or(&[][..], |kage| &kage.sent_prompts);
        if asked.is_empty() {
            return Ok(());
        }
        let mut update = SentPromptsUpdate::default();
        if let Some(external) = self.external_session(client_id) {
            let lost = asked.iter().filter(|id| !external.took(id));
            update.lost = lost.cloned().collect();
            let _ = ctx.update(SessionUpdate::SentPrompts(update));
            return Ok(());
        }
        let path = self.recorded_path(client_id)?;
        let session = crate::engine::session_id_of(&path)
            .ok_or_else(|| RpcError::internal("bad session file name"))?;
        self.host.engine.hold_events(|| {
            let recorded = self.paged_timeline(&path)?;
            let mut live = lock(&self.host.live);
            for id in asked {
                let read = super::message_id(id).and_then(|id| {
                    let live = live.adopt_prompt(session, id, self.connection);
                    live.or_else(|| recorded.holds(id).then_some(true))
                });
                match read {
                    Some(true) => {}
                    Some(false) => update.waiting.push(id.clone()),
                    None => update.lost.push(id.clone()),
                }
            }
            drop(live);
            let _ = ctx.update(SessionUpdate::SentPrompts(update));
            Ok(())
        })
    }

    /// Announces the finished agents the recorded session `root`
    /// started, at every depth: `root`'s own through `ctx`, deeper ones
    /// on the session of the agent that started them. Agents the live
    /// tree still tracks are left to the live attach, which knows their
    /// true state.
    pub(super) fn announce_restored(
        &self,
        path: &Path,
        root: SessionId,
        replay: &ReplayResult,
        ctx: &PromptContext,
    ) {
        for (parent, update) in restored_subagents(path, root, replay, &self.host.live) {
            let update = SessionUpdate::SubagentUpdate(update);
            if parent == root {
                let _ = ctx.update(update);
            } else {
                let _ = send_update(&self.peer, &parent.to_string(), update);
            }
        }
    }

    /// The file of the recorded session `client_id` names.
    pub(super) fn recorded_path(&self, client_id: &str) -> Result<PathBuf, RpcError> {
        kage_session::find_by_prefix(&self.host.sessions, client_id)
            .map_err(|e| RpcError::internal(e.to_string()))?
            .ok_or_else(|| RpcError::new(-32602, format!("unknown session {client_id}")))
    }

    /// [`Self::recorded_path`] for an action that needs the whole
    /// conversation in the file, so the session cannot be `done` when it is
    /// open and kage could not save all of it.
    fn complete_path(&self, client_id: &str, done: &str) -> Result<PathBuf, RpcError> {
        let path = self.recorded_path(client_id)?;
        let unsaved = crate::engine::session_id_of(&path)
            .is_some_and(|id| lock(&self.host.live).is_unsaved(id));
        if unsaved {
            return Err(RpcError::new(-32603, unsaved_refusal(done)));
        }
        Ok(path)
    }

    /// Copies the recorded session `req.session_id` names into a new
    /// session, whole or up to the prompt `req.before` names.
    pub(super) fn fork_recorded(
        &self,
        req: &SessionForkRequest,
    ) -> Result<SessionForkResponse, RpcError> {
        let path = self.complete_path(&req.session_id, "forked")?;
        require_native_backend(&path)?;
        let at = match (&req.before, &req.at) {
            (None, Some(at)) => kage_session::resolve_entry_prefix(&path, at)
                .map_err(|e| RpcError::new(-32602, e.to_string()))?,
            (before, _) => fork_point(&path, before.as_ref())?,
        };
        let id = SessionId::new();
        let dst = kage_session::layout::project_of(&path).join(format!("{id}.jsonl"));
        let truncated = kage_session::fork(&path, &dst, id, at).map_err(|e| match e {
            SessionError::ExternalFork { .. } => external_backend_error(),
            other => RpcError::internal(other.to_string()),
        })?;
        self.host.news.sessions();
        Ok(SessionForkResponse {
            session_id: id.to_string(),
            truncated,
        })
    }

    /// The recorded session `client_id` names as a Markdown transcript.
    pub(super) fn export_recorded(
        &self,
        client_id: &str,
    ) -> Result<SessionExportResponse, RpcError> {
        let path = self.complete_path(client_id, "exported")?;
        require_native_backend(&path)?;
        let replay = kage_session::replay(&path).map_err(|e| RpcError::internal(e.to_string()))?;
        Ok(SessionExportResponse {
            markdown: render_session_markdown(&replay),
        })
    }

    /// One page of the recorded session `req.session_id` names,
    /// ending just before `req.cursor` or at the tail the opening
    /// window left off.
    pub(super) fn history(
        &self,
        req: &SessionHistoryRequest,
    ) -> Result<SessionHistoryResponse, RpcError> {
        let path = self.recorded_path(&req.session_id)?;
        let recorded = self.paged_timeline(&path)?;
        let timeline = recorded.items();
        let end = match req.cursor {
            Some(cursor) => usize::try_from(cursor)
                .unwrap_or(usize::MAX)
                .min(timeline.len()),
            None => timeline.len().saturating_sub(
                window(timeline, self.history_window.load(Ordering::SeqCst))
                    .0
                    .len(),
            ),
        };
        if end == 0 {
            return Ok(SessionHistoryResponse::default());
        }
        let limit = usize::try_from(req.limit.unwrap_or(HISTORY_PAGE).clamp(1, MAX_HISTORY_PAGE))
            .unwrap_or(usize::MAX);
        let mut start = end.saturating_sub(limit);
        while start > 0 && !opens_window(timeline, start) {
            start -= 1;
        }
        Ok(SessionHistoryResponse {
            updates: updates_between(&recorded, start..end)?
                .into_iter()
                .map(Into::into)
                .collect(),
            cursor: (start > 0).then_some(u64::try_from(start).unwrap_or(u64::MAX)),
        })
    }
}

fn external_backend_error() -> RpcError {
    RpcError::new(
        -32602,
        "recorded external sessions cannot be opened, forked or exported",
    )
}

/// The recorded session at `path` with its timeline left in the file.
pub(super) fn outline_native(path: &Path) -> Result<Outline, RpcError> {
    require_native_backend(path)?;
    Outline::read(path).map_err(session_error)
}

#[expect(clippy::needless_pass_by_value, reason = "it is used in map_err")]
fn session_error(error: SessionError) -> RpcError {
    RpcError::internal(error.to_string())
}

fn require_native_backend(path: &Path) -> Result<(), RpcError> {
    let mut reader =
        SessionReader::iter(path).map_err(|_| RpcError::internal("cannot read session header"))?;
    match reader.next() {
        Some(Ok(SessionEntry::Header(header))) if header.backend.is_none() => Ok(()),
        Some(Ok(SessionEntry::Header(_))) => Err(external_backend_error()),
        _ => Err(RpcError::internal("cannot read session header")),
    }
}

/// The entry a fork of `path` copies through, in the conversation: the
/// one just before the prompt `before` names, or the conversation's
/// tip when `before` is absent. An undone session's last line is a
/// branch marker no fork can copy through.
fn fork_point(path: &Path, before: Option<&PromptRef>) -> Result<EntryId, RpcError> {
    let tree =
        kage_session::SessionTree::read(path).map_err(|e| RpcError::internal(e.to_string()))?;
    let Some(before) = before else {
        return Ok(tree.head());
    };
    let prompt = prompt_in(&tree, before)?;
    tree.parent(prompt)
        .ok_or_else(|| RpcError::internal("the prompt has no entry before it"))
}

/// The entry of the prompt `before` names in the conversation of the
/// recorded session at `path`.
///
/// # Errors
///
/// Fails when the file cannot be read or the conversation has no such
/// prompt.
pub(super) fn prompt_entry(path: &Path, before: &PromptRef) -> Result<EntryId, RpcError> {
    let tree =
        kage_session::SessionTree::read(path).map_err(|e| RpcError::internal(e.to_string()))?;
    prompt_in(&tree, before)
}

/// The entry of the prompt `before` names among the ancestry of
/// `tree`'s head, counted from the end when `before` says how many
/// same prompts came later, else from the start. The turns an undo or
/// rewind dropped are not counted, as a client shows only the
/// conversation.
fn prompt_in(tree: &kage_session::SessionTree, before: &PromptRef) -> Result<EntryId, RpcError> {
    let ancestry = tree.ancestry(tree.head());
    let same = |entry: &&&SessionEntry| {
        matches!(entry, SessionEntry::Message(m)
            if m.message.role == Role::User
                && is_prompt(&m.message, before.text.as_deref()))
    };
    let found = match before.later {
        Some(later) => ancestry
            .iter()
            .rev()
            .filter(same)
            .nth(usize::try_from(later).unwrap_or(usize::MAX)),
        None => ancestry
            .iter()
            .filter(same)
            .nth(usize::try_from(before.occurrence).unwrap_or(usize::MAX)),
    };
    found
        .map(|entry| entry.id())
        .ok_or_else(|| RpcError::new(-32602, "the session has no such prompt"))
}

/// Whether a client shows the prompt `message` with the text `shown`. What
/// agents sent along with the user's words is shown apart from them.
fn is_prompt(message: &Message, shown: Option<&str>) -> bool {
    let text = prompt_text(message);
    text == shown
        || text.is_some_and(|text| {
            let parts = user_text::split(text);
            matches!(parts.first(), Some(UserText::Typed(words)) if Some(words.as_str()) == shown)
        })
}

/// The first text block of a user message: the prompt as typed, ahead
/// of any attachment rendered as text. `None` when the prompt has no
/// text block, such as an image-only message.
fn prompt_text(message: &Message) -> Option<&str> {
    message.content.iter().find_map(|block| match block {
        Content::Text { text } => Some(text.as_str()),
        _ => None,
    })
}

/// The subagent updates that rebuild the finished agents of the
/// recorded session `root`: the ones its `replay` started, compacted
/// away or not, then each agent's own from that agent's file in `dir`,
/// parents first. Each comes with the session whose call started it.
/// The records come from the `<agent>` and `<swarm>` results the
/// engine wrote, so they survive a restart. Agents `live` tracks are left
/// out. Its lock is taken once the files are read, because a session can
/// have hundreds of agents and every other session waits for that lock.
pub(super) fn restored_subagents(
    root_path: &Path,
    root: SessionId,
    replay: &ReplayResult,
    live: &Mutex<Live>,
) -> Vec<(SessionId, SubagentUpdate)> {
    let mut tree = AgentTree::default();
    tree.restore(root, replay.agent_messages());
    let mut pending: Vec<SessionId> = tree
        .under(root)
        .into_iter()
        .map(|(_, node)| node.session)
        .collect();
    let mut seen = HashSet::new();
    let chain = kage_session::layout::fork_chain(root_path);
    while let Some(session) = pending.pop() {
        if !seen.insert(session) {
            continue;
        }
        let file = kage_session::layout::agent_in(&chain, session);
        let Ok(messages) = kage_session::agent_messages(&file) else {
            continue;
        };
        tree.restore(session, &messages);
        pending.extend(
            tree.under(session)
                .into_iter()
                .map(|(_, node)| node.session),
        );
    }
    let live = lock(live);
    tree.under(root)
        .into_iter()
        .filter(|(_, node)| !live.tracks(node.session))
        .map(|(_, node)| (node.parent, restored_update(node)))
        .collect()
}

/// The announcement of a finished agent rebuilt from a stored result.
fn restored_update(node: &AgentNode) -> SubagentUpdate {
    SubagentUpdate {
        subagent_session_id: node.session.to_string(),
        name: Some(node.agent.clone()),
        task: Some(node.description.clone()),
        capabilities: Some(SubagentSessionCapabilities { cancel: false }),
        state: Some(match node.state {
            AgentState::Done => SubagentState::Completed,
            AgentState::Failed => SubagentState::Failed,
            AgentState::Cancelled => SubagentState::Cancelled,
            AgentState::Queued => SubagentState::Queued,
            AgentState::Running => SubagentState::Running,
        }),
        swarm: node.swarm.as_ref().map(|member| SubagentSwarm {
            id: member
                .batch
                .as_ref()
                .map_or_else(|| node.tool_call_id.to_string(), ToString::to_string),
            item: member.item.clone(),
            index: member.index,
            total: member.total,
        }),
        reason: node
            .error
            .clone()
            .filter(|_| node.state == AgentState::Failed),
        tool_call_id: Some(node.tool_call_id.to_string()),
        usage: super::bridge::agent_usage(node),
        model: super::bridge::agent_model(node),
        thinking: super::bridge::agent_thinking(node),
        background: node.background,
    }
}

/// The tail of `timeline` a client showing at most `limit` items gets:
/// the latest items, at most `limit` of them, never starting on a tool
/// result, whose call would be left out, and small enough that the
/// updates it becomes fit the client's opening-window budget. `0`
/// means no limit. Returns the tail and how many prompts the user
/// typed before it, which it leaves out with their replies.
pub(super) fn window(timeline: &[TimelineItem], limit: u32) -> (&[TimelineItem], Option<usize>) {
    let limit = usize::try_from(limit).unwrap_or(usize::MAX);
    if limit == 0 {
        return (timeline, None);
    }
    let fields = |item: &TimelineItem| matches!(item, TimelineItem::TurnField { .. });
    let shown = (0..timeline.len())
        .rev()
        .filter(|at| !fields(&timeline[*at]));
    let floor = shown.take(limit).last().unwrap_or(0);
    let start = if floor == 0 {
        0
    } else {
        (floor..timeline.len())
            .find(|at| opens_window(timeline, *at))
            .or_else(|| (0..floor).rev().find(|at| opens_window(timeline, *at)))
            .unwrap_or(0)
    };
    let start = bounded_start(timeline, start);
    if start == 0 {
        return (timeline, None);
    }
    let prompts = timeline[..start]
        .iter()
        .filter(|item| matches!(item, TimelineItem::Message(m) if crate::title::typed_prompt(m)))
        .count();
    (&timeline[start..], Some(prompts))
}

/// Whether an item can open a window: a tool result cannot, because
/// its call would be left out, and neither can a field of an earlier turn.
fn opens_window(timeline: &[TimelineItem], at: usize) -> bool {
    match &timeline[at] {
        TimelineItem::Message(message) => message.role != Role::ToolResult,
        TimelineItem::Compaction(_) => true,
        TimelineItem::TurnField { .. } | TimelineItem::RunStopped(_) => false,
    }
}

/// An upper bound on the updates replaying `timeline` produces: one
/// per content block, plus one for the run end a message can close. The
/// field of a turn goes on that end and takes no room of its own.
fn update_bound(timeline: &[TimelineItem]) -> usize {
    timeline
        .iter()
        .map(|item| match item {
            TimelineItem::Compaction(_) | TimelineItem::RunStopped(_) => 1,
            TimelineItem::TurnField { .. } => 0,
            TimelineItem::Message(message) => message.content.len() + 1,
        })
        .sum()
}

/// Advance `start` until the updates replaying `timeline[start..]`
/// fit the opening-window budget, leaving room for the notice a
/// windowed replay may add in front of them. A client keeps the window
/// in the same buffer as live output, so a larger one would be trimmed
/// before it could be read. The window still opens on an item that
/// can open it.
fn bounded_start(timeline: &[TimelineItem], mut start: usize) -> usize {
    let budget = OPENING_WINDOW_BLOCKS.saturating_sub(1);
    let mut bound = update_bound(&timeline[start..]);
    while start < timeline.len() && bound > budget {
        let Some(next) = (start + 1..timeline.len()).find(|at| opens_window(timeline, *at)) else {
            break;
        };
        bound -= update_bound(&timeline[start..next]);
        start = next;
    }
    start
}

/// The prompt that opened the run a slice of `timeline` starting at
/// `end` falls inside, so its updates still close the run.
fn run_opener(timeline: &[TimelineItem], end: usize) -> Option<&Message> {
    timeline[..end].iter().rev().find_map(|item| match item {
        TimelineItem::Message(message) if opens_run(message) => Some(message.as_ref()),
        _ => None,
    })
}

/// The updates replaying `timeline` to a client showing at most `limit`
/// items: the [`window`], after a notice saying what it leaves out, and
/// for a windowed client a `session_info_update` naming the cursors
/// just before and just after the window, so later growth cannot
/// repeat what it showed and a trim that drops the window can page it
/// again.
pub(super) fn windowed_updates(timeline: &[TimelineItem], limit: u32) -> Vec<SessionUpdate> {
    let (tail, left_out) = window(timeline, limit);
    let shown = timeline.len() - tail.len()..timeline.len();
    let updates = replay_updates(tail, run_opener(timeline, shown.start));
    framed(updates, &shown, left_out, limit)
}

/// [`windowed_updates`] of a timeline that is still in its file, of which
/// only the window is read.
pub(super) fn recorded_updates(
    timeline: &RecordedTimeline,
    limit: u32,
) -> Result<Vec<SessionUpdate>, RpcError> {
    let items = timeline.items();
    let (tail, left_out) = window(items, limit);
    let shown = items.len() - tail.len()..items.len();
    let updates = updates_between(timeline, shown.clone())?;
    Ok(framed(updates, &shown, left_out, limit))
}

/// The updates replaying the items of `range`, read from their file.
fn updates_between(
    timeline: &RecordedTimeline,
    range: Range<usize>,
) -> Result<Vec<SessionUpdate>, RpcError> {
    let opener = run_opener(timeline.items(), range.start);
    let items = timeline.load(range).map_err(session_error)?;
    Ok(replay_updates(&items, opener))
}

/// `window`, the updates of the items `shown`, between what
/// [`windowed_updates`] sends before and after them.
fn framed(
    window: Vec<SessionUpdate>,
    shown: &Range<usize>,
    left_out: Option<usize>,
    limit: u32,
) -> Vec<SessionUpdate> {
    let mut updates = Vec::new();
    if let Some(prompts) = left_out {
        let text = match prompts {
            0 => "the start of this conversation is not shown".to_owned(),
            1 => "1 earlier prompt and its replies are not shown".to_owned(),
            n => format!("{n} earlier prompts and their replies are not shown"),
        };
        updates.push(SessionUpdate::Notice(NoticeUpdate {
            tone: NoticeTone::Info,
            text,
            transient: false,
            kind: Some(HISTORY_NOTICE_KIND.to_owned()),
        }));
    }
    updates.extend(window);
    if limit > 0 {
        updates.push(SessionUpdate::SessionInfoUpdate(SessionInfoUpdate {
            history_cursor: Some(u64::try_from(shown.start).unwrap_or(u64::MAX)),
            history_end: Some(u64::try_from(shown.end).unwrap_or(u64::MAX)),
            ..SessionInfoUpdate::default()
        }));
    }
    updates
}

/// Whether `message` starts a run: a user message with words, an image
/// or audio.
pub(super) fn opens_run(message: &Message) -> bool {
    message.role == Role::User
        && message.content.iter().any(|block| {
            matches!(
                block,
                Content::Text { .. } | Content::Image { .. } | Content::Audio { .. }
            )
        })
}

/// The `session/update`s that show `timeline` as the live bridge showed
/// it: user chunks, then each assistant block and tool result mapped
/// through [`to_update`], and at each compaction a `_kage/compaction`
/// update carrying the counts and token delta the file recorded. The
/// timeline is the user's view, so the turns a compaction summarized
/// are all here, with the card where the compaction ran.
/// Thoughts and tool calls carry the durations the file recorded, and
/// each run that ended closes with a `_kage/turn` end saying when and
/// how long, and then the fields packages set on it. No `plan` update: the todo list lives in memory only, so
/// a resumed session starts with an empty plan.
///
/// A `timeline` that starts inside a run names the prompt that opened it
/// as `opener`, so the run still ends as it would in the whole replay.
pub(super) fn replay_updates<'a>(
    timeline: &'a [TimelineItem],
    opener: Option<&'a Message>,
) -> Vec<SessionUpdate> {
    replay_with(timeline, opener, to_update)
}

/// [`replay_updates`] with `project` in place of [`to_update`], which
/// gets every replayed event with the calls seen before it.
pub(super) fn replay_with<'a>(
    timeline: &'a [TimelineItem],
    opener: Option<&'a Message>,
    project: impl Fn(&mut HashMap<String, SeenCall>, &LoopEvent) -> Option<SessionUpdate>,
) -> Vec<SessionUpdate> {
    let mut seen = HashMap::new();
    let mut run: Option<(&Message, Option<&Message>)> = opener.map(|start| (start, None));
    let mut updates = Vec::new();
    for item in timeline {
        let message = match item {
            TimelineItem::Compaction(record) => {
                // The card sits where the compaction ran, which for an
                // automatic one is between the turns of a still-open
                // run. Close the run only when its last word is a
                // reply without calls, like the trailing check below;
                // otherwise the run's remaining turns would split off
                // into a phantom second run.
                if let Some((start, Some(last))) = run
                    && last.role == Role::Assistant
                    && !last
                        .content
                        .iter()
                        .any(|block| matches!(block, Content::ToolCall { .. }))
                {
                    updates.extend(run_end(start, last.id, last.ts));
                    run = None;
                }
                updates.push(SessionUpdate::Compaction(CompactionUpdate {
                    phase: CompactionPhase::Complete,
                    kept: Some(u64::try_from(record.kept).unwrap_or_default()),
                    summarized: Some(u64::try_from(record.summarized).unwrap_or_default()),
                    before: record.before,
                    after: record.after,
                    summary: Some(record.summary.clone()),
                }));
                continue;
            }
            TimelineItem::TurnField { turn, field, at } => {
                if let Some((start, last)) = run
                    && last.unwrap_or(start).id == *turn
                {
                    updates.extend(run_end(start, *turn, last.map_or(*at, |last| last.ts)));
                    run = None;
                }
                updates.push(turn_field_update(*turn, field));
                continue;
            }
            TimelineItem::RunStopped(stopped) => {
                let kind = stopped.error.clone();
                updates.extend(project(&mut seen, &LoopEvent::Error { kind }));
                let end = run
                    .and_then(|(start, last)| run_end(start, last.unwrap_or(start).id, stopped.at));
                updates.extend(end);
                run = None;
                continue;
            }
            TimelineItem::Message(message) => message,
        };
        if opens_run(message) {
            updates.extend(run.and_then(|(start, last)| run_end(start, last?.id, last?.ts)));
            run = Some((message, None));
        } else if let Some((_, last)) = &mut run {
            *last = Some(message);
        }
        for block in &message.content {
            if let Content::ToolResultBlock {
                call_id, output, ..
            } = block
                && let Some((_, input, _)) = kage_core::event::split_edited(output)
            {
                let id = call_id.clone();
                let edited = LoopEvent::ToolCallEdited { id, input };
                updates.extend(project(&mut seen, &edited));
            }
            let update = match (message.role, block) {
                (_, Content::Text { text } | Content::Thinking { text, .. }) if text.is_empty() => {
                    None
                }
                (Role::User, Content::Text { text }) => Some(user_chunk(ContentBlock::text(text))),
                (Role::User, Content::Image { source, mime }) => {
                    Some(user_chunk(source_block(source, mime, ContentBlock::Image)))
                }
                (Role::User, Content::Audio { source, mime }) => {
                    Some(user_chunk(source_block(source, mime, ContentBlock::Audio)))
                }
                // A tool's images and clips ride its result, below.
                (Role::ToolResult, Content::Image { .. } | Content::Audio { .. }) => None,
                (Role::ToolResult, Content::ToolResultBlock { call_id, .. }) => {
                    replay_event(message.id, block)
                        .map(|event| with_tool_media(event, message, call_id))
                        .and_then(|e| project(&mut seen, &e))
                        .map(|update| timed(update, recorded_ms(message, block)))
                }
                (_, block) => replay_event(message.id, block)
                    .and_then(|e| project(&mut seen, &e))
                    .map(|update| timed(update, recorded_ms(message, block))),
            };
            updates.extend(update);
        }
    }
    // A run whose last word is a reply without calls has ended; any
    // other may still be in flight.
    if let Some((start, Some(last))) = run
        && last.role == Role::Assistant
        && !last
            .content
            .iter()
            .any(|block| matches!(block, Content::ToolCall { .. }))
    {
        updates.extend(run_end(start, last.id, last.ts));
    }
    updates
}

/// How often a read-only view checks the file another kage process
/// records for new records and for the lock's release.
const FOLLOW_EVERY: Duration = Duration::from_secs(1);

/// What a read-only view has shown of the file it follows.
struct Followed {
    /// The file's length when it was last read.
    bytes: u64,
    /// The timeline items the file held then.
    records: usize,
    /// The first timeline item the view shows.
    start: usize,
    /// How many updates the items from `start` made.
    sent: usize,
    /// The title the view shows.
    title: Option<String>,
    /// The last timeline item the file held, which a longer file must
    /// still hold in place unless it was rewritten.
    last: Option<TimelineItem>,
    /// The recorded settings the view shows.
    settings: super::options::Settings,
}

impl Followed {
    /// The updates for what the file at `path` recorded since it was last
    /// read: the tail of the replay from `start` past the updates already
    /// sent, which works because a replay of a longer file starts with
    /// the updates of the shorter one, then the recorded settings when
    /// they changed, the usage and a changed title. `None` once the file no longer
    /// extends what was shown, such as after a rewind, even one a longer
    /// turn followed.
    fn advance(&mut self, path: &Path, host: &Host) -> Option<Vec<SessionUpdate>> {
        let bytes = std::fs::metadata(path).map_or(self.bytes, |meta| meta.len());
        if bytes == self.bytes {
            return Some(Vec::new());
        }
        let Ok(Outline { replay, timeline }) = Outline::read(path) else {
            return Some(Vec::new());
        };
        let items = timeline.items();
        let kept = self.records.checked_sub(1).and_then(|at| items.get(at));
        if kept != self.last.as_ref() {
            return None;
        }
        let Ok(mut updates) = updates_between(&timeline, self.start..items.len()) else {
            return Some(Vec::new());
        };
        let mut fresh = updates.split_off(self.sent.min(updates.len()));
        self.sent += fresh.len();
        self.bytes = bytes;
        self.records = items.len();
        self.last = items.last().cloned();
        let providers = host.providers();
        let registry = &providers.registry;
        let settings = super::options::Settings::recorded(&replay, &providers);
        if settings != self.settings {
            fresh.push(SessionUpdate::ConfigOptionUpdate(ConfigOptionUpdate {
                config_options: config_options(&host.models(), &settings),
            }));
            self.settings = settings;
        }
        fresh.extend(held_usage(&replay, registry));
        if replay.title != self.title {
            self.title.clone_from(&replay.title);
            fresh.push(SessionUpdate::SessionInfoUpdate(SessionInfoUpdate {
                title: replay.title,
                ..SessionInfoUpdate::default()
            }));
        }
        Some(fresh)
    }
}

/// Sends `client_id` what another kage process records into `path`, as
/// it lands, checking every [`FOLLOW_EVERY`]. Stops when the client
/// closes the view, which disconnects `stopped`, or when an update
/// cannot be sent. Once the recording process lets the file go, sends
/// what it recorded last and a notice of kind [`RELEASED_NOTICE_KIND`],
/// then stops; a rewritten file ends the view with a plain notice. A
/// view whose thread cannot start shows the file as it was.
fn follow_held(
    host: Arc<Host>,
    peer: AgentPeer,
    client_id: String,
    path: PathBuf,
    mut shown: Followed,
    stopped: crossbeam_channel::Receiver<()>,
) {
    let follow = move || {
        let tick = crossbeam_channel::tick(FOLLOW_EVERY);
        loop {
            crossbeam_channel::select! {
                recv(stopped) -> _ => return,
                recv(tick) -> _ => {}
            }
            let released = !kage_session::is_locked(&path);
            let (mut updates, end) = match shown.advance(&path, &host) {
                Some(updates) => (updates, released.then(released_notice)),
                None => (Vec::new(), Some(rewritten_notice())),
            };
            let done = end.is_some();
            updates.extend(end);
            for update in updates {
                if send_update(&peer, &client_id, update).is_err() {
                    return;
                }
            }
            if done {
                return;
            }
        }
    };
    let _ = std::thread::Builder::new()
        .name("kage-follow".into())
        .spawn(follow);
}

/// The context fill and cost of the recorded session `replay`, priced
/// with `registry` where no cost was recorded, against its model's
/// context window, or the window a live session assumes when `registry`
/// knows none.
fn held_usage(
    replay: &ReplayResult,
    registry: &kage_provider::ProviderRegistry,
) -> Option<SessionUpdate> {
    let mut usage = crate::engine::usage_from_replay(replay, registry);
    usage.context_window = crate::runtime_env::context_window_for(registry, &replay.model)
        .unwrap_or(kage_loop::DEFAULT_CONTEXT_WINDOW);
    super::bridge::usage_update(&usage)
}

/// The notice that kage stopped saving the session, for a client that was
/// not there when it happened.
pub(super) fn unsaved_notice() -> SessionUpdate {
    SessionUpdate::Notice(NoticeUpdate {
        tone: NoticeTone::Warn,
        text: crate::engine::UNSAVED.to_owned(),
        transient: false,
        kind: None,
    })
}

/// The notice that the process recording a read-only session let it go.
fn released_notice() -> SessionUpdate {
    SessionUpdate::Notice(NoticeUpdate {
        tone: NoticeTone::Info,
        text: "The other kage process closed this session.".to_owned(),
        transient: false,
        kind: Some(RELEASED_NOTICE_KIND.to_owned()),
    })
}

/// The notice that the process recording a read-only session rewrote
/// what the view shows, so the view stops following it.
fn rewritten_notice() -> SessionUpdate {
    SessionUpdate::Notice(NoticeUpdate {
        tone: NoticeTone::Info,
        text: "The other kage process rewrote this session. Open it again to see it as it is now."
            .to_owned(),
        transient: false,
        kind: None,
    })
}

/// A failed update for each tool call in `history` with no recorded
/// result: the engine stopped before the call finished, such as a
/// desktop app that quit mid-run, so nothing will ever answer it.
pub(super) fn interrupted_calls(history: &[Arc<Message>]) -> Vec<SessionUpdate> {
    let answered: HashSet<String> = history
        .iter()
        .flat_map(|message| &message.content)
        .filter_map(|block| match block {
            Content::ToolResultBlock { call_id, .. } => Some(call_id.to_string()),
            _ => None,
        })
        .collect();
    history
        .iter()
        .flat_map(|message| &message.content)
        .filter_map(|block| match block {
            Content::ToolCall { id, .. } if !answered.contains(&id.to_string()) => {
                Some(SessionUpdate::ToolCallUpdate(ToolCallUpdate {
                    tool_call_id: id.to_string(),
                    status: Some(ToolCallStatus::Failed),
                    content: Some(vec![super::bridge::text_content(
                        "Interrupted: kage stopped before this call finished.".to_owned(),
                    )]),
                    ..ToolCallUpdate::default()
                }))
            }
            _ => None,
        })
        .collect()
}

/// What an agent's own file holds of it.
#[derive(Default)]
struct AgentFileStats {
    /// Its last word is a reply.
    finished: bool,
    /// The model it ran.
    model: String,
    /// The thinking level its runs sent, fitted to the model.
    thinking: Option<kage_core::ThinkingLevel>,
    /// Its usage, priced where no cost was recorded.
    usage: kage_core::protocol::Usage,
    /// The tool calls it made.
    tool_calls: u32,
}

/// What an agent's own file at `path` holds of it, its usage priced
/// with `registry` where no cost was recorded. An unreadable file holds
/// nothing.
fn agent_file_stats(path: &Path, registry: &kage_provider::ProviderRegistry) -> AgentFileStats {
    let Ok(Outline { replay, .. }) = Outline::read(path) else {
        return AgentFileStats::default();
    };
    let calls = replay
        .history
        .iter()
        .flat_map(|message| &message.content)
        .filter(|block| matches!(block, Content::ToolCall { .. }))
        .count();
    let model = kage_core::canonical_model(&replay.model);
    let chosen = replay
        .thinking_level
        .as_deref()
        .and_then(kage_core::ThinkingLevel::parse);
    AgentFileStats {
        finished: replied(&replay.history),
        thinking: crate::runtime_env::reasoning_for(registry, &model).resolve(chosen),
        model,
        usage: crate::engine::usage_from_replay(&replay, registry),
        tool_calls: u32::try_from(calls).unwrap_or(u32::MAX),
    }
}

/// The agents that the `agent` and `swarm` calls `history` never got a
/// result for started, found in `dir` by the `kage:agent` marker each
/// agent's file starts with. A run cut off mid-swarm leaves no result
/// to restore them from, yet the members that finished hold their
/// replies; each reads as completed when its last word is a reply
/// without calls, and as failed otherwise. Its model, usage and tool
/// calls come from its own file, priced with `registry` where the file
/// recorded no cost.
pub(super) fn orphaned_agents(
    root_path: &Path,
    root: SessionId,
    history: &[Arc<Message>],
    registry: &kage_provider::ProviderRegistry,
) -> Vec<SubagentUpdate> {
    let answered: HashSet<String> = history
        .iter()
        .flat_map(|message| &message.content)
        .filter_map(|block| match block {
            Content::ToolResultBlock { call_id, .. } => Some(call_id.to_string()),
            _ => None,
        })
        .collect();
    let open: HashSet<String> = history
        .iter()
        .flat_map(|message| &message.content)
        .filter_map(|block| match block {
            Content::ToolCall { id, name, .. }
                if (name == "agent" || name == "swarm") && !answered.contains(&id.to_string()) =>
            {
                Some(id.to_string())
            }
            _ => None,
        })
        .collect();
    if open.is_empty() {
        return Vec::new();
    }
    // The session's agents directory, and beside a session still flat in
    // the sessions directory for agents recorded before the layout nested
    // them. Beside a session in a project directory are other sessions.
    let dirs = [
        Some(kage_session::layout::agents_dir(root_path)),
        root_path
            .parent()
            .filter(|_| kage_session::layout::is_flat(root_path))
            .map(Path::to_path_buf),
    ];
    let mut nodes: Vec<AgentNode> = dirs
        .into_iter()
        .flatten()
        .filter_map(|dir| std::fs::read_dir(dir).ok())
        .flatten()
        .flatten()
        .filter_map(|entry| {
            let path = entry.path();
            let session = crate::engine::session_id_of(&path)?;
            let marker = agent_marker_cached(&path)?;
            let text = |key: &str| {
                marker
                    .get(key)
                    .and_then(serde_json::Value::as_str)
                    .unwrap_or_default()
                    .to_owned()
            };
            let call = text("tool_call_id");
            if text("parent") != root.to_string() || !open.contains(&call) {
                return None;
            }
            let number = |key: &str| {
                marker
                    .get(key)
                    .and_then(serde_json::Value::as_u64)
                    .and_then(|n| u32::try_from(n).ok())
                    .unwrap_or_default()
            };
            let swarm = (!text("batch_id").is_empty()).then(|| SwarmMember {
                batch: None,
                item: text("item"),
                index: number("index"),
                total: number("total"),
            });
            let stats = agent_file_stats(&path, registry);
            Some(AgentNode {
                session,
                parent: root,
                tool_call_id: ToolCallId::new(call),
                agent: text("agent"),
                description: text("description"),
                swarm,
                state: if stats.finished {
                    AgentState::Done
                } else {
                    AgentState::Failed
                },
                model: stats.model,
                usage: stats.usage,
                tool_calls: stats.tool_calls,
                last_tool: None,
                waiting: 0,
                started: None,
                took: None,
                restored: true,
                background: false,
                error: None,
                thinking: stats.thinking,
            })
        })
        .collect();
    nodes.sort_by_key(|node| {
        (
            node.tool_call_id.to_string(),
            node.swarm.as_ref().map(|member| member.index),
        )
    });
    nodes.iter().map(restored_update).collect()
}

/// The memoized [`agent_marker_cached`] verdicts, keyed by file and
/// the (mtime, size) pair, so a session listing re-reads a file only
/// when it changed. The cap keeps restored sessions of a
/// long-lived serve from growing it without bound.
fn marker_cache() -> &'static MarkerCache {
    static PEEKED: std::sync::OnceLock<MarkerCache> = std::sync::OnceLock::new();
    PEEKED.get_or_init(|| Mutex::new(HashMap::new()))
}

/// The [`kage_session::list::agent_marker`] of the session file at
/// `path`, memoized by (mtime, size): an unchanged file yields the same
/// marker without the read.
fn agent_marker_cached(path: &Path) -> Option<serde_json::Value> {
    let Ok(meta) = std::fs::metadata(path) else {
        return None;
    };
    let stamp = (meta.modified().ok(), meta.len());
    let mut cache = lock(marker_cache());
    if let Some((seen_mtime, seen_size, marker)) = cache.get(path)
        && (*seen_mtime, *seen_size) == stamp
    {
        return marker.clone();
    }
    let marker = kage_session::list::agent_marker(path);
    if cache.len() >= 1024 {
        cache.clear();
    }
    cache.insert(path.to_path_buf(), (stamp.0, stamp.1, marker.clone()));
    marker
}

/// Whether `history` ends on a reply that calls no tool: the agent
/// finished its run.
fn replied(history: &[Arc<Message>]) -> bool {
    history.last().is_some_and(|message| {
        message.role == Role::Assistant
            && !message
                .content
                .iter()
                .any(|block| matches!(block, Content::ToolCall { .. }))
    })
}

/// The `_kage/turn` end of the run that `start` prompted and that ended
/// `at` with the message `last`.
fn run_end(start: &Message, last: MessageId, at: DateTime<Utc>) -> Option<SessionUpdate> {
    let took = (at - start.ts).to_std().ok()?;
    Some(SessionUpdate::Turn(TurnUpdate {
        phase: TurnPhase::End,
        reason: Some(TurnReason::NoToolCalls),
        at: Some(at.timestamp()),
        took_ms: Some(super::millis(took)),
        turn: Some(last.to_string()),
    }))
}

/// The `_kage/turn_field` update that sets `field` on the turn whose last
/// message is `turn`.
pub(super) fn turn_field_update(turn: MessageId, field: &TurnField) -> SessionUpdate {
    SessionUpdate::TurnField(TurnFieldUpdate {
        turn: turn.to_string(),
        package: field.package.clone(),
        name: field.name.clone(),
        text: field.text.clone(),
    })
}

/// How long `block` of `message` took, as recorded: a thought's own
/// duration, or the time the tool of a result worked.
fn recorded_ms(message: &Message, block: &Content) -> Option<u64> {
    match block {
        Content::Thinking { duration_ms, .. } => *duration_ms,
        Content::ToolResultBlock { .. } => message.took_ms,
        _ => None,
    }
}

/// `update` with the recorded duration `ms` on its thought chunk or
/// tool call update.
pub(super) fn timed(mut update: SessionUpdate, ms: Option<u64>) -> SessionUpdate {
    if ms.is_none() {
        return update;
    }
    match &mut update {
        SessionUpdate::AgentThoughtChunk(chunk) => {
            chunk.meta.get_or_insert_default().kage.duration_ms = ms;
        }
        SessionUpdate::ToolCallUpdate(call) => {
            call.meta.get_or_insert_default().kage.duration_ms = ms;
        }
        _ => {}
    }
    update
}

/// `event`, a replayed tool result, with the images and clips the
/// tool produced, which follow the result in `message`.
fn with_tool_media(mut event: LoopEvent, message: &Message, call_id: &ToolCallId) -> LoopEvent {
    if let LoopEvent::ToolCallEnd { output, .. } = &mut event {
        output.media = kage_core::tool_results(&message.content)
            .into_iter()
            .filter(|result| result.call_id == call_id)
            .flat_map(|result| result.media.into_iter().chain(result.audio))
            .filter_map(|(source, mime)| match source {
                MediaSource::Base64 { data } => Some(kage_core::ToolMedia {
                    mime: mime.to_owned(),
                    data: data.clone(),
                }),
                MediaSource::Url { .. } | MediaSource::Blob { .. } => None,
            })
            .collect();
    }
    event
}

/// The loop event that streamed `block` of message `id`, if it shows.
fn replay_event(id: MessageId, block: &Content) -> Option<LoopEvent> {
    match block {
        Content::Text { text } => Some(LoopEvent::TextDelta {
            id,
            delta: text.clone(),
        }),
        Content::Thinking { text, .. } => Some(LoopEvent::ThinkingDelta {
            id,
            delta: text.clone(),
        }),
        Content::ToolCall { id, name, input } => Some(LoopEvent::ToolCallStart {
            id: id.clone(),
            name: name.clone(),
            input_partial: input.clone(),
        }),
        Content::ToolResultBlock {
            call_id,
            output,
            is_error,
        } => Some(LoopEvent::ToolCallEnd {
            id: call_id.clone(),
            output: ToolOutput {
                is_error: *is_error,
                text: output.clone(),
                ..ToolOutput::default()
            },
        }),
        Content::Image { source, mime } => Some(match source {
            MediaSource::Base64 { data } => LoopEvent::Media {
                id,
                kind: Modality::of_mime(mime).unwrap_or(Modality::Image),
                mime: mime.clone(),
                data: data.clone(),
            },
            MediaSource::Url { url } => LoopEvent::TextDelta {
                id,
                delta: format!("\n![image]({url})\n"),
            },
            MediaSource::Blob { .. } => LoopEvent::TextDelta {
                id,
                delta: source.missing_note(mime).unwrap_or_default(),
            },
        }),
        Content::Audio { source, mime } => Some(match source {
            MediaSource::Base64 { data } => LoopEvent::Media {
                id,
                kind: Modality::of_mime(mime).unwrap_or(Modality::Audio),
                mime: mime.clone(),
                data: data.clone(),
            },
            MediaSource::Url { url } => LoopEvent::TextDelta {
                id,
                delta: format!("\n[audio]({url})\n"),
            },
            MediaSource::Blob { .. } => LoopEvent::TextDelta {
                id,
                delta: source.missing_note(mime).unwrap_or_default(),
            },
        }),
        Content::Custom { .. } => None,
    }
}

/// One `session/list` page of the client sessions recorded in `dir`,
/// newest activity first. The cursor is the offset of the page.
pub(super) fn list_page(
    dir: &Path,
    req: &ListSessionsRequest,
) -> Result<ListSessionsResponse, RpcError> {
    let start = match &req.cursor {
        Some(cursor) => cursor
            .parse::<usize>()
            .map_err(|_| RpcError::new(-32602, format!("invalid cursor {cursor}")))?,
        None => 0,
    };
    let cwd = req.cwd.as_deref().map(Path::new);
    let mut summaries: Vec<_> = kage_session::list(dir)
        .map_err(|e| RpcError::internal(e.to_string()))?
        .into_iter()
        .filter(|s| s.agent.is_none() && cwd.is_none_or(|cwd| s.cwd == cwd))
        .collect();
    summaries.sort_by_key(|s| Reverse(s.updated_at));
    let end = start.saturating_add(LIST_PAGE);
    let next_cursor = (end < summaries.len()).then(|| end.to_string());
    let sessions = summaries
        .into_iter()
        .skip(start)
        .take(LIST_PAGE)
        .map(|s| SessionInfo {
            session_id: s.id.to_string(),
            cwd: s.cwd.display().to_string(),
            title: s
                .title
                .clone()
                .or_else(|| s.label().map(|prompt| crate::truncate_one_line(prompt, 60))),
            updated_at: Some(
                s.updated_at
                    .to_rfc3339_opts(chrono::SecondsFormat::Secs, true),
            ),
            meta: (s.parent_session.is_some() || s.external_agent.is_some()).then(|| {
                SessionInfoMeta {
                    kage: Some(SessionInfoKage {
                        parent_session_id: s.parent_session.map(|parent| parent.to_string()),
                        external_agent: s.external_agent.clone(),
                    }),
                }
            }),
        })
        .collect();
    Ok(ListSessionsResponse {
        sessions,
        next_cursor,
    })
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use kage_acp::acp::TurnPhase;
    use kage_core::protocol::{CompactionRecord, OPENING_WINDOW_BLOCKS, TimelineItem};
    use kage_core::{Content, Message, Role, ToolCallId};

    use super::{
        NoticeUpdate, SessionUpdate, interrupted_calls, replay_updates, window, windowed_updates,
    };

    #[test]
    fn recorded_backend_guard_rejects_external_and_invalid_headers_without_identity() {
        use kage_session::{
            EntryId, ExternalAcpSession, FORMAT_VERSION, Header, SessionBackend, SessionEntry,
        };

        let path = std::env::temp_dir().join(format!(
            "kage-backend-{}.jsonl",
            kage_core::SessionId::new()
        ));
        let mut header = Header {
            version: FORMAT_VERSION,
            session: kage_core::SessionId::new(),
            id: EntryId::new(),
            ts: chrono::Utc::now(),
            cwd: std::path::PathBuf::from("/"),
            model: "model".into(),
            system_prompt: String::new(),
            backend: None,
            parent_session: None,
            parent_entry: None,
        };
        let write_header = |header: &Header| {
            std::fs::write(
                &path,
                format!(
                    "{}\n",
                    serde_json::to_string(&SessionEntry::Header(header.clone())).unwrap()
                ),
            )
            .unwrap();
        };
        write_header(&header);
        assert!(super::require_native_backend(&path).is_ok());
        let (writer, outline) = super::super::CliAcpAgent::open_hosted(&path, || false)
            .unwrap()
            .unwrap();
        assert_eq!(outline.replay.header.session, header.session);
        drop(writer);
        header.backend = Some(SessionBackend::ExternalAcp(ExternalAcpSession {
            agent_name: "private-agent".into(),
            protocol_version: 1,
            upstream_session_id: "private-upstream".into(),
        }));
        write_header(&header);
        let external_bytes = std::fs::read(&path).unwrap();
        assert!(super::super::CliAcpAgent::open_hosted(&path, || false).is_err());
        assert!(super::outline_native(&path).is_err());
        assert_eq!(std::fs::read(&path).unwrap(), external_bytes);
        let error = super::require_native_backend(&path)
            .unwrap_err()
            .to_string();
        assert!(!error.contains("private-agent"));
        assert!(!error.contains("private-upstream"));
        std::fs::write(&path, "not a session\n").unwrap();
        assert!(super::require_native_backend(&path).is_err());
        std::fs::remove_file(path).unwrap();
    }

    fn call(id: &str) -> Content {
        Content::ToolCall {
            id: ToolCallId::new(id),
            name: "shell".to_owned(),
            input: serde_json::json!({}),
        }
    }

    #[test]
    fn only_calls_without_a_result_read_as_interrupted() {
        let history = vec![
            Message::new(Role::Assistant, vec![call("done"), call("swarm")], None),
            Message::new(
                Role::ToolResult,
                vec![Content::ToolResultBlock {
                    call_id: ToolCallId::new("done"),
                    output: "ok".to_owned(),
                    is_error: false,
                }],
                None,
            ),
        ];
        let updates = interrupted_calls(&history.into_iter().map(Arc::new).collect::<Vec<_>>());
        assert_eq!(updates.len(), 1);
        let SessionUpdate::ToolCallUpdate(update) = &updates[0] else {
            panic!("{updates:?}");
        };
        assert_eq!(update.tool_call_id, "swarm");
        assert_eq!(update.status, Some(kage_acp::acp::ToolCallStatus::Failed));
    }

    #[test]
    fn a_produced_image_replays_as_an_image_chunk() {
        let image = Content::Image {
            source: kage_core::MediaSource::Base64 {
                data: "iVBO".to_owned(),
            },
            mime: "image/png".to_owned(),
        };
        let gone = Content::Image {
            source: kage_core::MediaSource::Blob {
                sha256: "0".repeat(64),
                size: 10,
            },
            mime: "image/png".to_owned(),
        };
        let timeline = vec![TimelineItem::Message(Arc::new(Message::new(
            Role::Assistant,
            vec![image, gone],
            None,
        )))];
        let chunks: Vec<_> = replay_updates(&timeline, None)
            .into_iter()
            .filter_map(|update| match update {
                SessionUpdate::AgentMessageChunk(chunk) => Some(chunk.content),
                _ => None,
            })
            .collect();
        assert!(
            matches!(&chunks[0], kage_acp::acp::ContentBlock::Image(blob)
                if blob.data == "iVBO" && blob.mime_type == "image/png"),
            "{chunks:?}"
        );
        assert!(
            matches!(&chunks[1], kage_acp::acp::ContentBlock::Text(text)
                if text.text.contains("no longer stored")),
            "{chunks:?}"
        );
    }

    #[test]
    fn a_tool_s_image_replays_with_its_call() {
        let timeline = vec![
            TimelineItem::Message(Arc::new(Message::new(
                Role::Assistant,
                vec![call("draw")],
                None,
            ))),
            TimelineItem::Message(Arc::new(Message::new(
                Role::ToolResult,
                vec![
                    Content::ToolResultBlock {
                        call_id: ToolCallId::new("draw"),
                        output: "drawn".to_owned(),
                        is_error: false,
                    },
                    Content::Image {
                        source: kage_core::MediaSource::Base64 {
                            data: "iVBO".to_owned(),
                        },
                        mime: "image/png".to_owned(),
                    },
                ],
                None,
            ))),
        ];
        let updates = replay_updates(&timeline, None);
        assert!(
            !updates
                .iter()
                .any(|u| matches!(u, SessionUpdate::AgentMessageChunk(_))),
            "the image is not the agent's reply: {updates:?}"
        );
        let done = updates
            .iter()
            .find_map(|u| match u {
                SessionUpdate::ToolCallUpdate(call) if call.status.is_some() => Some(call),
                _ => None,
            })
            .expect("the call ends");
        let content = done.content.as_deref().unwrap_or_default();
        assert!(
            content.iter().any(|c| matches!(c,
                kage_acp::acp::ToolCallContent::Content(chunk)
                    if matches!(&chunk.content, kage_acp::acp::ContentBlock::Image(blob)
                        if blob.data == "iVBO"))),
            "{content:?}"
        );
    }

    #[test]
    fn a_produced_audio_replays_as_an_audio_chunk() {
        let timeline = vec![TimelineItem::Message(Arc::new(Message::new(
            Role::Assistant,
            vec![Content::Audio {
                source: kage_core::MediaSource::Base64 {
                    data: "SUQz".to_owned(),
                },
                mime: "audio/mpeg".to_owned(),
            }],
            None,
        )))];
        let chunks: Vec<_> = replay_updates(&timeline, None)
            .into_iter()
            .filter_map(|update| match update {
                SessionUpdate::AgentMessageChunk(chunk) => Some(chunk.content),
                _ => None,
            })
            .collect();
        assert!(
            matches!(&chunks[0], kage_acp::acp::ContentBlock::Audio(blob)
                if blob.data == "SUQz" && blob.mime_type == "audio/mpeg"),
            "{chunks:?}"
        );
    }

    #[test]
    fn an_attached_audio_replays_as_the_users_audio_chunk() {
        let timeline = vec![TimelineItem::Message(Arc::new(Message::new(
            Role::User,
            vec![Content::Audio {
                source: kage_core::MediaSource::Base64 {
                    data: "SUQz".to_owned(),
                },
                mime: "audio/mpeg".to_owned(),
            }],
            None,
        )))];
        let chunks: Vec<_> = replay_updates(&timeline, None)
            .into_iter()
            .filter_map(|update| match update {
                SessionUpdate::UserMessageChunk(chunk) => Some(chunk.content),
                _ => None,
            })
            .collect();
        assert!(
            matches!(&chunks[..], [kage_acp::acp::ContentBlock::Audio(blob)]
                if blob.data == "SUQz" && blob.mime_type == "audio/mpeg"),
            "{chunks:?}"
        );
    }

    #[test]
    fn a_url_audio_replays_as_a_link() {
        let timeline = vec![TimelineItem::Message(Arc::new(Message::new(
            Role::Assistant,
            vec![Content::Audio {
                source: kage_core::MediaSource::Url {
                    url: "https://example.com/clip.mp3".to_owned(),
                },
                mime: "audio/mpeg".to_owned(),
            }],
            None,
        )))];
        let chunks: Vec<_> = replay_updates(&timeline, None)
            .into_iter()
            .filter_map(|update| match update {
                SessionUpdate::AgentMessageChunk(chunk) => Some(chunk.content),
                _ => None,
            })
            .collect();
        assert!(
            matches!(&chunks[0], kage_acp::acp::ContentBlock::Text(text)
                if text.text == "\n[audio](https://example.com/clip.mp3)\n"),
            "{chunks:?}"
        );
    }

    #[test]
    fn a_tool_s_audio_replays_with_its_call() {
        let timeline = vec![
            TimelineItem::Message(Arc::new(Message::new(
                Role::Assistant,
                vec![call("speak")],
                None,
            ))),
            TimelineItem::Message(Arc::new(Message::new(
                Role::ToolResult,
                vec![
                    Content::ToolResultBlock {
                        call_id: ToolCallId::new("speak"),
                        output: "spoken".to_owned(),
                        is_error: false,
                    },
                    Content::Audio {
                        source: kage_core::MediaSource::Base64 {
                            data: "SUQz".to_owned(),
                        },
                        mime: "audio/mpeg".to_owned(),
                    },
                ],
                None,
            ))),
        ];
        let updates = replay_updates(&timeline, None);
        assert!(
            !updates
                .iter()
                .any(|u| matches!(u, SessionUpdate::AgentMessageChunk(_))),
            "the clip is not the agent's reply: {updates:?}"
        );
        let done = updates
            .iter()
            .find_map(|u| match u {
                SessionUpdate::ToolCallUpdate(call) if call.status.is_some() => Some(call),
                _ => None,
            })
            .expect("the call ends");
        let content = done.content.as_deref().unwrap_or_default();
        assert!(
            content.iter().any(|c| matches!(c,
                kage_acp::acp::ToolCallContent::Content(chunk)
                    if matches!(&chunk.content, kage_acp::acp::ContentBlock::Audio(blob)
                        if blob.data == "SUQz" && blob.mime_type == "audio/mpeg"))),
            "{content:?}"
        );
    }

    fn card() -> TimelineItem {
        TimelineItem::Compaction(CompactionRecord {
            summarized: 2,
            kept: 2,
            before: None,
            after: None,
            summary: "summary".to_owned(),
        })
    }

    #[test]
    fn a_window_fills_its_budget_and_counts_the_prompts_it_left_out() {
        let mut timeline = Vec::new();
        for turn in 0..5 {
            timeline.push(text(Role::User, &format!("prompt {turn}")));
            timeline.push(text(Role::Assistant, "calling"));
            timeline.push(text(Role::ToolResult, "result"));
            timeline.push(text(Role::Assistant, "done"));
        }
        let (tail, left_out) = window(&timeline, 7);
        assert_eq!(tail.len(), 7, "the end of a long turn, then the last turn");
        assert!(matches!(&tail[0], TimelineItem::Message(m) if m.role == Role::Assistant));
        assert_eq!(
            left_out,
            Some(4),
            "the cut turn's prompt counts as left out"
        );
        let (tail, left_out) = window(&timeline, 6);
        assert_eq!(
            tail.len(),
            5,
            "a window never opens on a tool result, whose call is cut"
        );
        assert_eq!(left_out, Some(4));
        assert_eq!(window(&timeline, 0).1, None, "0 is no limit");
        assert_eq!(window(&timeline, 20).1, None, "a short timeline is whole");
        let (tail, left_out) = window(&timeline, 2);
        assert_eq!(tail.len(), 1);
        assert_eq!(left_out, Some(5));

        let updates = windowed_updates(&timeline, 6);
        assert!(matches!(
            &updates[0],
            SessionUpdate::Notice(NoticeUpdate { text, .. })
                if text == "4 earlier prompts and their replies are not shown"
        ));
        assert!(
            !windowed_updates(&timeline, 0)
                .iter()
                .any(|update| matches!(update, SessionUpdate::Notice(_))),
            "a whole replay says nothing"
        );
    }

    #[test]
    fn a_window_keeps_its_updates_within_the_client_block_budget() {
        let mut timeline = Vec::new();
        for turn in 0..400 {
            timeline.push(text(Role::User, &format!("prompt {turn}")));
            for _ in 0..8 {
                timeline.push(text(Role::Assistant, "reply"));
            }
        }
        let (tail, left_out) = window(&timeline, 1024);
        assert!(left_out.is_some(), "the budget cuts the window short");
        assert!(tail.len() < 1024, "the item limit is not the binding one");

        let updates = windowed_updates(&timeline, 1024);
        assert!(
            updates.len() <= OPENING_WINDOW_BLOCKS + 2,
            "a window must leave room for live output in the client buffer"
        );
        let Some(SessionUpdate::SessionInfoUpdate(info)) = updates.last() else {
            panic!("a windowed replay names its cursor");
        };
        assert_eq!(
            info.history_cursor,
            Some(u64::try_from(timeline.len() - tail.len()).unwrap())
        );
        assert_eq!(
            info.history_end,
            Some(u64::try_from(timeline.len()).unwrap())
        );
    }

    #[test]
    fn a_window_inside_the_last_run_still_ends_it() {
        let timeline = vec![
            text(Role::User, "go"),
            text(Role::Assistant, "calling"),
            text(Role::ToolResult, "result"),
            text(Role::Assistant, "done"),
        ];
        let ends = |updates: &[SessionUpdate]| {
            updates
                .iter()
                .filter(|update| {
                    matches!(update, SessionUpdate::Turn(turn) if turn.phase == TurnPhase::End)
                })
                .count()
        };
        assert_eq!(ends(&replay_updates(&timeline, None)), 1);
        let windowed = windowed_updates(&timeline, 2);
        assert_eq!(ends(&windowed), 1, "the cut run still ends");
        assert!(matches!(
            &windowed[0],
            SessionUpdate::Notice(NoticeUpdate { text, .. })
                if text == "1 earlier prompt and its replies are not shown"
        ));
    }

    fn text(role: Role, text: &str) -> TimelineItem {
        TimelineItem::Message(Arc::new(Message::new(
            role,
            vec![Content::Text {
                text: text.to_owned(),
            }],
            None,
        )))
    }

    /// A compaction that ran between the turns of one run must not
    /// split it: the card leaves the run open, and the run's final
    /// reply closes it once, after the card.
    #[test]
    fn a_mid_run_card_keeps_its_run_whole() {
        let timeline = vec![
            text(Role::User, "go"),
            TimelineItem::Message(Arc::new(Message::new(
                Role::Assistant,
                vec![call("c1")],
                None,
            ))),
            TimelineItem::Message(Arc::new(Message::new(
                Role::ToolResult,
                vec![Content::ToolResultBlock {
                    call_id: ToolCallId::new("c1"),
                    output: "ok".to_owned(),
                    is_error: false,
                }],
                None,
            ))),
            card(),
            text(Role::Assistant, "done"),
        ];
        let updates = replay_updates(&timeline, None);
        let ends = updates
            .iter()
            .filter(|update| matches!(update, SessionUpdate::Turn(t) if t.phase == TurnPhase::End))
            .count();
        assert_eq!(ends, 1, "one run, one end: {updates:?}");
        let card_at = updates
            .iter()
            .position(|update| matches!(update, SessionUpdate::Compaction(_)))
            .unwrap();
        let end_at = updates
            .iter()
            .position(
                |update| matches!(update, SessionUpdate::Turn(t) if t.phase == TurnPhase::End),
            )
            .unwrap();
        assert!(card_at < end_at, "the run ends after the card");
    }

    /// A card that follows a completed run still closes that run
    /// before itself, as it always did.
    #[test]
    fn a_card_after_a_finished_run_closes_it_first() {
        let timeline = vec![
            text(Role::User, "go"),
            text(Role::Assistant, "done"),
            card(),
            text(Role::User, "next"),
        ];
        let updates = replay_updates(&timeline, None);
        let card_at = updates
            .iter()
            .position(|update| matches!(update, SessionUpdate::Compaction(_)))
            .unwrap();
        let end_at = updates
            .iter()
            .position(
                |update| matches!(update, SessionUpdate::Turn(t) if t.phase == TurnPhase::End),
            )
            .unwrap();
        assert!(end_at < card_at, "the finished run closes before the card");
    }
}
