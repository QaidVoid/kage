//! Session file operations: fork, clone, export, and the engine commands
//! that branch, copy, or drop a session.

use std::collections::BTreeSet;
use std::fs::OpenOptions;
use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::Ordering;

use chrono::Utc;
use kage_core::protocol::{HostEvent, NoticeLevel, PastPrompt};
use kage_core::sync::lock;
use kage_core::{Content, Message, Role, SessionId};
use kage_plugin::LogLevel;
use kage_plugin::events::SessionOpDecision;
use kage_session::{BranchEntry, EntryId, SessionEntry, SessionTree, SessionWriter};

/// How many veto passes one switch or fork may run before the engine
/// refuses: one over the original target, and a bounded number of
/// fresh passes over patched targets.
const VETO_PASSES: usize = 4;

/// The notice a veto refusal carries: the action, the deciding
/// package when one is known, and the reason it gave.
fn refusal(what: &str, reason: &str, owner: Option<&str>) -> String {
    match owner {
        Some(owner) => format!("{owner} stopped the {what}: {reason}"),
        None => format!("The {what} was stopped: {reason}"),
    }
}

/// Why a session whose file misses messages cannot be `done`.
pub(crate) fn unsaved_refusal(done: &str) -> String {
    format!("This session cannot be {done}, because its file misses what kage could not save.")
}

/// Read the JSONL session at `path` and return the id of its active
/// head, the entry a fork with no cut point copies through, or `None`
/// if the file holds only a header.
fn find_last_entry(path: &std::path::Path) -> Result<Option<EntryId>, kage_session::SessionError> {
    let tree = SessionTree::read(path)?;
    Ok((tree.head() != tree.root()).then_some(tree.head()))
}

/// One user prompt of the conversation that an undo or a rewind can
/// drop.
struct PromptEntry {
    /// The prompt's own message entry.
    at: EntryId,
    /// The entry the conversation continues from to drop the prompt
    /// and everything after it: the prompt's parent.
    cut: EntryId,
    /// The prompt's content.
    content: Vec<Content>,
}

/// Every prompt the user typed in the conversation of `tree`, oldest
/// first: the ancestry of its head, so the turns an earlier undo or
/// rewind dropped are left out. The user messages the engine adds,
/// such as shell runs and mode notes, are not prompts: they belong to
/// the turn before them.
fn conversation_prompts(tree: &SessionTree) -> Vec<PromptEntry> {
    let mut found = Vec::new();
    let mut cursor = tree.head();
    while let Some(parent) = tree.parent(cursor) {
        if let Some(kage_session::SessionEntry::Message(m)) = tree.entry(cursor)
            && crate::title::typed_prompt(&m.message)
        {
            found.push(PromptEntry {
                at: cursor,
                cut: parent,
                content: m.message.content.clone(),
            });
        }
        cursor = parent;
    }
    found.reverse();
    found
}

/// Every prompt of the conversation recorded at `path`, oldest first,
/// with the ids of its message and of the messages the engine added until
/// the next prompt. One of those began each turn of the prompt.
pub(crate) fn prompt_messages(path: &Path) -> Result<Vec<(String, BTreeSet<String>)>, String> {
    let tree = SessionTree::read(path).map_err(|error| error.to_string())?;
    let mut prompts: Vec<(String, BTreeSet<String>)> = Vec::new();
    for entry in tree.ancestry(tree.head()) {
        let kage_session::SessionEntry::Message(entry) = entry else {
            continue;
        };
        if entry.message.role != Role::User {
            continue;
        }
        if crate::title::typed_prompt(&entry.message) {
            prompts.push((entry.id.to_string(), BTreeSet::new()));
        }
        if let Some((_, messages)) = prompts.last_mut() {
            messages.insert(entry.message.id.to_string());
        }
    }
    Ok(prompts)
}

/// Copy `src` up through entry `at` (an id prefix, or the latest entry)
/// into a new session file next to it. Returns the new path and id.
pub(super) fn fork_session(src: &Path, at: Option<&str>) -> Result<(PathBuf, SessionId), String> {
    if !src.exists() {
        return Err("the session has no committed entries yet".to_owned());
    }
    let entry: EntryId = match at {
        Some(prefix) => {
            kage_session::resolve_entry_prefix(src, prefix).map_err(|e| e.to_string())?
        }
        None => find_last_entry(src)
            .map_err(|e| e.to_string())?
            .ok_or("the session has no entries to fork at")?,
    };
    let id = SessionId::new();
    let dst = kage_session::layout::project_of(src).join(format!("{id}.jsonl"));
    kage_session::fork(src, &dst, id, entry).map_err(|e| e.to_string())?;
    Ok((dst, id))
}

/// Write `src` as a Markdown transcript to `dest`, or to
/// `<short-id>.md` in the working directory. Returns the written path.
///
/// The destination is created exclusively, so an existing file, a
/// recording, a symlink or a FIFO is refused without being opened or
/// overwritten. A failed write removes the partial file.
pub(super) fn export_session(src: &Path, dest: Option<PathBuf>) -> Result<PathBuf, String> {
    if !src.exists() {
        return Err("the session has no committed entries yet".to_owned());
    }
    let replay = kage_session::replay(src).map_err(|e| e.to_string())?;
    let out = dest.unwrap_or_else(|| {
        std::env::current_dir()
            .unwrap_or_else(|_| PathBuf::from("."))
            .join(format!("{}.md", short_id(replay.header.session)))
    });
    let markdown = render_session_markdown(&replay);
    let mut file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&out)
        .map_err(|e| format!("write {}: {e}", out.display()))?;
    let written = file.write_all(markdown.as_bytes());
    let written = written.and_then(|()| file.flush());
    drop(file);
    if let Err(err) = written {
        let _ = std::fs::remove_file(&out);
        return Err(format!("write {}: {err}", out.display()));
    }
    Ok(out)
}

/// First eight characters of a session id, for notices.
pub(super) fn short_id(id: SessionId) -> String {
    id.to_string().chars().take(8).collect()
}

/// The markdown section for one compaction card: the counts, then the
/// summary body without its machine framing.
fn write_compaction_markdown(md: &mut String, record: &kage_core::protocol::CompactionRecord) {
    use std::fmt::Write as _;
    let _ = writeln!(md, "## Compacted history");
    let _ = writeln!(md);
    let _ = writeln!(
        md,
        "{}/{} turns summarized, summary follows.",
        record.summarized,
        record.summarized + record.kept,
    );
    let _ = writeln!(md);
    let body = record
        .summary
        .strip_prefix(kage_core::message::COMPACTION_SUMMARY_PREFIX)
        .unwrap_or(&record.summary);
    let body = body
        .strip_suffix(kage_core::message::COMPACTION_SUMMARY_SUFFIX)
        .unwrap_or(body);
    let _ = writeln!(md, "{}", body.trim());
    let _ = writeln!(md);
}

/// Render a replayed session as a Markdown transcript. Plain text and
/// fenced code only, no HTML, so the file stays greppable and
/// ASCII-clean.
pub(crate) fn render_session_markdown(replay: &kage_session::ReplayResult) -> String {
    use std::fmt::Write as _;
    let short: String = replay.header.session.to_string().chars().take(8).collect();
    let mut md = String::new();
    let _ = writeln!(md, "# kage session {short}");
    let _ = writeln!(md);
    let _ = writeln!(md, "- model: `{}`", replay.model);
    let _ = writeln!(md, "- created: {}", replay.header.ts.to_rfc3339());
    let _ = writeln!(md, "- cwd: `{}`", replay.header.cwd.display());
    let _ = writeln!(md);
    for item in &replay.timeline {
        let msg = match item {
            kage_core::protocol::TimelineItem::Compaction(record) => {
                write_compaction_markdown(&mut md, record);
                continue;
            }
            kage_core::protocol::TimelineItem::Message(message) => message,
            kage_core::protocol::TimelineItem::TurnField { .. }
            | kage_core::protocol::TimelineItem::RunStopped(_) => continue,
        };
        let role = match msg.role {
            Role::User => "User",
            Role::Assistant => "Assistant",
            Role::ToolResult => "Tool",
            Role::System => "System",
        };
        let _ = writeln!(md, "## {role}");
        let _ = writeln!(md);
        for block in &msg.content {
            match block {
                Content::Text { text } => {
                    let _ = writeln!(md, "{text}");
                    let _ = writeln!(md);
                }
                Content::Thinking { text, .. } => {
                    let _ = writeln!(md, "**thinking**");
                    let _ = writeln!(md);
                    for line in text.lines() {
                        let _ = writeln!(md, "> {line}");
                    }
                    let _ = writeln!(md);
                }
                Content::ToolCall { name, input, .. } => {
                    let pretty =
                        serde_json::to_string_pretty(input).unwrap_or_else(|_| input.to_string());
                    let fence = fence_for(&pretty);
                    let _ = writeln!(md, "**tool call: `{name}`**");
                    let _ = writeln!(md);
                    let _ = writeln!(md, "{fence}json");
                    let _ = writeln!(md, "{pretty}");
                    let _ = writeln!(md, "{fence}");
                    let _ = writeln!(md);
                }
                Content::ToolResultBlock {
                    output, is_error, ..
                } => {
                    let label = if *is_error {
                        "tool result (error)"
                    } else {
                        "tool result"
                    };
                    let fence = fence_for(output);
                    let _ = writeln!(md, "**{label}**");
                    let _ = writeln!(md);
                    let _ = writeln!(md, "{fence}");
                    let _ = writeln!(md, "{output}");
                    let _ = writeln!(md, "{fence}");
                    let _ = writeln!(md);
                }
                Content::Image { mime, .. } => {
                    let _ = writeln!(md, "_[image omitted: {mime}]_");
                    let _ = writeln!(md);
                }
                Content::Audio { mime, .. } => {
                    let _ = writeln!(md, "_[audio omitted: {mime}]_");
                    let _ = writeln!(md);
                }
                Content::Custom { kind, data } => {
                    let pretty =
                        serde_json::to_string_pretty(data).unwrap_or_else(|_| data.to_string());
                    let fence = fence_for(&pretty);
                    let _ = writeln!(md, "_[custom block: {kind}]_");
                    let _ = writeln!(md);
                    let _ = writeln!(md, "{fence}json");
                    let _ = writeln!(md, "{pretty}");
                    let _ = writeln!(md, "{fence}");
                    let _ = writeln!(md);
                }
            }
        }
    }
    md
}

/// A fenced code block fence for `body`: one backtick longer than the
/// longest backtick run inside it, minimum three, per the `CommonMark`
/// fence rule, so the wrapper can never close on the body's own
/// fences.
fn fence_for(body: &str) -> String {
    let mut longest = 2;
    let mut run = 0;
    for ch in body.chars() {
        if ch == '`' {
            run += 1;
            longest = longest.max(run);
        } else {
            run = 0;
        }
    }
    "`".repeat(longest + 1)
}

/// What a user reads when `what` has to wait for a run. The host knows a
/// refused close by it.
pub(crate) fn busy(what: &str) -> String {
    format!("Cannot {what} during a run. Wait for it to finish or cancel it.")
}

impl super::Dispatcher {
    /// `true` when `id` has no run or shell command in flight; otherwise
    /// tells the user.
    pub(super) fn ensure_idle(&self, id: SessionId, what: &str) -> bool {
        if self
            .sessions
            .get(&id)
            .is_some_and(|s| s.idle.is_some() && s.shells.is_empty())
        {
            return true;
        }
        super::notice(&self.bus, id, NoticeLevel::Warning, busy(what));
        false
    }

    /// Drop the idle session `id` and its idle agent descendants, and
    /// stop its running background agents. Waiting descendants end
    /// before the session, so their cancelled reports still address it
    /// and are recorded before it goes. A session with a run or shell
    /// in flight is kept and warned instead. Closing the active session
    /// leaves the engine without one, so a later command without a
    /// session id is refused.
    pub(super) fn close(&mut self, id: SessionId) {
        if !self.ensure_idle(id, "close") {
            return;
        }
        // Background agents may still run under an idle session; they
        // have nobody to report to once it is gone.
        for (agent, session) in &self.sessions {
            if session.idle.is_none() && self.descends_from(*agent, id) {
                session.cancel.cancel();
            }
        }
        let mut dropped: Vec<SessionId> = self
            .sessions
            .keys()
            .copied()
            .filter(|agent| self.descends_from(*agent, id))
            .filter(|agent| {
                self.sessions
                    .get(agent)
                    .is_some_and(|s| s.idle.is_some() && s.shells.is_empty())
            })
            .collect();
        let depth = |agent: &SessionId| {
            let mut depth = 0;
            let mut current = self.parent_of(*agent);
            while let Some(parent) = current {
                depth += 1;
                current = self.parent_of(parent);
            }
            depth
        };
        dropped.sort_by_key(|agent| std::cmp::Reverse(depth(agent)));
        dropped.push(id);
        for dropped in &dropped {
            // A queued child still owes its call a result, so it ends
            // through the waiting path, which publishes its cancelled
            // `RunEnded` and delivers the cancelled report.
            if self.waiting.contains(dropped) {
                self.end_waiting(*dropped);
            }
            self.record_inbox(*dropped);
            let instance = self
                .sessions
                .get(dropped)
                .and_then(|session| session.instance);
            self.sessions.remove(dropped);
            self.swarm_requeues.remove(dropped);
            self.bus.forget(*dropped);
            self.report_closed(*dropped, instance);
        }
        if self.active == Some(id) {
            self.active = None;
        }
    }

    /// Append the agent reports waiting in `id`'s inbox to its session
    /// record, so closing the session does not lose them.
    fn record_inbox(&mut self, id: SessionId) {
        let Some(session) = self.sessions.get_mut(&id) else {
            return;
        };
        let entries: Vec<String> = kage_core::sync::lock(&session.inbox).drain(..).collect();
        let Some(idle) = session.idle.as_mut() else {
            return;
        };
        if entries.is_empty() {
            return;
        }
        let message = Message::new(
            Role::User,
            vec![Content::Text {
                text: entries.join("\n\n"),
            }],
            None,
        );
        super::append_history(
            &self.bus,
            id,
            &mut idle.cx,
            idle.recorder.as_mut(),
            [message],
        );
    }

    /// `true` when `id` is an agent session, which cannot be replaced or
    /// copied; tells the user.
    pub(super) fn refuse_for_agent(&self, id: SessionId, what: &str) -> bool {
        if self.sessions.get(&id).is_none_or(|s| s.link.is_none()) {
            return false;
        }
        super::notice(
            &self.bus,
            id,
            NoticeLevel::Warning,
            format!("Cannot {what} in the session of an agent."),
        );
        true
    }

    /// `true` when `id` and its agents are all idle; otherwise tells the
    /// user.
    fn ensure_tree_idle(&self, id: SessionId, what: &str) -> bool {
        if !self.ensure_idle(id, what) {
            return false;
        }
        let busy = self.sessions.iter().any(|(agent, s)| {
            (s.idle.is_none() || self.waiting.contains(agent)) && self.descends_from(*agent, id)
        });
        if busy {
            super::notice(
                &self.bus,
                id,
                NoticeLevel::Warning,
                format!("Cannot {what} while agents run. Stop them or wait for them."),
            );
        }
        !busy
    }

    pub(super) fn new_session(&mut self, id: SessionId) {
        if self.refuse_for_agent(id, "start a new session")
            || !self.ensure_tree_idle(id, "start a new session")
        {
            return;
        }
        let session = &self.sessions[&id];
        let Some(idle) = session.idle.as_ref() else {
            return;
        };
        // The new session goes under the sessions directory of the one it
        // replaces, in the project of its working directory.
        let root = match idle.recorder.as_ref() {
            Some(recorder) => Ok(kage_session::layout::root_of(recorder.path())),
            None => crate::paths::sessions_dir(),
        };
        let planned = root.map(|root| {
            crate::plan_session_in(
                &root,
                &session.workdir,
                &session.state.model,
                &idle.cx.system_prompt,
            )
        });
        let (path, mut header) = match planned {
            Ok(planned) => planned,
            Err(err) => {
                self.error(id, format!("Could not start a new session: {err}"));
                return;
            }
        };
        header.cwd.clone_from(&session.workdir);
        session.gate.resume_plan(None);
        let new_id = header.session;
        let mut cx = super::clone_shallow(&idle.cx);
        cx.budget = kage_loop::TokenBudget::default();
        let recorder = super::Recorder::planned(path, header, session.plugins.clone());
        self.reseat(
            id,
            new_id,
            cx,
            recorder,
            None,
            None,
            Vec::new(),
            Vec::new(),
            format!("New session: {}", short_id(new_id)),
        );
    }

    /// The session to open is the one already open: say so and refuse.
    fn already_open(&mut self, id: SessionId) -> String {
        self.info(id, "That session is already open.".to_owned());
        "That session is already open.".to_owned()
    }

    /// Open the recorded session `path` in place of session `id`,
    /// through the `session_before_switch` veto. Publishes its own
    /// notice for refusals up to the open attempt and returns the
    /// reason, so a caller without a session of its own (a plugin's
    /// switch) can repeat it; the late idle re-check at the replay
    /// boundary returns without a notice. `Ok(())` means the session
    /// moved.
    pub(super) fn load_session(&mut self, id: SessionId, path: &Path) -> Result<(), String> {
        if self.refuse_for_agent(id, "resume") {
            return Err("Cannot resume in the session of an agent.".to_owned());
        }
        if !self.ensure_tree_idle(id, "resume") {
            let idle = self
                .sessions
                .get(&id)
                .is_some_and(|s| s.idle.is_some() && s.shells.is_empty());
            return Err(if idle {
                "Cannot resume while agents run. Stop them or wait for them.".to_owned()
            } else {
                "Cannot resume during a run. Wait for it to finish or cancel it.".to_owned()
            });
        }
        if self.sessions[&id].path.as_deref() == Some(path) {
            return Err(self.already_open(id));
        }
        // Only an explicit switch reaches here: the startup open and a
        // client's first load open the session through the spec launch,
        // never through this command, so a plugin cannot veto the open
        // a session starts with. The already-open no-op above stays
        // ahead of the veto: there is nothing to guard.
        let text = path.to_string_lossy();
        let path = match self.vetted_target(
            id,
            "session switch",
            "session_before_switch",
            text.clone().into_owned(),
            |target| Ok(target.to_owned()),
        ) {
            Ok(target) if target == text => path.to_path_buf(),
            Ok(target) => PathBuf::from(target),
            Err(text) => {
                self.error(id, text.clone());
                return Err(text);
            }
        };
        // A patch may have landed on the session that is already open.
        if self.sessions[&id].path.as_deref() == Some(path.as_path()) {
            return Err(self.already_open(id));
        }
        let (writer, mut replay) = match SessionWriter::open_native_replay(&path) {
            Ok(Some(opened)) => opened,
            Ok(None) => {
                let reason =
                    "This is a session of another agent, so kage's own agent cannot resume it."
                        .to_owned();
                self.error(id, reason.clone());
                return Err(reason);
            }
            Err(kage_session::SessionError::Locked { .. }) => {
                let reason = format!(
                    "Session {} is open in another kage process. Quit kage there and resume it \
                     again. When a `kage serve` hosts it, `kage resume` can attach to it.",
                    path.display()
                );
                self.error(id, reason.clone());
                return Err(reason);
            }
            Err(err) => {
                let reason = format!("Could not resume {}: {err}", path.display());
                self.error(id, reason.clone());
                return Err(reason);
            }
        };
        let initial_usage = super::usage_from_replay(&replay, &self.registry);
        let session = self.sessions.get_mut(&id).expect("session checked");
        let Some(idle) = session.idle.as_ref() else {
            return Err("The session is busy, so it cannot be resumed now.".to_owned());
        };
        let mut cx = super::clone_shallow(&idle.cx);
        let mut fallback = None;
        if self.registry.resolve(&replay.model).is_ok() {
            session.state.model.clone_from(&replay.model);
        } else {
            fallback = Some(format!(
                "The model of this session, {}, is not available. Using {} instead.",
                replay.model, session.state.model
            ));
        }
        let plan = super::restore_replay(&mut cx, &mut replay);
        session.swarm_mode = replay.swarm_mode.unwrap_or(false);
        session.gate.resume_plan(plan);
        let new_id = replay.header.session;
        let message = format!(
            "Resumed session {} on {}",
            short_id(new_id),
            session.state.model
        );
        let recorder = super::Recorder::new(writer, session.plugins.clone());
        self.reseat(
            id,
            new_id,
            cx,
            recorder,
            Some(initial_usage),
            replay.title,
            replay.timeline,
            replay.compacted_agents,
            message,
        );
        if let Some(note) = fallback {
            self.info(new_id, note);
        }
        Ok(())
    }

    /// The file of session `id` for an action that reads the conversation
    /// from it. Without a file that holds all of it, this tells the user
    /// that the session cannot be `done`.
    pub(super) fn recorded(&self, id: SessionId, done: &str) -> Option<PathBuf> {
        let recorded = self.recorded_file(id, done);
        recorded.map_err(|text| self.error(id, text)).ok()
    }

    /// [`Self::recorded`] with the refusal as an error.
    pub(super) fn recorded_file(&self, id: SessionId, done: &str) -> Result<PathBuf, String> {
        let session = &self.sessions[&id];
        let Some(path) = session.path.clone() else {
            return Err(format!(
                "This session is not recorded, so it cannot be {done}."
            ));
        };
        if session.unsaved.load(Ordering::Relaxed) {
            return Err(unsaved_refusal(done));
        }
        Ok(path)
    }

    pub(super) fn clone_session(&mut self, id: SessionId) {
        if self.refuse_for_agent(id, "clone") || !self.ensure_tree_idle(id, "clone") {
            return;
        }
        let Some(src) = self.recorded(id, "cloned") else {
            return;
        };
        let (dst, new_id) = match fork_session(&src, None) {
            Ok(forked) => forked,
            Err(err) => {
                self.error(id, format!("Could not clone the session: {err}"));
                return;
            }
        };
        let writer = match SessionWriter::open(&dst) {
            Ok(writer) => writer,
            Err(err) => {
                self.error(id, format!("Could not clone the session: {err}"));
                return;
            }
        };
        let stored = match kage_session::replay(&dst) {
            Ok(stored) => stored,
            Err(err) => {
                self.error(id, format!("Could not clone the session: {err}"));
                return;
            }
        };
        let session = &self.sessions[&id];
        let Some(idle) = session.idle.as_ref() else {
            return;
        };
        // The copy names its own agents by fresh ids, which the model
        // reads from here on.
        let mut cx = idle.cx.clone();
        cx.history = stored.history;
        let initial_usage = session.usage;
        let recorder = super::Recorder::new(writer, session.plugins.clone());
        self.reseat(
            id,
            new_id,
            cx,
            recorder,
            Some(initial_usage),
            stored.title,
            stored.timeline,
            stored.compacted_agents,
            format!("Cloned into session {}", short_id(new_id)),
        );
    }

    pub(super) fn fork(&mut self, id: SessionId, at: Option<&str>, switch: bool) {
        if self.refuse_for_agent(id, "fork") {
            return;
        }
        let Some(src) = self.recorded(id, "forked") else {
            return;
        };
        let at = match self.vetted_fork_point(id, &src, at) {
            Ok(point) => point,
            Err(text) => {
                self.error(id, text);
                return;
            }
        };
        match fork_session(&src, at.as_deref()) {
            Ok((dst, new_id)) if switch => {
                if self.load_session(id, &dst).is_err() {
                    self.info(id, format!("Forked into session {}", short_id(new_id)));
                }
            }
            Ok((_, new_id)) => self.info(id, format!("Forked into session {}", short_id(new_id))),
            Err(err) => self.error(id, format!("Could not fork: {err}")),
        }
    }

    /// Consult the fork veto over the fork point and return the entry
    /// id to fork at, or `None` to fork at the head as before. The
    /// first pass sees the point `at` names, resolved so a handler
    /// reads a concrete entry id; a patch is resolved the same way and
    /// the veto runs again on it as a fresh pass. A point that does not
    /// resolve, or a veto bound that keeps patching, refuses with the
    /// deciding package named. A file whose initial point does not
    /// resolve skips the veto, so the unchanged fork error surfaces.
    pub(super) fn vetted_fork_point(
        &self,
        id: SessionId,
        src: &Path,
        at: Option<&str>,
    ) -> Result<Option<String>, String> {
        let initial = match at {
            Some(prefix) => kage_session::resolve_entry_prefix(src, prefix).ok(),
            None => find_last_entry(src).ok().flatten(),
        };
        let Some(initial) = initial else {
            return Ok(at.map(str::to_owned));
        };
        self.vetted_target(
            id,
            "fork",
            "session_before_fork",
            initial.to_string(),
            |target| {
                kage_session::resolve_entry_prefix(src, target)
                    .map(|entry| entry.to_string())
                    .map_err(|_| format!("no entry matches `{target}`"))
            },
        )
        .map(Some)
    }

    /// Consult the `session_before_switch` or `session_before_fork`
    /// veto over `target` until a pass proceeds, cancels or exhausts
    /// the pass bound. A patched target is resolved through `resolve`
    /// and the veto runs again on it as a fresh pass, at most
    /// [`VETO_PASSES`] passes. `Ok(target)` proceeds with the final
    /// target; `Err(text)` refuses with it, naming the package that
    /// decided. With no plugin host the target passes through. A
    /// dispatch that fails is logged and read as a pass through, like
    /// a handler that raises.
    fn vetted_target(
        &self,
        id: SessionId,
        what: &str,
        event: &str,
        target: String,
        resolve: impl Fn(&str) -> Result<String, String>,
    ) -> Result<String, String> {
        let Some(rt) = self
            .sessions
            .get(&id)
            .and_then(|session| session.plugins.clone())
        else {
            return Ok(target);
        };
        let mut current = target;
        let mut last_patcher = None;
        for _ in 0..VETO_PASSES {
            let decision = match rt.dispatch_session_op(event, &current) {
                Ok(decision) => decision,
                Err(err) => {
                    lock(&rt.sink()).log(LogLevel::Error, &format!("{event} dispatch: {err}"));
                    return Ok(current);
                }
            };
            match decision {
                SessionOpDecision::Proceed => return Ok(current),
                SessionOpDecision::Cancel { reason, owner } => {
                    return Err(refusal(what, &reason, owner.as_deref()));
                }
                SessionOpDecision::Patch {
                    target: next,
                    owner,
                } => {
                    current = resolve(&next).map_err(|cause| {
                        refusal(
                            what,
                            &format!("the patched target `{next}` does not resolve: {cause}"),
                            owner.as_deref(),
                        )
                    })?;
                    last_patcher = owner;
                }
            }
        }
        Err(refusal(
            what,
            &format!("the veto kept patching across {VETO_PASSES} passes"),
            last_patcher.as_deref(),
        ))
    }

    /// Drop the last user prompt and everything after it, the
    /// [`Self::rewind`] of the newest prompt.
    pub(super) fn undo(&mut self, id: SessionId) {
        if self.refuse_for_agent(id, "undo") || !self.ensure_tree_idle(id, "undo") {
            return;
        }
        let Some(src) = self.recorded(id, "undone") else {
            return;
        };
        let tree = match SessionTree::read(&src) {
            Ok(tree) => tree,
            Err(err) => {
                self.error(id, format!("Could not undo: {err}"));
                return;
            }
        };
        match conversation_prompts(&tree).pop() {
            Some(prompt) => {
                self.rewind_to(id, "undo", tree, prompt.cut, prompt.content);
            }
            None => {
                self.error(id, "There is nothing to undo.".to_owned());
            }
        }
    }

    /// Drop the user prompt with entry id `at`, or an id prefix, and
    /// everything after it. Only a prompt of the conversation is a
    /// target.
    pub(super) fn rewind(&mut self, id: SessionId, at: &str) {
        if self.refuse_for_agent(id, "rewind") || !self.ensure_tree_idle(id, "rewind") {
            return;
        }
        let Some(src) = self.recorded(id, "rewound") else {
            return;
        };
        let tree = match SessionTree::read(&src) {
            Ok(tree) => tree,
            Err(err) => {
                self.error(id, format!("Could not rewind: {err}"));
                return;
            }
        };
        let mut matches: Vec<PromptEntry> = conversation_prompts(&tree)
            .into_iter()
            .filter(|prompt| prompt.at.to_string().starts_with(at))
            .collect();
        let prompt = match matches.len() {
            1 => matches.remove(0),
            0 => {
                self.error(id, format!("No prompt of yours matches `{at}`."));
                return;
            }
            _ => {
                self.error(id, format!("`{at}` matches more than one prompt."));
                return;
            }
        };
        self.rewind_to(id, "rewind", tree, prompt.cut, prompt.content);
    }

    /// Shared tail of [`Self::undo`] and [`Self::rewind`]: append a
    /// branch marker that continues the session from `at`, reload the
    /// session in place from `tree`, the file as read before the marker
    /// with the marker applied, and hand the dropped `prompt` back to
    /// the client for the editor. The session keeps its id and its
    /// file. The dropped entries stay in the file behind the marker,
    /// but neither the conversation, its cost nor a prompt list counts
    /// them again.
    #[expect(
        clippy::too_many_lines,
        reason = "one linear reload: marker append, replay, then the same state reseat applies"
    )]
    fn rewind_to(
        &mut self,
        id: SessionId,
        what: &str,
        mut tree: SessionTree,
        at: EntryId,
        prompt: Vec<Content>,
    ) {
        let Some(path) = self.sessions[&id].path.clone() else {
            self.error(
                id,
                format!("Cannot {what}, because this session is not recorded."),
            );
            return;
        };
        // A torn last line means an earlier append failed: a marker
        // written after it would be glued onto it.
        if tree.truncated() {
            self.error(
                id,
                format!("Cannot {what}, because the last line of the session file is damaged."),
            );
            return;
        }
        let (state, usage, title, timeline, compacted_agents, fallback) = {
            let Some(session) = self.sessions.get_mut(&id) else {
                return;
            };
            let Some(mut idle) = session.idle.take() else {
                return;
            };
            let marker = SessionEntry::Branch(BranchEntry {
                id: EntryId::new(),
                ts: Utc::now(),
                at,
            });
            let appended = match idle.recorder.as_mut() {
                Some(recorder) => {
                    let written = recorder.append(&marker);
                    let failed = written.as_ref().err().map(ToString::to_string);
                    super::report_write(&self.bus, id, written);
                    failed.map_or(Ok(()), Err)
                }
                None => Err("the session is not recorded".to_owned()),
            };
            if let Err(err) = appended {
                session.idle = Some(idle);
                self.error(id, format!("Could not {what}: {err}"));
                return;
            }
            // The session is idle and this engine its only writer, so the
            // tree read before the marker is the file, marker aside.
            let mut replay = match tree
                .branch_to(&path, at)
                .and_then(|()| kage_session::replay_tree(&path, tree))
            {
                Ok(replay) => replay,
                Err(err) => {
                    session.idle = Some(idle);
                    self.error(id, format!("Could not {what}: {err}"));
                    return;
                }
            };
            let initial_usage = super::usage_from_replay(&replay, &self.registry);
            let mut fallback = None;
            if self.registry.resolve(&replay.model).is_ok() {
                session.state.model.clone_from(&replay.model);
            } else {
                fallback = Some(format!(
                    "The model of this session, {}, is not available. Using {} instead.",
                    replay.model, session.state.model
                ));
            }
            let mut cx = super::clone_shallow(&idle.cx);
            let plan = super::restore_replay(&mut cx, &mut replay);
            session.swarm_mode = replay.swarm_mode.unwrap_or(false);
            session.packages = super::session_effects::PackageState::default();
            session.gate.resume_plan(plan);
            super::fit_context(
                &mut cx,
                &self.registry,
                &session.state.model,
                session.output_cap,
            );
            session.usage = initial_usage;
            session.usage.context_window = cx.context_window;
            session.state.thinking = cx.thinking_level;
            super::fit_to_model(&mut session.state, &self.registry);
            session.thinking_changed = false;
            session.model_changed = false;
            session.title_pending = session.title.is_some() && replay.title.is_none();
            session.pending_history.clear();
            session.queued.clear();
            kage_core::sync::lock(&session.inbox).clear();
            session.idle = Some(super::Idle {
                cx,
                recorder: idle.recorder,
            });
            session.sync_state();
            let state = session.state.clone();
            let usage = session.usage;
            let title = replay.title;
            let timeline = replay.timeline;
            let compacted_agents = replay.compacted_agents;
            (state, usage, title, timeline, compacted_agents, fallback)
        };
        // The agents of this session forked from a history the rewind
        // rewrote.
        let agents: Vec<SessionId> = self
            .sessions
            .keys()
            .copied()
            .filter(|agent| self.descends_from(*agent, id))
            .collect();
        for agent in agents {
            let instance = self
                .sessions
                .get(&agent)
                .and_then(|session| session.instance);
            self.sessions.remove(&agent);
            self.swarm_requeues.remove(&agent);
            self.bus.forget(agent);
            self.report_closed(agent, instance);
        }
        let servers = self.sessions[&id]
            .mcp
            .as_ref()
            .map(kage_mcp::McpManager::catalog)
            .unwrap_or_default();
        self.bus.publish(
            id,
            HostEvent::SessionChanged {
                path,
                title,
                timeline,
                compacted_agents,
            },
        );
        self.bus.publish(id, HostEvent::StateChanged { state });
        self.bus.publish(id, HostEvent::UsageUpdated { usage });
        self.bus.publish(id, HostEvent::McpServers { servers });
        if let Some(note) = fallback {
            self.info(id, note);
        }
        self.bus.publish(
            id,
            HostEvent::Undone {
                prompt: Some(prompt),
            },
        );
    }

    /// Answer [`CommandKind::ListPrompts`] with every user prompt of
    /// the conversation, oldest first.
    pub(super) fn list_prompts(&mut self, id: SessionId) {
        if self.refuse_for_agent(id, "rewind") {
            return;
        }
        let Some(src) = self.recorded(id, "rewound") else {
            return;
        };
        match SessionTree::read(&src) {
            Ok(tree) => {
                let prompts = conversation_prompts(&tree)
                    .into_iter()
                    .map(|prompt| PastPrompt {
                        at: prompt.at.to_string(),
                        prompt: prompt.content,
                        files: Vec::new(),
                    })
                    .collect();
                self.bus.publish(id, HostEvent::PromptList { prompts });
            }
            Err(err) => {
                self.error(id, format!("Could not rewind: {err}"));
            }
        }
    }

    pub(super) fn fork_file(&self, id: SessionId, path: &Path) {
        if self.refuse_for_agent(id, "fork") {
            return;
        }
        let partly_saved = |session: &super::Session| {
            session.path.as_deref() == Some(path) && session.unsaved.load(Ordering::Relaxed)
        };
        if self.sessions.values().any(partly_saved) {
            self.error(id, unsaved_refusal("forked"));
            return;
        }
        match fork_session(path, None) {
            Ok((_, new_id)) => self.info(id, format!("Forked into session {}", short_id(new_id))),
            Err(err) => self.error(id, format!("Could not fork: {err}")),
        }
    }

    pub(super) fn delete_session(&self, id: SessionId, path: &Path) {
        if self
            .sessions
            .values()
            .any(|s| s.path.as_deref() == Some(path))
        {
            self.info(id, "An open session cannot be deleted.".to_owned());
            return;
        }
        match kage_session::delete_with_agents(path) {
            Ok(()) => {
                let short: String = path
                    .file_stem()
                    .and_then(|s| s.to_str())
                    .map(|s| s.chars().take(8).collect())
                    .unwrap_or_default();
                self.info(id, format!("Deleted session {short}"));
            }
            Err(err) => self.error(id, format!("Could not delete the session: {err}")),
        }
    }

    pub(super) fn export(&self, id: SessionId, dest: Option<PathBuf>) {
        let Some(src) = self.recorded(id, "exported") else {
            return;
        };
        let tx = self.tx.clone();
        std::thread::spawn(move || {
            let result = export_session(&src, dest);
            let _ = tx.send(super::Input::ExportDone {
                session: id,
                result,
            });
        });
    }

    /// Replace session `old` with a session `new` recorded by
    /// `recorder` under `title`, keeping its tools, plugins, MCP servers and
    /// settings but not its permission mode or approvals, drop the
    /// agents of `old`, and tell clients, including the MCP catalog for
    /// `new` and the `compaction` counts the file records.
    #[expect(
        clippy::too_many_arguments,
        reason = "each argument is separately loaded session state"
    )]
    fn reseat(
        &mut self,
        old: SessionId,
        new: SessionId,
        mut cx: kage_loop::AgentContext,
        recorder: super::Recorder,
        initial_usage: Option<kage_core::protocol::Usage>,
        title: Option<String>,
        timeline: Vec<kage_core::protocol::TimelineItem>,
        compacted_agents: Vec<Arc<kage_core::Message>>,
        message: String,
    ) {
        let path = recorder.path().to_path_buf();
        let mut session = self.sessions.remove(&old).expect("session checked");
        let instance = session.instance.take();
        self.swarm_requeues.remove(&old);
        self.bus.forget(old);
        self.report_closed(old, instance);
        super::fit_context(
            &mut cx,
            &self.registry,
            &session.state.model,
            session.output_cap,
        );
        session.usage = initial_usage.unwrap_or_else(|| super::usage_of(&cx));
        session.usage.context_window = cx.context_window;
        session.numbers = super::numbers::SharedNumbers::default();
        session.state.thinking = cx.thinking_level;
        super::fit_to_model(&mut session.state, &self.registry);
        session.thinking_changed = false;
        session.model_changed = false;
        session.title_pending = session.title.is_some() && title.is_none();
        session.packages = super::session_effects::PackageState::default();
        session.pending_history.clear();
        session.queued.clear();
        kage_core::sync::lock(&session.inbox).clear();
        session.gate.reset_session();
        session.path = Some(path.clone());
        session.unsaved = recorder.failure();
        session.idle = Some(super::Idle {
            cx,
            recorder: Some(recorder),
        });
        session.sync_state();
        let state = session.state.clone();
        let usage = session.usage;
        let servers = session
            .mcp
            .as_ref()
            .map(kage_mcp::McpManager::catalog)
            .unwrap_or_default();
        let agents: Vec<SessionId> = self
            .sessions
            .keys()
            .copied()
            .filter(|agent| self.descends_from(*agent, old))
            .collect();
        for agent in agents {
            let instance = self
                .sessions
                .get(&agent)
                .and_then(|session| session.instance);
            self.sessions.remove(&agent);
            self.swarm_requeues.remove(&agent);
            self.bus.forget(agent);
            self.report_closed(agent, instance);
        }
        session.instance = None;
        self.sessions.insert(new, session);
        if self.active == Some(old) {
            self.active = Some(new);
        }
        self.bus.publish(
            new,
            HostEvent::SessionChanged {
                path,
                title,
                timeline,
                compacted_agents,
            },
        );
        self.bus.publish(new, HostEvent::StateChanged { state });
        self.bus.publish(new, HostEvent::UsageUpdated { usage });
        self.bus.publish(new, HostEvent::McpServers { servers });
        self.info(new, message);
    }

    pub(super) fn info(&self, id: SessionId, text: String) {
        self.bus.publish(
            id,
            HostEvent::Notice {
                level: NoticeLevel::Info,
                text,
                transient: true,
            },
        );
    }

    pub(super) fn error(&self, id: SessionId, text: String) {
        super::notice(&self.bus, id, NoticeLevel::Error, text);
    }
}

#[cfg(test)]
mod tests {
    use chrono::Utc;
    use kage_core::Message;
    use kage_session::{FORMAT_VERSION, Header, MessageEntry, SessionEntry, SessionReader};

    use super::*;

    fn write_session(dir: &Path) -> (PathBuf, SessionId) {
        let id = SessionId::new();
        let path = dir.join(format!("{id}.jsonl"));
        let header = Header {
            version: FORMAT_VERSION,
            session: id,
            id: EntryId::new(),
            ts: Utc::now(),
            cwd: PathBuf::from("/work"),
            model: "anthropic:claude".into(),
            backend: None,
            system_prompt: String::new(),
            parent_session: None,
            parent_entry: None,
        };
        let mut writer = SessionWriter::create(&path, header).unwrap();
        writer
            .append(&SessionEntry::Message(MessageEntry {
                id: EntryId::new(),
                ts: Utc::now(),
                message: Arc::new(Message::new(
                    Role::User,
                    vec![Content::Text {
                        text: "hello".to_owned(),
                    }],
                    None,
                )),
                usage: None,
            }))
            .unwrap();
        (path, id)
    }

    #[test]
    fn export_writes_markdown_to_the_given_path() {
        let dir = tempfile::tempdir().unwrap();
        let (src, _) = write_session(dir.path());
        let out = dir.path().join("out.md");
        assert_eq!(export_session(&src, Some(out.clone())).unwrap(), out);
        let body = std::fs::read_to_string(&out).unwrap();
        assert!(body.contains("# kage session "));
        assert!(body.contains("## User"));
        assert!(body.contains("hello"));
    }

    #[test]
    fn export_refuses_an_existing_destination_without_touching_it() {
        let dir = tempfile::tempdir().unwrap();
        let (src, _) = write_session(dir.path());
        let before = std::fs::read(&src).unwrap();
        assert!(export_session(&src, Some(src.clone())).is_err());
        assert_eq!(std::fs::read(&src).unwrap(), before);
        let out = dir.path().join("out.md");
        std::fs::write(&out, "keep").unwrap();
        assert!(export_session(&src, Some(out.clone())).is_err());
        assert_eq!(std::fs::read_to_string(&out).unwrap(), "keep");
        assert!(kage_session::replay(&src).is_ok());
    }

    #[cfg(unix)]
    #[test]
    fn export_refuses_an_alias_of_its_recording() {
        let dir = tempfile::tempdir().unwrap();
        let (src, _) = write_session(dir.path());
        let before = std::fs::read(&src).unwrap();
        let alias = dir.path().join("alias.jsonl");
        std::os::unix::fs::symlink(&src, &alias).unwrap();
        assert!(export_session(&src, Some(alias)).is_err());
        assert_eq!(std::fs::read(&src).unwrap(), before);
        assert!(kage_session::replay(&src).is_ok());
    }

    #[cfg(unix)]
    #[test]
    fn export_refuses_a_fifo_without_waiting() {
        use std::os::unix::fs::FileTypeExt as _;
        let dir = tempfile::tempdir().unwrap();
        let (src, _) = write_session(dir.path());
        let fifo = dir.path().join("pipe");
        nix::unistd::mkfifo(&fifo, nix::sys::stat::Mode::S_IRWXU).unwrap();
        let started = std::time::Instant::now();
        assert!(export_session(&src, Some(fifo.clone())).is_err());
        assert!(
            started.elapsed() < std::time::Duration::from_secs(1),
            "opening the destination must not block"
        );
        assert!(std::fs::metadata(&fifo).unwrap().file_type().is_fifo());
    }

    #[test]
    fn fork_creates_a_parent_linked_session() {
        let dir = tempfile::tempdir().unwrap();
        let (src, src_id) = write_session(dir.path());
        let (forked, _) = fork_session(&src, None).unwrap();
        let mut reader = SessionReader::iter(&forked).unwrap();
        match reader.next().unwrap().unwrap() {
            SessionEntry::Header(h) => assert_eq!(h.parent_session, Some(src_id)),
            other => panic!("expected header, got {other:?}"),
        }
    }

    #[test]
    fn fence_for_is_one_longer_than_the_longest_inner_run() {
        assert_eq!(fence_for("plain"), "```");
        assert_eq!(fence_for("a ``` b"), "````");
        assert_eq!(fence_for("``\ntext\n````"), "`````");
        assert_eq!(fence_for(""), "```");
    }

    #[test]
    fn exported_fences_exceed_every_backtick_run_in_tool_output() {
        let dir = tempfile::tempdir().unwrap();
        let id = SessionId::new();
        let header = Header {
            version: FORMAT_VERSION,
            session: id,
            id: EntryId::new(),
            ts: Utc::now(),
            cwd: PathBuf::from("/work"),
            model: "anthropic:claude".into(),
            backend: None,
            system_prompt: String::new(),
            parent_session: None,
            parent_entry: None,
        };
        let output = "read notes.md:\n```rust\nfn main() {}\n```\n````txt\nfour\n````";
        let mut writer =
            SessionWriter::create(dir.path().join(format!("{id}.jsonl")), header).unwrap();
        writer
            .append(&SessionEntry::Message(MessageEntry {
                id: EntryId::new(),
                ts: Utc::now(),
                message: Arc::new(Message::new(
                    Role::ToolResult,
                    vec![Content::ToolResultBlock {
                        call_id: kage_core::ToolCallId::new("c1"),
                        output: output.to_owned(),
                        is_error: false,
                    }],
                    None,
                )),
                usage: None,
            }))
            .unwrap();

        let replay = kage_session::replay(&dir.path().join(format!("{id}.jsonl"))).unwrap();
        let md = render_session_markdown(&replay);
        assert!(md.contains(output), "the body round-trips: {md}");
        let fences: Vec<usize> = md
            .lines()
            .filter(|line| !line.is_empty() && line.chars().all(|c| c == '`'))
            .map(str::len)
            .collect();
        assert_eq!(fences.first(), Some(&5), "fence beats the ```` run: {md}");
        assert!(
            fences.iter().all(|len| *len >= 3),
            "every wrapper is a valid fence: {fences:?}"
        );
    }
}
