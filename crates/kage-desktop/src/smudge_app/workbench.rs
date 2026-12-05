//! The workbench tab bodies built from smudge widgets.
//!
//! The tab strip and the shared signals live in [`super::controls`]. This
//! module turns the store's session into the five panes: changes folded
//! onto their paths, the workdir listing, the announced subagents, the
//! shell calls and the fetched pages. Pure helpers do the extraction, so
//! a headless test can check a pane's rows without a window.
//!
//! The panes read the signals the bridge refreshes after each event; a
//! press borrows the store for one call and writes back to the signals,
//! so no borrow survives a frame.

use std::rc::Rc;

use kage_client::wire::{
    DiffContent, FsEntry, FsKind, FsListResult, SessionConfigKind, SubagentState, ToolCallContent,
    ToolCallStatus, ToolKind,
};
use kage_client::{Session, Subagent, ToolCallItem, TranscriptItem};
use smudge::markdown::diff_view;
use smudge::prelude::*;

use super::bridge::WorkbenchHandles;
#[cfg(not(target_arch = "wasm32"))]
use super::images;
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
            Self::NoFetches => "Pages the agent fetches show up here as reader text.",
        }
    }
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

/// What a file change row reports, collected from one tool call.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ChangeEntry {
    /// The tool call the entry came from, so the pane can fold its diff.
    pub call_id: String,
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

/// Counts one diff's added and deleted lines. A diff whose old text is
/// absent is a new file, so every line in it is an addition.
fn diff_counts(content: &DiffContent) -> (usize, usize) {
    let add = content
        .new_text
        .lines()
        .filter(|line| !line.is_empty())
        .count();
    let del = content
        .old_text
        .as_ref()
        .map_or(0, |old| old.lines().filter(|line| !line.is_empty()).count());
    (add, del)
}

/// The changed files the transcript holds: the edit, delete and move
/// calls, in transcript order, folded onto their paths.
#[must_use]
pub fn change_entries(items: &[TranscriptItem]) -> Vec<ChangeEntry> {
    let mut out: Vec<ChangeEntry> = Vec::new();
    for item in items {
        let TranscriptItem::ToolCall(call) = item else {
            continue;
        };
        if !matches!(
            call.kind,
            ToolKind::Edit | ToolKind::Delete | ToolKind::Move
        ) {
            continue;
        }
        let (add, del) = call
            .content
            .iter()
            .filter_map(|content| match content {
                ToolCallContent::Diff(diff) => Some(diff_counts(diff)),
                _ => None,
            })
            .fold((0, 0), |(a, d), (add, del)| (a + add, d + del));
        let path = change_path(call);
        if let Some(entry) = out.iter_mut().find(|entry| entry.path == path) {
            entry.add += add;
            entry.del += del;
            continue;
        }
        let created = call.content.iter().any(
            |content| matches!(content, ToolCallContent::Diff(diff) if diff.old_text.is_none()),
        );
        out.push(ChangeEntry {
            call_id: call.tool_call_id.clone(),
            path,
            add,
            del,
            created,
            by: None,
        });
    }
    out
}

/// The changes of `session` and of the children it announced, in that
/// order. A path two of them touched keeps its first author and sums the
/// lines.
#[must_use]
pub fn session_changes(store: &Store, session: &Session) -> Vec<ChangeEntry> {
    let mut out = change_entries(&session.items);
    for (id, agent) in &session.agents {
        let Some(child) = store.state().session(id) else {
            continue;
        };
        for mut entry in change_entries(&child.items) {
            if let Some(known) = out.iter_mut().find(|known| known.path == entry.path) {
                known.add += entry.add;
                known.del += entry.del;
                continue;
            }
            entry.by = agent.name.clone();
            out.push(entry);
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
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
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

/// One row of the agents pane, collected from a subagent announcement.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AgentRow {
    /// The child session id the Open button loads.
    pub id: String,
    /// The agent's name, or `agent` when unnamed.
    pub name: String,
    /// The task the model wrote for it.
    pub task: String,
    /// Where it stands.
    pub phase: AgentPhase,
    /// The token total the child reported, when it did.
    pub tokens: Option<u64>,
}

/// The subagents `session` announced, in id order.
#[must_use]
pub fn agent_rows(session: &Session) -> Vec<AgentRow> {
    session
        .agents
        .iter()
        .map(|(id, agent)| AgentRow {
            id: id.clone(),
            name: agent.name.clone().unwrap_or_else(|| "agent".to_owned()),
            task: agent.task.clone().unwrap_or_default(),
            phase: AgentPhase::of(agent),
            tokens: agent
                .usage
                .as_ref()
                .map(|usage| usage.input + usage.output)
                .filter(|total| *total > 0),
        })
        .collect()
}

/// One line of the terminal pane: the command and the output text.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TerminalLine {
    /// The command the call ran, trimmed.
    pub command: String,
    /// The output text the call streamed, without framing.
    pub output: String,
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
    let mut out = Vec::new();
    for item in items {
        let TranscriptItem::ToolCall(call) = item else {
            continue;
        };
        if call.kind != ToolKind::Execute {
            continue;
        }
        let command = call
            .input
            .as_ref()
            .and_then(|input| input.get("command"))
            .and_then(serde_json::Value::as_str)
            .unwrap_or(&call.title)
            .trim()
            .to_owned();
        let text = call.text();
        let (body, framed_exit) = shell_text(&text);
        let (output, hidden) = tail(body);
        let output = if hidden > 0 {
            format!("\u{2026} {hidden} earlier lines\n{output}")
        } else {
            output
        };
        let exit = call
            .raw_output
            .as_ref()
            .and_then(|value| {
                value
                    .get("exitCode")
                    .or_else(|| value.get("exit_code"))
                    .and_then(serde_json::Value::as_i64)
            })
            .or(framed_exit);
        let phase = match call.status {
            ToolCallStatus::Pending | ToolCallStatus::InProgress => "Running",
            ToolCallStatus::Failed => "Failed",
            ToolCallStatus::Completed if exit.is_some_and(|code| code != 0) => "Failed",
            ToolCallStatus::Completed | ToolCallStatus::Unknown => "Done",
        };
        out.push(TerminalLine {
            command,
            output,
            exit,
            phase,
        });
    }
    out
}

/// One fetched page's facts, collected from the transcript.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FetchEntry {
    /// The URL the call fetched, as its title carries it.
    pub url: String,
    /// The reader text the call streamed, if any.
    pub text: String,
}

/// The remote fetches the transcript holds, in transcript order.
#[must_use]
pub fn fetch_entries(items: &[TranscriptItem]) -> Vec<FetchEntry> {
    items
        .iter()
        .filter_map(|item| match item {
            TranscriptItem::ToolCall(call) if call.kind == ToolKind::Fetch => Some(FetchEntry {
                url: call
                    .raw_output
                    .as_ref()
                    .and_then(|output| output.get("url"))
                    .and_then(serde_json::Value::as_str)
                    .map_or_else(|| change_path(call), str::to_owned),
                text: call.text(),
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

/// The diff of one change entry, when the call carries one. The changes
/// pane folds it under its path with smudge's `collapsible`.
fn change_diff(store: &Store, session: &Session, entry: &ChangeEntry) -> Option<(String, String)> {
    let call = find_call(store, session, &entry.call_id)?;
    for content in &call.content {
        let ToolCallContent::Diff(diff) = content else {
            continue;
        };
        let old = diff.old_text.as_deref().unwrap_or("");
        return Some((old.to_owned(), diff.new_text.clone()));
    }
    None
}

/// The tool call `id` of `session` or of a child under it.
fn find_call<'a>(store: &'a Store, session: &'a Session, id: &str) -> Option<&'a ToolCallItem> {
    std::iter::once(session)
        .chain(
            session
                .agents
                .keys()
                .filter_map(|child| store.state().session(child)),
        )
        .find_map(|session| {
            session.items.iter().find_map(|item| match item {
                TranscriptItem::ToolCall(call) if call.tool_call_id == id => Some(call),
                _ => None,
            })
        })
}

/// A plain empty state: one quiet line in the pane's padding.
fn empty(kind: EmptyKind) -> impl IntoElement {
    label(kind.text())
        .text_color(ColorToken::TEXT_MUTED)
        .padding(px(16.0))
}

/// One section heading over a pane's rows.
fn heading(text: String) -> impl IntoElement {
    label(text)
        .weight(FontWeight::SEMI_BOLD)
        .text_color(ColorToken::TEXT_MUTED)
}

/// The changes pane: the changed paths, each folding its diff beneath it.
fn changes_body(state: &WorkbenchHandles, session: &Session, store: &Store) -> AnyElement {
    let entries = session_changes(store, session);
    if entries.is_empty() {
        return empty(EmptyKind::NoChanges).into_any();
    }
    let add: usize = entries.iter().map(|entry| entry.add).sum();
    let del: usize = entries.iter().map(|entry| entry.del).sum();
    let mut list = column().gap(Size {
        width: 0.0,
        height: 4.0,
    });
    list = list.child(heading(format!("{} changed, +{add} -{del}", entries.len())));
    for entry in &entries {
        let key = entry.call_id.clone();
        let fold = RwSignal::new(state.folds.get().contains(&key));
        let mut title = row().gap(Size {
            width: 6.0,
            height: 0.0,
        });
        if entry.created {
            title = title.child(label("new").text_color(ColorToken::ACCENT));
        }
        title = title
            .child(label(entry.path.clone()))
            .child(spacer().grow(1.0))
            .child(
                label(format!("+{} -{}", entry.add, entry.del)).text_color(ColorToken::TEXT_MUTED),
            );
        if let Some(by) = &entry.by {
            title = title.child(label(by.clone()).text_color(ColorToken::TEXT_MUTED));
        }
        let diff = change_diff(store, session, entry);
        let mut card = panel().column().gap(Size {
            width: 0.0,
            height: 4.0,
        });
        // The fold state is owned by the app, so a store refresh that
        // rebuilds this list keeps the rows the user opened.
        let folded = fold.clone();
        let folds = state.folds.clone();
        let fold_key = key.clone();
        card = card.child(collapsible(
            fold,
            panel()
                .row()
                .gap(Size {
                    width: 6.0,
                    height: 0.0,
                })
                .align_items(Align::Center)
                .on_press(move || {
                    folded.update(|open| *open = !*open);
                    folds.update(|set| {
                        if !set.remove(&fold_key.clone()) {
                            set.insert(fold_key.clone());
                        }
                    });
                })
                .child(title),
            move || match &diff {
                Some((old, new)) => diff_view(old, new).into_any(),
                None => label("No diff text reported.")
                    .text_color(ColorToken::TEXT_MUTED)
                    .into_any(),
            },
        ));
        let selected = state.selected.clone();
        let picked = key.clone();
        card = card.child(button("Select").on_press(move || {
            selected.set(Some(picked.clone()));
        }));
        list = list.child(card);
    }
    list.into_any()
}

/// The files pane: a tree of the workdir listing and the folder picker.
fn files_body(state: &WorkbenchHandles, session: &Session, store: &Store) -> AnyElement {
    let id = session.id.clone();
    if state.listing_asked.get().as_deref() != Some(id.as_str()) {
        state.listing_asked.set(Some(id.clone()));
        state.store.borrow_mut().fs_list(".");
    }
    let mut body = column().gap(Size {
        width: 0.0,
        height: 6.0,
    });
    let picker_store = Rc::clone(&state.store);
    let browser_open = state.folder_browser_open.clone();
    body = body.child(
        row()
            .gap(Size {
                width: 8.0,
                height: 0.0,
            })
            .align_items(Align::Center)
            .child(heading("Project files".to_owned()))
            .child(spacer().grow(1.0))
            .child(button("Pick folder").on_press(move || {
                #[cfg(not(target_arch = "wasm32"))]
                {
                    let Some(path) = images::pick_folder() else {
                        browser_open.set(true);
                        return;
                    };
                    picker_store.borrow_mut().set_project(Some(path));
                }
                #[cfg(target_arch = "wasm32")]
                {
                    let _ = &picker_store;
                    browser_open.set(true);
                }
            })),
    );
    let Some(listing) = store.fs_listing(&id) else {
        return body.child(empty(EmptyKind::Listing)).into_any();
    };
    let rows = file_rows(listing);
    if rows.is_empty() {
        return body.child(empty(EmptyKind::NoFiles)).into_any();
    }
    let cards = Rc::clone(&state.store);
    let mut tree = column().gap(Size {
        width: 0.0,
        height: 2.0,
    });
    for row in rows {
        let path = row.path.clone();
        let folder = row.folder;
        let name = file_row_label(&row);
        let depth = row.depth;
        let entry_store = Rc::clone(&cards);
        let on_press = move || {
            let mut store = entry_store.borrow_mut();
            if folder {
                store.fs_list(&path);
            } else {
                store.fs_read(&path);
            }
        };
        tree = tree.child(
            button(name)
                .padding(px(6.0 + depth as f32 * 12.0))
                .on_press(on_press),
        );
    }
    let mut body = body.child(scroll(tree));
    for option in &session.config_options {
        let label_text = format!("{}: {}", option.name, option.current_value);
        let select = Rc::clone(&state.store);
        let key = option.id.clone();
        let mut values = option.options.clone();
        values.sort_by(|left, right| left.name.cmp(&right.name));
        let mut picker = row()
            .gap(Size {
                width: 6.0,
                height: 0.0,
            })
            .align_items(Align::Center)
            .child(label(label_text).text_color(ColorToken::TEXT_MUTED));
        if option.kind == SessionConfigKind::Select {
            for value in values {
                let set = Rc::clone(&select);
                let id = key.clone();
                let chosen = value.value.clone();
                picker = picker.child(button(value.name).on_press(move || {
                    set.borrow_mut().set_option(&id, &chosen);
                }));
            }
        }
        body = body.child(picker);
    }
    if let Some((path, read)) = store.fs_preview(&id) {
        let text = if read.binary {
            "Binary file; not shown.".to_owned()
        } else {
            read.content.clone()
        };
        body = body.child(
            panel()
                .column()
                .gap(Size {
                    width: 0.0,
                    height: 4.0,
                })
                .padding(px(8.0))
                .background(ColorToken::SURFACE)
                .corner_radius(6.0)
                .child(label(path.to_owned()).weight(FontWeight::SEMI_BOLD))
                .child(label(text)),
        );
    }
    body.into_any()
}

/// The agents pane: one row per announced subagent, with its phase,
/// tokens and a button that opens the child session.
fn agents_body(state: &WorkbenchHandles, session: &Session) -> AnyElement {
    let rows = agent_rows(session);
    if rows.is_empty() {
        return empty(EmptyKind::NoAgents).into_any();
    }
    let mut list = column().gap(Size {
        width: 0.0,
        height: 6.0,
    });
    list = list.child(heading(format!("{} agents", rows.len())));
    for agent in rows {
        let meta = match agent.tokens {
            Some(tokens) => format!("{} · {tokens} tok", agent.phase.label()),
            None => agent.phase.label().to_owned(),
        };
        let open = agent.id.clone();
        let store = Rc::clone(&state.store);
        let active = state.active_session.clone();
        let titles = state.session_titles.clone();
        let lines = state.transcript_lines.clone();
        let transcript_rows = state.transcript_rows.clone();
        let welcome = state.welcome_open.clone();
        list = list.child(
            panel()
                .column()
                .gap(Size {
                    width: 0.0,
                    height: 2.0,
                })
                .padding(px(8.0))
                .background(ColorToken::SURFACE)
                .corner_radius(6.0)
                .child(
                    row()
                        .gap(Size {
                            width: 8.0,
                            height: 0.0,
                        })
                        .align_items(Align::Center)
                        .child(label(agent.name.clone()).weight(FontWeight::SEMI_BOLD))
                        .child(spacer().grow(1.0))
                        .child(label(meta).text_color(ColorToken::TEXT_MUTED))
                        .child(button("Open").on_press(move || {
                            {
                                let mut store = store.borrow_mut();
                                store.load_child(&open);
                                store.set_active(&open);
                            }
                            let data = store.borrow();
                            active.set(data.active_id().map(str::to_owned));
                            titles.set(super::bridge::session_titles_from_store(&data));
                            lines.set(super::bridge::transcript_lines_from_store(&data));
                            transcript_rows.set(super::bridge::transcript_rows_from_store(&data));
                            welcome.set(data.active_session().is_none());
                        })),
                )
                .child(label(agent.task).text_color(ColorToken::TEXT_MUTED)),
        );
    }
    scroll(list).into_any()
}

/// The terminal pane: the command and the output text of each shell call.
fn terminal_body(session: &Session) -> AnyElement {
    let lines = terminal_lines(&session.items);
    if lines.is_empty() {
        return empty(EmptyKind::NoTerminal).into_any();
    }
    let mut list = column().gap(Size {
        width: 0.0,
        height: 6.0,
    });
    list = list.child(heading(format!("{} shell calls", lines.len())));
    for line in lines {
        let meta = match line.exit {
            Some(code) => format!("{} · exit {code}", line.phase),
            None => line.phase.to_owned(),
        };
        let mut card = panel()
            .column()
            .gap(Size {
                width: 0.0,
                height: 4.0,
            })
            .padding(px(8.0))
            .background(ColorToken::SURFACE)
            .corner_radius(6.0)
            .child(
                row()
                    .gap(Size {
                        width: 8.0,
                        height: 0.0,
                    })
                    .child(label(line.command.clone()).weight(FontWeight::SEMI_BOLD))
                    .child(spacer().grow(1.0))
                    .child(label(meta).text_color(ColorToken::TEXT_MUTED)),
            );
        if line.output.is_empty() {
            card = card.child(label("(no output)").text_color(ColorToken::TEXT_MUTED));
        } else {
            card = card.child(label(line.output));
        }
        list = list.child(card);
    }
    scroll(list).into_any()
}

/// The fetched pane: one card per page, with its URL and reader text.
fn fetched_body(session: &Session) -> AnyElement {
    let pages = fetch_entries(&session.items);
    if pages.is_empty() {
        return empty(EmptyKind::NoFetches).into_any();
    }
    let mut list = column().gap(Size {
        width: 0.0,
        height: 6.0,
    });
    list = list.child(heading(format!("{} fetched pages", pages.len())));
    for page in pages {
        let mut card = panel()
            .column()
            .gap(Size {
                width: 0.0,
                height: 4.0,
            })
            .padding(px(8.0))
            .background(ColorToken::SURFACE)
            .corner_radius(6.0)
            .child(label(page.url.clone()).weight(FontWeight::SEMI_BOLD));
        for paragraph in fetch_paragraphs(&page.text) {
            card = card.child(label(paragraph));
        }
        list = list.child(card);
    }
    scroll(list).into_any()
}

/// The body of the active workbench tab, read from the store through the
/// signals the bridge refreshes after each event. The store is borrowed
/// only while the body is built; a press borrows it again on its own.
#[must_use]
pub fn workbench_body(state: &WorkbenchHandles) -> AnyElement {
    let tab = state.tab.get().min(super::controls::TABS.len() - 1);
    let store = state.store.borrow();
    let Some(session) = store.active_session() else {
        return empty(EmptyKind::NoSession).into_any();
    };
    match tab {
        0 => changes_body(state, session, &store),
        1 => files_body(state, session, &store),
        2 => agents_body(state, session),
        3 => terminal_body(session),
        _ => fetched_body(session),
    }
}
