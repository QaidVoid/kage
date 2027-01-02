//! The five workbench panes and their projections from the active session.

use std::collections::{HashMap, HashSet};
use std::hash::{DefaultHasher, Hash, Hasher};
use std::rc::Rc;

use kage_client::wire::{
    DiffContent, FsEntry, FsKind, FsListResult, SubagentState, ToolCallContent, ToolCallStatus,
    ToolKind,
};
use kage_client::{Session, Subagent, ToolCallItem, TranscriptItem};
use kage_core::diff::EditDiff;
use smudge::core::semantics::Role;
use smudge::core::theme::ColorValue;
use smudge::core::window::Cursor;
use smudge::prelude::*;

use super::bridge::{WorkbenchHandles, project_name_from};
use super::edit_diff::{Changes, DiffPage, call_change, change_view};
use super::kage_palette::*;
use crate::store::Store;

/// The text a pane shows when it has nothing to draw.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EmptyKind {
    /// No session is open yet.
    NoSession,
    /// The changes pane has no edit calls.
    NoChanges,
    /// The workdir listing has not answered yet.
    Listing,
    /// The listing answered but was empty.
    NoFiles,
    /// The session announced no subagents.
    NoAgents,
    /// No shell call has run.
    NoTerminal,
    /// No page has been fetched.
    NoFetches,
}

impl EmptyKind {
    /// The one line the pane shows in its empty state.
    #[must_use]
    pub fn text(self) -> &'static str {
        match self {
            Self::NoSession => "Start a session to see its changes, agents and output here.",
            Self::NoChanges => "No file changes in this session yet.",
            Self::Listing => "Listing the session workdir\u{2026}",
            Self::NoFiles => "The workdir has no files to show.",
            Self::NoAgents => "No agents yet. Subagents show up here while they run.",
            Self::NoTerminal => "Shell commands and their output collect here.",
            Self::NoFetches => {
                "Pages the agent fetches open here as reader text. No scripts, no remote images."
            }
        }
    }
}

/// The tallest the diff of the selected change grows before it scrolls:
/// what the tabs, the row of one file and the bars around the diff leave of
/// the window.
fn diff_height() -> f32 {
    (smudge::core::window::size().height - 200.0).max(240.0)
}

/// The path one change names: the diff content's path first, then the
/// tool input's `path`, then the call title.
#[must_use]
pub fn change_path(call: &ToolCallItem) -> String {
    for content in &call.content {
        if let ToolCallContent::Diff(diff) = content {
            return diff.path.clone();
        }
    }
    call.input
        .as_ref()
        .and_then(|input| input.get("path"))
        .and_then(serde_json::Value::as_str)
        .map_or_else(|| call.title.clone(), str::to_owned)
}

/// What the edits of one file add up to.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct ChangeEntry {
    /// The tool calls that changed the file, the first one at the start.
    pub calls: Vec<String>,
    /// The file path the change names.
    pub path: String,
    /// Lines only the new text has.
    pub add: usize,
    /// Lines only the old text has.
    pub del: usize,
    /// Whether the first change made the file: its diff named no old text.
    pub created: bool,
    /// The subagent that made the change, when one did.
    pub by: Option<String>,
}

/// The lines two texts share at their head and tail. A replacement
/// counts only the middle, so a one-line edit is `+1 -1` rather than
/// the whole file.
fn common_edges(old_lines: &[&str], new_lines: &[&str]) -> (usize, usize) {
    let head = old_lines
        .iter()
        .zip(new_lines.iter())
        .take_while(|(old, new)| old == new)
        .count();
    let tail = old_lines
        .iter()
        .rev()
        .zip(new_lines.iter().rev())
        .take_while(|(old, new)| old == new)
        .count()
        .min(old_lines.len().saturating_sub(head))
        .min(new_lines.len().saturating_sub(head));
    (head, tail)
}

/// Counts one diff's added and deleted lines the way the egui workbench
/// did: the shared head and tail stay as context, only the replacement
/// in the middle is an addition or a deletion.
fn diff_counts(content: &DiffContent) -> (usize, usize) {
    counts(
        content.old_text.as_deref().unwrap_or_default(),
        &content.new_text,
    )
}

fn counts(old: &str, new: &str) -> (usize, usize) {
    let old_lines: Vec<&str> = old.lines().collect();
    let new_lines: Vec<&str> = new.lines().collect();
    let (head, tail) = common_edges(&old_lines, &new_lines);
    let add = new_lines.len().saturating_sub(head).saturating_sub(tail);
    let del = old_lines.len().saturating_sub(head).saturating_sub(tail);
    (add, del)
}

/// The old and new fragments recorded in raw edit input.
fn input_diffs(call: &ToolCallItem) -> Vec<(Option<&str>, &str)> {
    let Some(input) = &call.input else {
        return Vec::new();
    };
    let pairs = input
        .get("changes")
        .and_then(serde_json::Value::as_array)
        .map_or_else(|| std::slice::from_ref(input), Vec::as_slice);
    pairs
        .iter()
        .filter_map(|change| {
            let old = change
                .get("oldText")
                .or_else(|| change.get("old_str"))
                .and_then(serde_json::Value::as_str);
            let new = change
                .get("newText")
                .or_else(|| change.get("new_str"))
                .or_else(|| change.get("content"))
                .and_then(serde_json::Value::as_str)?;
            Some((old, new))
        })
        .collect()
}

/// The counts a change carries: those of the result, else of the `Diff`
/// content when the engine reported it, else the raw edit input the replay carries, else a
/// unified diff in the call's streamed text.
fn call_counts(call: &ToolCallItem) -> (usize, usize) {
    if let Some(diff) = call.raw_output.as_ref().and_then(EditDiff::from_result) {
        return (diff.added, diff.removed);
    }
    let structured = call
        .content
        .iter()
        .filter_map(|content| match content {
            ToolCallContent::Diff(diff) => Some(diff_counts(diff)),
            _ => None,
        })
        .fold((0, 0), |(add, del), (a, d)| (add + a, del + d));
    if structured != (0, 0) {
        return structured;
    }
    let input = input_diffs(call)
        .into_iter()
        .map(|(old, new)| counts(old.unwrap_or_default(), new))
        .fold((0, 0), |(add, del), (a, d)| (add + a, del + d));
    if input != (0, 0) {
        return input;
    }
    text_diff_counts(&call.text())
}

/// Counts a unified diff in text: `+` and `-` lines, ignoring the
/// `---`, `+++` and `@@` framing.
fn text_diff_counts(text: &str) -> (usize, usize) {
    text.lines().fold((0, 0), |(add, del), line| {
        if line.starts_with("+++") || line.starts_with("---") || line.starts_with("@@") {
            (add, del)
        } else if let Some(body) = line.strip_prefix('+') {
            if body.is_empty() {
                (add, del)
            } else {
                (add + 1, del)
            }
        } else if let Some(body) = line.strip_prefix('-') {
            if body.is_empty() {
                (add, del)
            } else {
                (add, del + 1)
            }
        } else {
            (add, del)
        }
    })
}

/// The header the changes pane writes over its rows.
#[must_use]
pub fn changes_header(count: usize) -> String {
    format!(
        "{} FILE{} CHANGED",
        count,
        if count == 1 { "" } else { "S" }
    )
}

/// One change row's compact stat text: the additions and deletions it
/// reports, joined by a space. Kept for callers that want one line; the
/// changes pane paints the two counts as separate chips instead.
#[must_use]
pub fn diff_stat_text(add: usize, del: usize) -> String {
    diff_chips(add, del).join(" ")
}

/// The chip labels one change reports, additions before deletions. Zero
/// counts are omitted, matching the egui pane, which paints no chip for
/// a count of zero.
#[must_use]
pub fn diff_chips(add: usize, del: usize) -> Vec<String> {
    let mut parts = Vec::new();
    if add > 0 {
        parts.push(format!("+{add}"));
    }
    if del > 0 {
        parts.push(format!("-{del}"));
    }
    parts
}

/// The chip label for one stat: a leading `+` when `add`, else `-`.
#[must_use]
pub fn diff_chip_text(count: usize, add: bool) -> String {
    format!("{}{count}", if add { '+' } else { '-' })
}

/// The selection a file row press asks for: always the row's id. Pressing
/// the file row and pressing its Select button take the same path, so both
/// select the row and show its detail bar.
#[must_use]
pub fn select_on_press(current: Option<&str>, id: &str) -> Option<String> {
    let _ = current;
    Some(id.to_owned())
}

/// The edit, delete and move calls of `items` that went through.
pub(crate) fn made_edits(items: &[TranscriptItem]) -> impl Iterator<Item = &ToolCallItem> {
    tools(items).filter(|call| {
        call.status == ToolCallStatus::Completed
            && matches!(
                call.kind,
                ToolKind::Edit | ToolKind::Delete | ToolKind::Move
            )
    })
}

/// Adds `entry` to the one of the same file in `entries`, which keeps its
/// first author, or to their end.
pub(super) fn add_change(entries: &mut Vec<ChangeEntry>, entry: ChangeEntry) {
    match entries.iter_mut().find(|known| known.path == entry.path) {
        Some(known) => {
            known.add += entry.add;
            known.del += entry.del;
            known.calls.extend(entry.calls);
        }
        None => entries.push(entry),
    }
}

/// The changed files the transcript holds: the edit, delete and move
/// calls that went through, in transcript order, folded onto their paths.
///
/// An edit call whose only diff evidence is a raw `oldText`/`newText`
/// pair still counts: the replay fixture carries no `Diff` content, so
/// its stats come from the input.
#[must_use]
pub fn change_entries(items: &[TranscriptItem]) -> Vec<ChangeEntry> {
    entries_of(made_edits(items))
}

fn entries_of<'a>(calls: impl Iterator<Item = &'a ToolCallItem>) -> Vec<ChangeEntry> {
    let mut out: Vec<ChangeEntry> = Vec::new();
    for call in calls {
        let (add, del) = call_counts(call);
        let created = call.content.iter().any(
            |content| matches!(content, ToolCallContent::Diff(diff) if diff.old_text.is_none()),
        ) || (call
            .input
            .as_ref()
            .and_then(|input| input.get("oldText"))
            .is_none()
            && call
                .input
                .as_ref()
                .and_then(|input| input.get("content"))
                .is_some());
        let entry = ChangeEntry {
            calls: vec![call.tool_call_id.clone()],
            path: change_path(call),
            add,
            del,
            created,
            by: None,
        };
        add_change(&mut out, entry);
    }
    out
}

/// The changes of `session` and of the children it announced, in that
/// order, without those a restore put back. A path two of them touched
/// keeps its first author and sums the lines.
#[must_use]
pub fn session_changes(store: &Store, session: &Session) -> Vec<ChangeEntry> {
    let standing = |items| {
        let edits = made_edits(items);
        entries_of(edits.filter(|call| !store.was_put_back(&call.tool_call_id)))
    };
    let mut out = standing(&session.items);
    for (id, agent) in &session.agents {
        let Some(child) = store.state().session(id) else {
            continue;
        };
        for mut entry in standing(&child.items) {
            entry.by = agent.name.clone();
            add_change(&mut out, entry);
        }
    }
    out
}

/// One row of the file tree, with the depth its path implies.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FileRow {
    /// The path relative to the session workdir.
    pub path: String,
    /// The row's name, the last segment of `path`.
    pub name: String,
    /// The nesting depth, the number of `/` in `path`.
    pub depth: usize,
    /// Whether the entry is a directory.
    pub folder: bool,
    /// The entry's size in bytes.
    pub size: u64,
}

/// The rows of one listing, in the listing's own order.
#[must_use]
pub fn file_rows(listing: &FsListResult) -> Vec<FileRow> {
    listing
        .entries
        .iter()
        .map(|entry: &FsEntry| {
            let depth = entry.path.matches('/').count();
            FileRow {
                name: entry
                    .path
                    .rsplit('/')
                    .next()
                    .unwrap_or(&entry.path)
                    .to_owned(),
                path: entry.path.clone(),
                depth,
                folder: entry.kind == FsKind::Directory,
                size: entry.size,
            }
        })
        .collect()
}

/// One row's label, indented by two spaces per level and suffixed with a
/// slash for a folder. The size shows only for a file that carries one.
#[must_use]
pub fn file_row_label(row: &FileRow) -> String {
    let mut label = format!("{}{}", "  ".repeat(row.depth), row.name);
    if row.folder {
        label.push('/');
    } else if row.size > 0 {
        label.push_str(&format!("  ({})", bytes(row.size)));
    }
    label
}

/// A byte count as the pane writes it: `812 B`, `4.2 KB`, `1.2 MB`.
#[must_use]
pub fn bytes(n: u64) -> String {
    #[allow(clippy::cast_precision_loss)]
    let n = n as f64;
    if n < 1024.0 {
        format!("{} B", n as u64)
    } else if n < 1024.0 * 1024.0 {
        format!("{:.1} KB", n / 1024.0)
    } else {
        format!("{:.1} MB", n / (1024.0 * 1024.0))
    }
}

/// The phase a subagent stands in.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum AgentPhase {
    /// Waiting for a free slot.
    Queued,
    /// Working.
    Running,
    /// Waiting out a rate limit.
    Paused,
    /// Finished.
    Done,
    /// Could not finish.
    Failed,
    /// Stopped.
    Cancelled,
}

impl AgentPhase {
    /// The phase `agent` stands in.
    #[must_use]
    pub fn of(agent: &Subagent) -> Self {
        match agent.state {
            Some(SubagentState::Queued) => Self::Queued,
            None | Some(SubagentState::Running) => Self::Running,
            Some(SubagentState::Paused) => Self::Paused,
            Some(SubagentState::Completed) => Self::Done,
            Some(SubagentState::Failed | SubagentState::Unknown) => Self::Failed,
            Some(SubagentState::Cancelled) => Self::Cancelled,
        }
    }

    /// Whether the agent still has work to do.
    fn is_live(self) -> bool {
        matches!(self, Self::Queued | Self::Running | Self::Paused)
    }

    /// The word the row shows.
    #[must_use]
    pub fn label(self) -> &'static str {
        match self {
            Self::Queued => "Queued",
            Self::Running => "Running",
            Self::Paused => "Rate limited",
            Self::Done => "Finished",
            Self::Failed => "Failed",
            Self::Cancelled => "Cancelled",
        }
    }
}

/// What one row of the agents pane shows.
#[derive(Clone, PartialEq, Eq, Hash)]
struct AgentRow {
    id: String,
    name: String,
    /// The agent's kind, or the task it has beside the item it works on.
    kind: String,
    phase: AgentPhase,
    /// The tokens it used, once it reported any.
    tokens: Option<u64>,
}

impl AgentRow {
    fn of(id: &str, agent: &Subagent) -> Self {
        let kind = agent.name.clone().unwrap_or_else(|| "agent".to_owned());
        let named = |text: &String| !text.trim().is_empty();
        let task = agent.task.clone().filter(named);
        let item = agent.swarm.as_ref().map(|swarm| swarm.item.clone());
        let (name, kind) = match (item.filter(named), task) {
            (Some(item), task) => (item, task.unwrap_or(kind)),
            (None, Some(task)) => (task, kind),
            (None, None) => (kind, String::new()),
        };
        Self {
            id: id.to_owned(),
            name,
            kind,
            phase: AgentPhase::of(agent),
            tokens: agent
                .usage
                .as_ref()
                .map(|usage| usage.input + usage.output)
                .filter(|total| *total > 0),
        }
    }
}

/// One line of the terminal pane: the command and the output text.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TerminalLine {
    /// The command the call ran, trimmed.
    pub command: String,
    /// The last forty lines the call streamed, without protocol framing or ANSI styling.
    pub output: String,
    /// How many earlier output lines the tail leaves out.
    pub hidden: usize,
    /// The call's exit code, when it reported one.
    pub exit: Option<i64>,
    /// The phase word the row shows.
    pub phase: &'static str,
}

/// The shell tool's text without its `stdout:` header, `(no output)`
/// stand-in or trailing `exit: N` line. The exit code is read from the
/// framing when no structured one arrived.
fn shell_text(text: &str) -> (&str, Option<i64>) {
    let (body, exit) = match text.rsplit_once("\nexit: ") {
        Some((body, code)) if !code.contains('\n') => (body, code.trim().parse().ok()),
        _ => (text, None),
    };
    let body = body.strip_prefix("stdout:\n").unwrap_or(body);
    let body = if body == "(no output)" { "" } else { body };
    (body.trim_end(), exit)
}

/// How many output lines an open run shows, from the end.
const TERM_TAIL: usize = 40;

/// The last [`TERM_TAIL`] lines of `text`, and how many come before.
fn tail(text: &str) -> (String, usize) {
    let lines: Vec<&str> = text.lines().collect();
    let hidden = lines.len().saturating_sub(TERM_TAIL);
    (lines[hidden..].join("\n"), hidden)
}

/// The shell calls the transcript holds, in transcript order.
#[must_use]
pub fn terminal_lines(items: &[TranscriptItem]) -> Vec<TerminalLine> {
    shell_calls(items).map(terminal_line).collect()
}

fn shell_calls(items: &[TranscriptItem]) -> impl Iterator<Item = &ToolCallItem> {
    tools(items).filter(|call| call.kind == ToolKind::Execute)
}

fn tools(items: &[TranscriptItem]) -> impl Iterator<Item = &ToolCallItem> {
    items.iter().filter_map(|item| match item {
        TranscriptItem::ToolCall(call) => Some(call),
        _ => None,
    })
}

/// The exit code a `shell` call reported, which only a command that ran
/// has.
pub(super) fn exit_code(call: &ToolCallItem) -> Option<i64> {
    let told = call.raw_output.as_ref().and_then(|value| {
        value
            .get("exitCode")
            .or_else(|| value.get("exit_code"))
            .and_then(serde_json::Value::as_i64)
    });
    told.or_else(|| shell_text(&super::tool_output::shell_run(call).output).1)
}

fn terminal_line(call: &ToolCallItem) -> TerminalLine {
    let run = super::tool_output::shell_run(call);
    let command = match run.command.trim() {
        "" => call.title.clone(),
        command => command.to_owned(),
    };
    let text = run.output;
    let (body, _) = shell_text(&text);
    let (output, hidden) = tail(&super::tool_output::strip_ansi(body));
    let exit = exit_code(call);
    let phase = match call.status {
        ToolCallStatus::Pending | ToolCallStatus::InProgress => "Running",
        ToolCallStatus::Failed => "Failed",
        ToolCallStatus::Completed if exit.is_some_and(|code| code != 0) => "Failed",
        ToolCallStatus::Completed | ToolCallStatus::Unknown => "Done",
    };
    TerminalLine {
        command,
        output,
        hidden,
        exit,
        phase,
    }
}

/// One fetched page's facts, collected from the transcript.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FetchEntry {
    /// The URL the call fetched, as its title carries it.
    pub url: String,
    /// The reader text the call streamed, if any, or why it failed.
    pub text: String,
    /// Whether the page could not be fetched.
    pub failed: bool,
}

/// The remote fetches the transcript holds, in transcript order.
#[must_use]
pub fn fetch_entries(items: &[TranscriptItem]) -> Vec<FetchEntry> {
    items
        .iter()
        .filter_map(|item| match item {
            TranscriptItem::ToolCall(call) if call.kind == ToolKind::Fetch => Some(FetchEntry {
                url: [&call.raw_output, &call.input]
                    .into_iter()
                    .flatten()
                    .find_map(|value| value.get("url")?.as_str())
                    .map_or_else(|| change_path(call), str::to_owned),
                text: call.text(),
                failed: call.status == ToolCallStatus::Failed,
            }),
            _ => None,
        })
        .collect()
}

/// The text of a fetched page as reader paragraphs. No remote content
/// loads; only the reader text the engine already streamed is shown.
#[must_use]
pub fn fetch_paragraphs(text: &str) -> Vec<String> {
    text.split("\n\n")
        .map(str::trim)
        .filter(|part| !part.is_empty())
        .map(str::to_owned)
        .collect()
}

/// How many files [`session_changes`] lists, without comparing any text.
pub(super) fn changed_files(store: &Store, session: &Session) -> usize {
    let children = session.agents.keys();
    let children = children.filter_map(|id| store.state().session(id));
    std::iter::once(session)
        .chain(children)
        .flat_map(|session| made_edits(&session.items))
        .filter(|call| !store.was_put_back(&call.tool_call_id))
        .map(change_path)
        .collect::<HashSet<_>>()
        .len()
}

/// The number of shell runs in this session and its announced children.
pub(super) fn session_run_count(store: &Store, session: &Session) -> usize {
    shell_calls(&session.items).count()
        + session
            .agents
            .keys()
            .filter_map(|id| store.state().session(id))
            .map(|child| shell_calls(&child.items).count())
            .sum::<usize>()
}

/// The number of fetches in the active session's transcript.
pub(super) fn fetch_count(session: &Session) -> usize {
    tools(&session.items)
        .filter(|call| call.kind == ToolKind::Fetch)
        .count()
}

fn insets(vertical: f32, horizontal: f32) -> smudge::core::style::Edges<f32> {
    smudge::core::style::Edges {
        top: vertical,
        right: horizontal,
        bottom: vertical,
        left: horizontal,
    }
}

fn faint_icon(name: &'static str, size: f32) -> impl IntoElement {
    super::controls::icon(name, size, || KAGE_FAINT)
}

fn mono(text: String, size: f32) -> Element<smudge::text::Label> {
    label(text)
        .font_family(FontFamily::Monospace)
        .font_size(size)
}

/// `text` in the code font, which breaks a long word at any place.
fn mono_lines(text: &str, size: f32) -> Element<smudge::text::RichText> {
    super::controls::breaking_text(text.to_owned())
        .font_family(FontFamily::Monospace)
        .font_size(size)
}

fn empty(kind: EmptyKind, icon: &'static str) -> impl IntoElement {
    column()
        .width(pct(100.0))
        .padding_edges(smudge::core::style::Edges {
            top: 48.0,
            ..insets(0.0, 24.0)
        })
        .align_items(Align::Center)
        .gap(Size::new(0.0, 10.0))
        .child(faint_icon(icon, 28.0))
        .child(label(kind.text()).font_size(13.0).text_color(KAGE_FAINT))
}

fn heading(text: String) -> impl IntoElement {
    label(text)
        .font_size(12.0)
        .font_weight(600)
        .text_color(KAGE_FAINT)
}

fn section_head() -> Element<smudge::core::widget::Panel> {
    row()
        .height(px(36.0))
        .padding_edges(smudge::core::style::Edges {
            top: 8.0,
            ..insets(0.0, 14.0)
        })
        .align_items(Align::Center)
        .gap(Size::new(4.0, 0.0))
}

fn ghost(text: &str) -> Element<smudge::core::widget::Panel> {
    panel()
        .row()
        .height(px(22.0))
        .shrink(0.0)
        .align_items(Align::Center)
        .padding_edges(insets(0.0, 8.0))
        .corner_radius(6.0)
        .hover(|patch| patch.background(KAGE_HOVER))
        .role(Role::Button)
        .activate_on_keys()
        .accessible_label(text.to_owned())
        .child(label(text.to_owned()).font_size(12.0).text_color(KAGE_INK))
}

fn stat_chips(add: usize, del: usize) -> impl IntoElement {
    row()
        .gap(Size::new(6.0, 0.0))
        .align_items(Align::Center)
        .children(diff_chips(add, del).into_iter().map(|text| {
            let (ink, fill) = if text.starts_with('-') {
                (KAGE_DIFF_DEL, KAGE_DIFF_DEL_BG)
            } else {
                (KAGE_DIFF_ADD, KAGE_DIFF_ADD_BG)
            };
            chip(text, ink, fill).into_any()
        }))
}

fn chip(text: String, ink: ColorToken, fill: ColorToken) -> impl IntoElement {
    panel()
        .height(px(18.0))
        .align_items(Align::Center)
        .justify_content(Justify::Center)
        .padding_edges(insets(0.0, 7.0))
        .background(fill)
        .corner_radius(9.0)
        .child(mono(text, 10.0).text_color(ink))
}

fn path_bar(path: &str, icon: &'static str) -> Element<smudge::core::widget::Panel> {
    row()
        .height(px(36.0))
        .padding_edges(insets(0.0, 14.0))
        .gap(Size::new(8.0, 0.0))
        .align_items(Align::Center)
        .border_edges(smudge::core::style::Edges {
            top: 1.0,
            bottom: 1.0,
            ..insets(0.0, 0.0)
        })
        .border_color(KAGE_SUBTLE)
        .child(faint_icon(icon, 14.0))
        .child(
            mono(path.to_owned(), 12.0)
                .max_lines(Some(1))
                .min_width(px(0.0))
                .grow(1.0),
        )
}

fn find_call<'a>(store: &'a Store, session: &'a Session, id: &str) -> Option<&'a ToolCallItem> {
    std::iter::once(session)
        .chain(
            session
                .agents
                .keys()
                .filter_map(|child| store.state().session(child)),
        )
        .find_map(|session| tools(&session.items).find(|call| call.tool_call_id == id))
}

/// The diffs of every call that changed the file of `entry`, in order.
fn diff_content(
    entry: &ChangeEntry,
    store: &Store,
    session: &Session,
    page: &DiffPage,
) -> AnyElement {
    let calls = entry.calls.iter();
    let calls = calls.filter_map(|id| find_call(store, session, id));
    let mut changes: Vec<_> = calls.filter_map(call_change).collect();
    let changes = match changes.len() {
        0 => {
            return label("No diff text reported.")
                .padding(px(14.0))
                .text_color(KAGE_FAINT)
                .into_any();
        }
        1 => Changes::of_file(changes.remove(0), &entry.path),
        _ => Changes::of_calls(changes, &entry.path),
    };
    change_view(changes, diff_height, &entry.calls[0], page)
}

fn changes_body(state: &WorkbenchHandles, session: &Session, store: &Store) -> AnyElement {
    let entries = session_changes(store, session);
    if entries.is_empty() {
        return empty(EmptyKind::NoChanges, "file-diff").into_any();
    }
    let add: usize = entries.iter().map(|entry| entry.add).sum();
    let del: usize = entries.iter().map(|entry| entry.del).sum();
    let mut list = column().width(pct(100.0)).child(
        section_head()
            .child(heading(changes_header(entries.len())))
            .child(spacer().grow(1.0))
            .child(stat_chips(add, del)),
    );
    let picked = state.selected.get();
    let chosen = entries
        .iter()
        .find(|entry| picked.as_ref().is_some_and(|id| entry.calls.contains(id)))
        .unwrap_or(&entries[0]);
    for entry in &entries {
        let on = entry.path == chosen.path;
        let selected = state.selected.clone();
        let id = entry.calls[0].clone();
        let mut band = row()
            .height(px(34.0))
            .gap(Size::new(8.0, 0.0))
            .align_items(Align::Center)
            .padding_edges(insets(0.0, 14.0))
            .background(if on {
                KAGE_SELECTED.into()
            } else {
                ColorValue::from(Color::TRANSPARENT)
            })
            .hover(move |patch| patch.background(if on { KAGE_SELECTED_HOVER } else { KAGE_HOVER }))
            .role(Role::ListItem)
            .activate_on_keys()
            .accessible_label(entry.path.clone())
            .accessible_selected(on)
            .cursor(Cursor::Pointer)
            .on_press(move || selected.set(Some(id.clone())))
            .child(faint_icon(
                if entry.created { "file-plus" } else { "file" },
                14.0,
            ))
            .child(
                mono(entry.path.clone(), 12.0)
                    .max_lines(Some(1))
                    .grow(1.0)
                    .min_width(px(0.0)),
            );
        if let Some(by) = &entry.by {
            band = band.child(chip(by.clone(), KAGE_MUTED, KAGE_FILL));
        }
        list = list.child(band.child(stat_chips(entry.add, entry.del)));
    }
    let path = chosen.path.clone();
    let open_store = Rc::clone(&state.store);
    let open_path = path.clone();
    let tab = state.tab.clone();
    let bar =
        path_bar(&path, "file-diff").child(ghost("Open file").cursor(Cursor::Pointer).on_press(
            move || {
                open_store.borrow_mut().fs_read(&open_path);
                tab.set(1);
            },
        ));
    list = list.child(spacer().height(px(8.0))).child(bar);
    list.child(diff_content(chosen, store, session, &state.diff_page))
        .into_any()
}

fn files_body(state: &WorkbenchHandles, session: &Session, store: &Store) -> AnyElement {
    let id = &session.id;
    let listing = store.fs_listing(id);
    let preview = store.fs_preview(id);
    if listing.is_none() && preview.is_none() {
        return empty(EmptyKind::Listing, "folder").into_any();
    }
    let mut tree = column().width(pct(100.0));
    if let Some(listing) = listing {
        let project = project_name_from(session.cwd.as_deref()).to_uppercase();
        tree = tree.child(section_head().child(heading(project)));
        for file in file_rows(listing) {
            let path = file.path;
            let folder = file.folder;
            let prefix = format!("{path}/");
            let unlisted = folder
                && listing.truncated
                && !listing
                    .entries
                    .iter()
                    .any(|entry| entry.path.starts_with(&prefix));
            let on = preview.is_some_and(|(name, _)| name == path);
            let entry_store = Rc::clone(&state.store);
            let mut band = row()
                .height(px(26.0))
                .gap(Size::new(7.0, 0.0))
                .align_items(Align::Center)
                .padding_edges(smudge::core::style::Edges {
                    left: 14.0 + file.depth as f32 * 14.0,
                    ..insets(0.0, 14.0)
                })
                .background(if on {
                    KAGE_SELECTED.into()
                } else {
                    ColorValue::from(Color::TRANSPARENT)
                })
                .hover(|patch| patch.background(KAGE_HOVER))
                .role(Role::ListItem)
                .accessible_selected(on)
                .accessible_label(path.clone())
                .child(faint_icon(if folder { "folder" } else { "file" }, 12.0))
                .child(
                    label(file.name)
                        .font_size(13.0)
                        .max_lines(Some(1))
                        .min_width(px(0.0))
                        .text_color(if folder { KAGE_MUTED } else { KAGE_INK }),
                );
            if unlisted {
                band = band.child(label("\u{2026}").text_color(KAGE_FAINT));
            }
            if !folder || unlisted {
                band = band.focusable().cursor(Cursor::Pointer).on_press(move || {
                    let mut store = entry_store.borrow_mut();
                    if unlisted {
                        store.fs_list(&path);
                    } else {
                        store.fs_read(&path);
                    }
                });
            }
            tree = tree.child(band);
        }
        if listing.entries.is_empty() && preview.is_none() {
            tree = tree.child(empty(EmptyKind::NoFiles, "folder"));
        }
    }
    if let Some((path, read)) = preview {
        let mention_path = path.to_owned();
        let draft = state.composer_draft.clone();
        let focus = state.composer_focus.clone();
        let mention = panel()
            .width(px(24.0))
            .height(px(24.0))
            .align_items(Align::Center)
            .justify_content(Justify::Center)
            .corner_radius(6.0)
            .hover(|patch| patch.background(KAGE_HOVER))
            .role(Role::Button)
            .activate_on_keys()
            .accessible_label("Mention in composer")
            .child(super::controls::icon("at-sign", 13.0, || KAGE_MUTED))
            .cursor(Cursor::Pointer)
            .on_press(move || {
                draft.append(&format!("@{mention_path} "));
                focus.request_focus(None);
            });
        tree = tree
            .child(spacer().height(px(10.0)))
            .child(path_bar(path, "file").child(mention));
        let nothing_to_show = if read.binary {
            Some("This is a binary file, so it has no preview.")
        } else {
            read.content.is_empty().then_some("This file is empty.")
        };
        if let Some(reason) = nothing_to_show {
            tree = tree.child(label(reason).padding(px(14.0)).text_color(KAGE_FAINT));
        } else {
            tree = tree.child(
                column()
                    .padding_edges(insets(6.0, 10.0))
                    .background(KAGE_DEEP)
                    .children(read.content.lines().enumerate().map(|(line, text)| {
                        row()
                            .min_height(px(19.0))
                            .align_items(Align::Start)
                            .gap(Size::new(12.0, 0.0))
                            .child(
                                row()
                                    .width(px(28.0))
                                    .shrink(0.0)
                                    .justify_content(Justify::End)
                                    .child(
                                        mono((line + 1).to_string(), 12.0).text_color(KAGE_GHOST),
                                    ),
                            )
                            .child(mono_lines(text, 12.0).min_width(px(0.0)).grow(1.0))
                    })),
            );
            if read.truncated {
                tree = tree.child(
                    label("The file is longer than this preview.")
                        .font_size(12.0)
                        .text_color(KAGE_FAINT)
                        .padding_edges(insets(4.0, 14.0)),
                );
            }
        }
    }
    tree.into_any()
}

#[derive(Clone, Copy, Default, PartialEq, Eq, Hash)]
pub(super) enum AgentFilter {
    #[default]
    All,
    Running,
    Done,
    Background,
}

impl AgentFilter {
    fn keeps(self, agent: &Subagent) -> bool {
        let live = AgentPhase::of(agent).is_live();
        match self {
            Self::All => true,
            Self::Running => live,
            Self::Done => !live,
            Self::Background => agent.background,
        }
    }
}

fn stop_agent(state: &WorkbenchHandles, id: String) -> impl IntoElement + use<> {
    let store = Rc::clone(&state.store);
    ghost("Stop")
        .cursor(Cursor::Pointer)
        .on_press(move || store.borrow_mut().cancel_session(&id))
}

/// The agents pane: the agents of the session, or the transcript of the one
/// the user opened.
fn agents_pane(state: &WorkbenchHandles, filter: &RwSignal<AgentFilter>) -> AnyElement {
    let (state, filter) = (state.clone(), filter.clone());
    let shown = {
        let state = state.clone();
        move || {
            state.transcript_rows.with(|_| ());
            let pinned = state.agent_pinned.get();
            let store = state.store.borrow();
            store.active_session().map(|session| {
                let known = |id: &String| session.agents.contains_key(id);
                (session.id.clone(), pinned.filter(known))
            })
        }
    };
    for_each(
        move || vec![shown()],
        Clone::clone,
        move |shown| match shown {
            None => empty(EmptyKind::NoSession, "panel-right").into_any(),
            Some((session, None)) => agent_list(&state, &session, &filter),
            Some((session, Some(agent))) => agent_page(&state, session, agent),
        },
    )
    .column()
    .width(pct(100.0))
    .grow(1.0)
    .min_height(px(0.0))
    .into_any()
}

/// The transcript of agent `id` of `session`, under its name and state.
fn agent_page(state: &WorkbenchHandles, session: String, id: String) -> AnyElement {
    let back = state.agent_pinned.clone();
    let transcript =
        super::transcript::pinned_agent_view(&state.store, &state.transcript_rows, &id);
    let task = {
        let store = state.store.borrow();
        let agent = store.state().session(&session);
        let agent = agent.and_then(|session| session.agents.get(&id));
        agent.and_then(|agent| agent.task.clone())
    };
    let head = {
        let (rows, store) = (state.transcript_rows.clone(), Rc::clone(&state.store));
        let state = state.clone();
        for_each(
            move || {
                rows.with(|_| ());
                let store = store.borrow();
                let agent = store.state().session(&session);
                let agent = agent.and_then(|session| session.agents.get(&id));
                let shown = agent.map(|agent| {
                    let name = agent.name.clone().unwrap_or_else(|| "agent".to_owned());
                    (id.clone(), name, AgentPhase::of(agent))
                });
                shown.into_iter().collect()
            },
            Clone::clone,
            move |(id, name, phase)| {
                let back = back.clone();
                let head = row()
                    .padding_edges(insets(6.0, 8.0))
                    .align_items(Align::Center)
                    .gap(Size::new(8.0, 0.0))
                    .child(
                        ghost("\u{2190} Agents")
                            .cursor(Cursor::Pointer)
                            .on_press(move || back.set(None)),
                    )
                    .child(
                        label(name)
                            .font_weight(600)
                            .max_lines(Some(1))
                            .grow(1.0)
                            .min_width(px(0.0)),
                    )
                    .child(phase_pill(phase));
                head.children(phase.is_live().then(|| stop_agent(&state, id)))
            },
        )
    };
    column()
        .width(pct(100.0))
        .grow(1.0)
        .min_height(px(0.0))
        .child(head)
        .child(
            label(task.unwrap_or_default())
                .font_size(12.0)
                .text_color(KAGE_MUTED)
                .padding_edges(smudge::core::style::Edges {
                    top: 0.0,
                    right: 12.0,
                    bottom: 10.0,
                    left: 12.0,
                }),
        )
        .child(separator())
        .child(transcript)
        .into_any()
}

/// The agents of `session` that `filter` keeps. A row draws again only when
/// what it says changed, and the list keeps its place meanwhile.
fn agent_list(
    state: &WorkbenchHandles,
    session: &str,
    filter: &RwSignal<AgentFilter>,
) -> AnyElement {
    let mut head = section_head()
        .child(heading("AGENTS".to_owned()))
        .child(spacer().grow(1.0));
    for (name, next) in [
        ("All", AgentFilter::All),
        ("Running", AgentFilter::Running),
        ("Done", AgentFilter::Done),
        ("Background", AgentFilter::Background),
    ] {
        let (picks, on) = (filter.clone(), filter.clone());
        let selected = filter.clone();
        head = head.child(
            ghost(name)
                .accessible_selected(move || selected.get() == next)
                .background(move || {
                    if on.get() == next {
                        KAGE_SELECTED.into()
                    } else {
                        ColorValue::from(Color::TRANSPARENT)
                    }
                })
                .cursor(Cursor::Pointer)
                .on_press(move || picks.set(next)),
        );
    }
    let rows = {
        let (tick, store) = (state.transcript_rows.clone(), Rc::clone(&state.store));
        let (session, filter) = (session.to_owned(), filter.clone());
        Memo::new(move || {
            tick.with(|_| ());
            let filter = filter.get();
            let store = store.borrow();
            let session = store.state().session(&session);
            let none = session.is_none_or(|session| session.agents.is_empty());
            let agents = session.map(in_launch_order).unwrap_or_default();
            let kept = agents.into_iter().filter(|(_, agent)| filter.keeps(agent));
            let rows = kept.map(|(id, agent)| AgentRow::of(id, agent)).collect();
            (none, rows)
        })
    };
    let none = rows.clone();
    let row_state = state.clone();
    let list = for_each(
        move || rows.with(|(_, rows): &(bool, Vec<AgentRow>)| rows.clone()),
        Clone::clone,
        move |agent| agent_band(&row_state, agent),
    );
    let list = column()
        .width(pct(100.0))
        .child(head)
        .child(show(
            move || none.with(|(none, _)| *none),
            || empty(EmptyKind::NoAgents, "users"),
        ))
        .child(list.column().width(pct(100.0)));
    scroll(list).grow(1.0).min_height(px(0.0)).into_any()
}

fn agent_band(state: &WorkbenchHandles, agent: AgentRow) -> AnyElement {
    let AgentRow {
        id,
        name,
        kind,
        phase,
        tokens,
    } = agent;
    let open = id.clone();
    let store = Rc::clone(&state.store);
    let pinned = state.agent_pinned.clone();
    let band = row()
        .width(pct(100.0))
        .min_height(px(56.0))
        .align_items(Align::Center)
        .padding_edges(insets(10.0, 14.0))
        .gap(Size::new(10.0, 0.0))
        .border_edges(smudge::core::style::Edges {
            top: 0.0,
            right: 0.0,
            bottom: 1.0,
            left: 0.0,
        })
        .border_color(KAGE_LINE)
        .hover(|patch| patch.background(KAGE_HOVER))
        .role(Role::Button)
        .activate_on_keys()
        .accessible_label(name.clone())
        .cursor(Cursor::Pointer)
        .on_press(move || {
            store.borrow_mut().load_child(&open);
            pinned.set(Some(open.clone()));
        })
        .child(phase_lead(phase))
        .child(
            column()
                .grow(1.0)
                .min_width(px(0.0))
                .gap(Size::new(0.0, 2.0))
                .child(
                    label(name)
                        .font_size(13.0)
                        .font_weight(500)
                        .text_color(KAGE_INK_STRONG)
                        .max_lines(Some(1)),
                )
                .child(
                    label(kind)
                        .font_size(12.0)
                        .text_color(KAGE_MUTED)
                        .max_lines(Some(1)),
                ),
        )
        .child(
            column()
                .align_items(Align::End)
                .gap(Size::new(0.0, 4.0))
                .child(phase_pill(phase))
                .children(tokens.map(|total| {
                    mono(
                        format!("{} tok", super::agent_card::short_tokens(total)),
                        11.0,
                    )
                    .text_color(KAGE_FAINT)
                })),
        );
    band.children(phase.is_live().then(|| stop_agent(state, id)))
        .into_any()
}

/// The agents of `session` in the order its calls started them, those of
/// one swarm by their place in it.
fn in_launch_order(session: &Session) -> Vec<(&String, &Subagent)> {
    let calls: HashMap<&str, usize> = session
        .items
        .iter()
        .enumerate()
        .filter_map(|(index, item)| match item {
            TranscriptItem::ToolCall(call) => Some((call.tool_call_id.as_str(), index)),
            _ => None,
        })
        .collect();
    let mut agents: Vec<_> = session.agents.iter().collect();
    agents.sort_by_key(|(_, agent)| {
        let call = agent.tool_call_id.as_deref();
        (
            call.and_then(|call| calls.get(call)).copied(),
            agent.swarm.as_ref().map(|swarm| swarm.index),
        )
    });
    agents
}

/// The glyph an agent row leads with: the working cat while it runs, and
/// its phase glyph otherwise.
fn phase_lead(phase: AgentPhase) -> AnyElement {
    if phase == AgentPhase::Running {
        return super::brand::working_mark(16.0).into_any();
    }
    let (name, tint) = match phase {
        AgentPhase::Queued => ("circle", KAGE_GHOST),
        AgentPhase::Running | AgentPhase::Paused => ("circle-pause", KAGE_WARN),
        AgentPhase::Done => ("circle-check", KAGE_OK),
        AgentPhase::Failed => ("circle-x", KAGE_DANGER),
        AgentPhase::Cancelled => ("circle-slash", KAGE_FAINT),
    };
    super::agent_card::glyph(name, tint, 16.0).into_any()
}

/// The pill naming an agent's phase, in its tone.
fn phase_pill(phase: AgentPhase) -> impl IntoElement {
    let (ink, fill) = match phase {
        AgentPhase::Running => (KAGE_ACCENT, KAGE_ACCENT_SOFT),
        AgentPhase::Paused => (KAGE_WARN, KAGE_WARN_SOFT),
        AgentPhase::Done => (KAGE_OK, KAGE_OK_SOFT),
        AgentPhase::Failed => (KAGE_DANGER, KAGE_DANGER_SOFT),
        AgentPhase::Queued | AgentPhase::Cancelled => (KAGE_MUTED, KAGE_FILL),
    };
    chip(phase.label().to_owned(), ink, fill)
}

fn terminal_body(state: &WorkbenchHandles, session: &Session, store: &Store) -> AnyElement {
    let mut runs: Vec<_> = shell_calls(&session.items)
        .map(|call| (&session.id, None, call))
        .collect();
    for (id, agent) in &session.agents {
        if let Some(child) = store.state().session(id) {
            runs.extend(shell_calls(&child.items).map(|call| (id, agent.name.as_ref(), call)));
        }
    }
    if runs.is_empty() {
        return empty(EmptyKind::NoTerminal, "terminal").into_any();
    }
    let last = runs.len() - 1;
    let mut list = column()
        .width(pct(100.0))
        .padding_edges(insets(8.0, 12.0))
        .gap(Size::new(0.0, 8.0));
    for (index, (id, who, call)) in runs.into_iter().enumerate() {
        let line = terminal_line(call);
        let key = (id.clone(), call.tool_call_id.clone());
        let running = line.phase == "Running";
        let default = running || index == last;
        let key = format!("{}:{}{}", key.0.len(), key.0, key.1);
        let open = {
            let folds = state.folds.clone();
            let key = key.clone();
            move || default != folds.with(|set| set.contains(&key))
        };
        let folds = state.folds.clone();
        let icon = |name, ink| super::controls::icon(name, 12.0, move || ink).into_any();
        let mark = if running {
            super::agent_card::running_ring(12.0).into_any()
        } else if line.phase == "Failed" {
            icon("x", KAGE_DANGER)
        } else if line.exit == Some(0) {
            icon("check", KAGE_OK)
        } else {
            icon("minus", KAGE_FAINT)
        };
        let first = line.command.lines().next().unwrap_or_default().to_owned();
        let rest = line.command.lines().skip(1).collect::<Vec<_>>().join("\n");
        let more = !rest.is_empty();
        let head_open = open.clone();
        let mut head = row()
            .height(px(32.0))
            .gap(Size::new(8.0, 0.0))
            .align_items(Align::Center)
            .padding_edges(insets(0.0, 10.0))
            .corner_radius(6.0)
            .hover(|patch| patch.background(KAGE_FILL_HOVER))
            .activate_on_keys()
            .role(Role::Button)
            .accessible_label(line.command.clone())
            .accessible_expanded(open.clone())
            .cursor(Cursor::Pointer)
            .on_press(move || {
                folds.update(|set| {
                    if !set.remove(&key) {
                        set.insert(key.clone());
                    }
                })
            })
            .child(mark)
            .child(
                label(move || {
                    if more && !head_open() {
                        format!("{first} \u{2026}")
                    } else {
                        first.clone()
                    }
                })
                .font_family(FontFamily::Monospace)
                .font_size(12.0)
                .max_lines(Some(1))
                .min_width(px(0.0))
                .grow(1.0),
            );
        if let Some(who) = who {
            head = head.child(chip(who.clone(), KAGE_MUTED, KAGE_FILL));
        }
        if let Some(exit) = line.exit.filter(|code| *code != 0) {
            head = head.child(chip(format!("exit {exit}"), KAGE_DANGER, KAGE_DANGER_SOFT));
        }
        list = list.child(
            panel()
                .column()
                .child(head)
                .background(KAGE_DEEP)
                .border(1.0)
                .border_color(KAGE_LINE)
                .corner_radius(6.0)
                .child(show(open, move || {
                    let mut body = column()
                        .padding_edges(insets(8.0, 10.0))
                        .gap(Size::new(0.0, 6.0));
                    if more {
                        body = body.child(mono(rest.clone(), 12.0).text_color(KAGE_MUTED));
                    }
                    if line.hidden > 0 {
                        let suffix = if line.hidden == 1 { "" } else { "s" };
                        body = body.child(
                            mono(
                                format!("\u{2026} {} earlier line{suffix}", line.hidden),
                                10.0,
                            )
                            .text_color(KAGE_FAINT),
                        );
                    }
                    if !line.output.is_empty() {
                        body = body.child(mono(line.output.clone(), 12.0).text_color(KAGE_INK));
                    } else if !running {
                        body =
                            body.child(mono("(no output)".to_owned(), 12.0).text_color(KAGE_FAINT));
                    }
                    column().width(pct(100.0)).child(separator()).child(body)
                })),
        );
    }
    list.into_any()
}

fn fetched_body(session: &Session) -> AnyElement {
    let Some(page) = fetch_entries(&session.items).pop() else {
        return empty(EmptyKind::NoFetches, "globe").into_any();
    };
    let text = super::tool_output::strip_ansi(&page.text);
    let sheet = column()
        .width(pct(100.0))
        .padding_edges(insets(14.0, 18.0))
        .gap(Size::new(0.0, 10.0));
    let heading = |text: String| {
        super::controls::breaking_text(text)
            .font_size(18.0)
            .font_weight(600)
            .text_color(KAGE_INK_STRONG)
    };
    let address = mono_lines(&page.url, 11.0).text_color(KAGE_FAINT);
    if page.failed {
        return sheet
            .child(heading("This page could not be fetched".to_owned()))
            .child(address)
            .child(label(text).font_size(13.0).text_color(KAGE_DANGER))
            .into_any();
    }
    let title = text
        .lines()
        .find_map(|line| line.trim().strip_prefix("# "))
        .unwrap_or(&page.url);
    sheet
        .child(heading(title.to_owned()))
        .child(address)
        .children(
            fetch_paragraphs(&text)
                .into_iter()
                .map(|paragraph| label(paragraph).font_size(13.0)),
        )
        .child(separator())
        .child(
            label(format!(
                "{} fetched \u{b7} reader text only, remote content never loads",
                bytes(page.text.len() as u64)
            ))
            .font_size(10.0)
            .text_color(KAGE_FAINT),
        )
        .into_any()
}

/// Asks for the files of the open session now, and again whenever a call
/// that can change files finished.
fn keep_listing_fresh(state: &WorkbenchHandles) {
    let (store, rows) = (Rc::clone(&state.store), state.transcript_rows.clone());
    let done = Memo::new(move || {
        rows.with(|_| ());
        let store = store.borrow();
        let session = store.active_session()?;
        if store.active_external_agent().is_some() {
            return None;
        }
        let children = session.agents.keys();
        let children = children.filter_map(|id| store.state().session(id));
        let calls = std::iter::once(session)
            .chain(children)
            .flat_map(|session| tools(&session.items))
            .filter(|call| {
                !matches!(
                    call.kind,
                    ToolKind::Read | ToolKind::Search | ToolKind::Fetch
                ) && !matches!(
                    call.status,
                    ToolCallStatus::Pending | ToolCallStatus::InProgress
                )
            });
        Some((session.id.clone(), calls.count()))
    });
    let store = Rc::clone(&state.store);
    RenderEffect::new(move || {
        if done.get().is_some() {
            store.borrow_mut().fs_list(".");
        }
    });
}

/// A number that changes with the calls of `session` and its agents: when
/// one comes, goes or moves on, or an open one changes at all. Text an agent writes leaves it
/// as it is, so a pane of calls does not draw again for each word.
fn calls_mark(store: &Store, session: &Session) -> u64 {
    let mut mark = DefaultHasher::new();
    let children = session.agents.keys();
    let children = children.filter_map(|id| store.state().session(id));
    for session in std::iter::once(session).chain(children) {
        session.id.hash(&mut mark);
        for (index, item) in session.items.iter().enumerate() {
            let TranscriptItem::ToolCall(call) = item else {
                continue;
            };
            let id = &call.tool_call_id;
            (id, store.was_put_back(id)).hash(&mut mark);
            std::mem::discriminant(&call.status).hash(&mut mark);
            if matches!(
                call.status,
                ToolCallStatus::Pending | ToolCallStatus::InProgress
            ) {
                session.items.revision(index).hash(&mut mark);
            }
        }
    }
    mark.finish()
}

/// Mounts the pane at `index`. It draws again when what it shows changed,
/// and its scroller stays mounted meanwhile. The active tab controls when a
/// pane first makes requests.
pub(super) fn workbench_body(
    state: WorkbenchHandles,
    index: usize,
    filter: &RwSignal<AgentFilter>,
) -> AnyElement {
    if index == 1 {
        keep_listing_fresh(&state);
    }
    if index == 2 {
        return agents_pane(&state, filter);
    }
    let read = state.clone();
    let shown = Memo::new(move || {
        read.transcript_rows.with(|_| ());
        let picked = (index == 0).then(|| read.selected.get()).flatten();
        let store = read.store.borrow();
        let session = store.active_session()?;
        let mark = match index {
            1 => store.fs_rev(),
            _ => calls_mark(&store, session),
        };
        Some((session.id.clone(), mark, picked))
    });
    let content = for_each(
        move || vec![shown.get()],
        Clone::clone,
        move |_| {
            let store = state.store.borrow();
            let Some(session) = store.active_session() else {
                return empty(EmptyKind::NoSession, "panel-right").into_any();
            };
            match index {
                0 => changes_body(&state, session, &store),
                1 => files_body(&state, session, &store),
                3 => terminal_body(&state, session, &store),
                _ => fetched_body(session),
            }
        },
    )
    .column()
    .width(pct(100.0));
    scroll(content).grow(1.0).min_height(px(0.0)).into_any()
}
