//! The inline band and its key dispatch.

use kage_core::permissions::PermissionMode;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use ratatui::crossterm::event::KeyEvent;

use super::*;
use crate::overlay::completion::{FILE_RESULT_CAP, file_entries};
use crate::overlay::ivy::{
    Action as IvyAction, Candidate, CandidateId, CandidateKind, CandidatePayload, IvyOutcome,
    IvyPanel, PreviewSpec, actions_for,
};
use crate::overlay::widget::OverlayWidget;

impl App {
    /// Open the inline file picker over the working directory.
    ///
    /// Reopening an existing panel keeps its query and selection.
    pub(crate) fn open_ivy_file_picker(&mut self) {
        let Some(workdir) = self.completion_workdir.clone() else {
            self.push_error("There is no working directory to list files from.");
            return;
        };
        let candidates = file_entries(&workdir)
            .into_iter()
            .enumerate()
            .map(|(index, (path, is_dir))| {
                let absolute = workdir.join(&path);
                let suffix = if is_dir { "/" } else { "" };
                let label = format!("{path}{suffix}");
                Candidate {
                    id: CandidateId(u64::try_from(index).unwrap_or(u64::MAX)),
                    kind: CandidateKind::File,
                    label,
                    detail: Some(if is_dir { "dir" } else { "file" }.to_owned()),
                    right: None,
                    group: None,
                    badge: None,
                    preview: (!is_dir).then_some(PreviewSpec::File(absolute)),
                    actions: actions_for(CandidateKind::File),
                    disabled: None,
                    payload: CandidatePayload::Path(PathBuf::from(format!("{path}{suffix}"))),
                    range: None,
                }
            })
            .collect();
        match (self.ivy_surface, self.ivy.as_mut()) {
            (Some(IvySurface::File), Some(panel)) => {
                panel.set_preserve_order(false);
                panel.set_multi_select(true);
                panel.set_result_cap(Some(FILE_RESULT_CAP));
                panel.set_candidates(candidates);
                panel.open();
            }
            _ => {
                self.ivy = Some(
                    IvyPanel::new("Files", candidates)
                        .with_multi_select(true)
                        .with_result_cap(Some(FILE_RESULT_CAP)),
                );
            }
        }
        self.ivy_surface = Some(IvySurface::File);
    }

    /// Open the band on a freshly built candidate list, reusing a
    /// panel already opened for the same surface. Returns whether an
    /// existing panel was reused.
    pub(crate) fn open_ivy_surface(
        &mut self,
        surface: IvySurface,
        source: &str,
        candidates: Vec<Candidate>,
    ) -> bool {
        if self.ivy_surface == Some(surface)
            && let Some(panel) = self.ivy.as_mut()
        {
            panel.set_source(source);
            panel.set_preserve_order(true);
            panel.set_multi_select(surface == IvySurface::File);
            panel.set_candidates(candidates);
            panel.open();
            return true;
        }
        let mut panel = IvyPanel::new(source, candidates).with_preserve_order(true);
        if surface == IvySurface::File {
            panel = panel.with_multi_select(true);
        }
        self.ivy = Some(panel);
        self.ivy_surface = Some(surface);
        false
    }

    /// Whether the inline band is open.
    pub(crate) fn ivy_open(&self) -> bool {
        self.ivy.as_ref().is_some_and(IvyPanel::is_open)
    }

    /// Route one key to the open band. The panel owns every
    /// key it receives, so only a picked `/quit` returns an exit.
    pub(crate) fn dispatch_ivy_key(&mut self, key: KeyEvent) -> Option<AppExit> {
        use ratatui::crossterm::event::{KeyCode, KeyModifiers};
        if self.ivy_surface == Some(IvySurface::Session)
            && key.modifiers.contains(KeyModifiers::CONTROL)
            && matches!(key.code, KeyCode::Char('a'))
        {
            self.session_scope_all = !self.session_scope_all;
            self.open_session_picker(true);
            return None;
        }
        let outcome = match self.ivy.as_mut() {
            Some(panel) => panel.handle_key(key),
            None => return None,
        };
        match outcome {
            IvyOutcome::Stay => {}
            IvyOutcome::Close => self.close_ivy(),
            IvyOutcome::Accept(candidates) if self.ivy_surface == Some(IvySurface::Command) => {
                return candidates.first().and_then(|row| self.run_palette_row(row));
            }
            IvyOutcome::Accept(candidates) => self.accept_ivy(&candidates),
            IvyOutcome::Action {
                action: IvyAction::RunCommand,
                candidate,
            } => return self.run_palette_row(&candidate),
            IvyOutcome::Action { action, candidate } => {
                self.run_ivy_action(action, *candidate);
            }
        }
        None
    }

    /// Route a bracketed paste to the open band.
    pub(crate) fn paste_into_ivy(&mut self, text: &str) -> bool {
        let Some(panel) = self.ivy.as_mut() else {
            return false;
        };
        if !panel.is_open() {
            return false;
        }
        panel.handle_paste(text);
        true
    }

    /// Advance the preview loader for the open band. Returns whether
    /// the visible state changed.
    pub(crate) fn tick_ivy_preview(&mut self, now: std::time::Instant) -> bool {
        match self.ivy.as_mut() {
            Some(panel) if panel.is_open() => panel.preview_tick(now),
            _ => false,
        }
    }

    /// The instant the next preview should start, if one waits.
    pub(crate) fn ivy_preview_deadline(&self) -> Option<std::time::Instant> {
        let panel = self.ivy.as_ref()?;
        if panel.is_open() {
            panel.preview_deadline()
        } else {
            None
        }
    }

    /// Close the inline band, keeping its query, selection, and
    /// surface so reopening the same surface restores them.
    pub(crate) fn close_ivy(&mut self) {
        if let Some(panel) = self.ivy.as_mut() {
            panel.close();
        }
    }

    fn accept_ivy(&mut self, candidates: &[Candidate]) {
        if self.ivy_surface == Some(IvySurface::Usage) {
            self.close_ivy();
            return;
        }
        if self.ivy_surface == Some(IvySurface::Session) {
            self.close_ivy();
            if let Some(candidate) = candidates.first() {
                self.open_session(RunRequest::ResumeSession(PathBuf::from(candidate_value(
                    candidate,
                ))));
            }
            return;
        }
        self.close_ivy();
        if self.focused_read_only() {
            self.notify_read_only_prompt();
            return;
        }
        let text = candidates
            .iter()
            .map(candidate_value)
            .collect::<Vec<_>>()
            .join(" ");
        self.insert_ivy_text(&text);
    }

    fn insert_ivy_text(&mut self, text: &str) {
        let cursor = self.input.cursor();
        self.input.splice(cursor, cursor, text);
        self.refresh_input_completion();
    }

    fn run_ivy_action(&mut self, action: IvyAction, candidate: Candidate) {
        if action.is_destructive() {
            self.close_ivy();
            let question = format!(
                "Run {} on `{}`? This cannot be undone.",
                action.label(),
                candidate.label.trim()
            );
            self.pending_ivy_action = Some((action, candidate));
            self.plugin_overlay = Some(Box::new(crate::overlay::ConfirmOverlay::new(
                "confirm action",
                question,
            )));
            return;
        }
        self.perform_ivy_action(action, &candidate);
    }

    #[expect(clippy::too_many_lines, reason = "one match over the band actions")]
    pub(crate) fn perform_ivy_action(&mut self, action: IvyAction, candidate: &Candidate) {
        let value = candidate_value(candidate);
        match action {
            IvyAction::Accept => self.accept_ivy(std::slice::from_ref(candidate)),
            IvyAction::InsertBasename => {
                let basename = Path::new(&value)
                    .file_name()
                    .map_or_else(|| value.clone(), |name| name.to_string_lossy().into_owned());
                self.close_ivy();
                if self.focused_read_only() {
                    self.notify_read_only_prompt();
                    return;
                }
                self.insert_ivy_text(&basename);
            }
            IvyAction::CopyPath | IvyAction::CopyServerName | IvyAction::CopyAgentId => {
                self.close_ivy();
                App::copy_to_clipboard(&value);
                self.notify("Copied to the clipboard");
            }
            IvyAction::CopySessionId => {
                let id = Path::new(&value)
                    .file_stem()
                    .map_or_else(|| value.clone(), |stem| stem.to_string_lossy().into_owned());
                self.close_ivy();
                App::copy_to_clipboard(&id);
                self.notify("Copied the session ID");
            }
            IvyAction::CopyBlockText => {
                self.close_ivy();
                if let Ok(index) = value.parse::<usize>() {
                    self.copy_block_raw(index);
                } else {
                    self.notify("Could not copy the text.");
                }
            }
            IvyAction::OpenFile => {
                self.close_ivy();
                if !open_path(Path::new(&value), false) {
                    self.notify("Could not open the file.");
                }
            }
            IvyAction::RevealFile => {
                self.close_ivy();
                if !open_path(Path::new(&value), true) {
                    self.notify("Could not show the file in its folder.");
                }
            }
            IvyAction::ResumeSession => {
                self.close_ivy();
                self.open_session(RunRequest::ResumeSession(PathBuf::from(value)));
            }
            IvyAction::ForkSession => {
                self.close_ivy();
                let _ = self.send_request(RunRequest::ForkSessionFile(PathBuf::from(value)));
            }
            IvyAction::DeleteSession => {
                self.close_ivy();
                let _ = self.send_request(RunRequest::DeleteSession(PathBuf::from(value)));
            }
            IvyAction::RewindEntry => {
                self.close_ivy();
                self.choose_rewind(&value);
            }
            IvyAction::ChooseRewind => {
                self.close_ivy();
                let choices = std::mem::take(&mut self.rewind_choices);
                let chosen = value.parse().ok().and_then(|row: usize| choices.get(row));
                if let Some(request) = chosen {
                    let _ = self.send_request(request.clone());
                }
            }
            IvyAction::SwitchModel => {
                self.close_ivy();
                let _ = self.send_request(RunRequest::SwitchModel(value));
            }
            IvyAction::UsePrompt => {
                self.close_ivy();
                self.input.use_history(value);
                self.refresh_input_completion();
            }
            IvyAction::FocusJump => {
                self.close_ivy();
                if let Ok(index) = value.parse::<usize>() {
                    lock(&self.buffer).set_focus(Some(index));
                }
            }
            IvyAction::RestartMcp => {
                self.close_ivy();
                let needs_login = self.mcp_servers.iter().any(|server| {
                    server.name == value
                        && server.status == kage_core::protocol::McpServerStatus::NeedsAuth
                });
                if needs_login {
                    self.mcp_login(&value);
                } else {
                    let _ = self.send_request(RunRequest::RestartMcp(value));
                }
            }
            IvyAction::SetMode => {
                self.close_ivy();
                let _ = self.send_request(RunRequest::SetModeValue { value });
            }
            IvyAction::SetPermission => {
                self.close_ivy();
                if let Ok(mode) = PermissionMode::parse(&value) {
                    self.set_permission_mode(mode);
                }
            }
            IvyAction::SetTheme => {
                self.close_ivy();
                self.apply_settings(&serde_json::json!({ "theme": value }));
            }
            IvyAction::RunCommand => {
                self.run_palette_row(candidate);
            }
            IvyAction::InsertCommand => {
                self.close_ivy();
                if self.focused_read_only() {
                    self.notify_read_only_prompt();
                    return;
                }
                self.insert_ivy_text(&format!("/{value} "));
            }
            IvyAction::OpenAgent => {
                self.close_ivy();
                match self.listed_session(&value) {
                    Some(session) if Some(session) == self.active_session => self.set_focus(None),
                    Some(session) => self.focus_agent(session),
                    None => self.notify("That agent is no longer listed."),
                }
            }
            IvyAction::StopAgent => {
                if let Some(session) = self.listed_session(&value) {
                    let session = (Some(session) != self.active_session).then_some(session);
                    let _ = self.send_request(RunRequest::Cancel { session });
                }
            }
            IvyAction::StopAllAgents => {
                let live: Vec<_> = self
                    .agents_list_rows()
                    .into_iter()
                    .filter(|row| row.state.is_live())
                    .filter_map(|row| row.session)
                    .collect();
                for session in live {
                    let _ = self.send_request(RunRequest::Cancel {
                        session: Some(session),
                    });
                }
            }
            IvyAction::ShowMcpStatus
            | IvyAction::ShowModel
            | IvyAction::ShowMode
            | IvyAction::ShowPermission
            | IvyAction::ShowEntry => {
                let detail = candidate
                    .detail
                    .clone()
                    .unwrap_or_else(|| candidate.label.clone());
                self.notify(detail);
            }
        }
    }
}

impl App {
    /// The session an agents-list row names by its id: the main session
    /// or an agent under it.
    fn listed_session(&self, id: &str) -> Option<kage_core::SessionId> {
        let main = self.active_session?;
        if main.to_string() == id {
            return Some(main);
        }
        self.agents
            .under(main)
            .into_iter()
            .map(|(_, node)| node.session)
            .find(|session| session.to_string() == id)
    }
}

pub(crate) fn candidate_value(candidate: &Candidate) -> String {
    match &candidate.payload {
        CandidatePayload::Path(path) | CandidatePayload::Session(path) => {
            path.to_string_lossy().into_owned()
        }
        CandidatePayload::Text(text) | CandidatePayload::Action(text) => text.clone(),
        CandidatePayload::Index(index) => index.to_string(),
    }
}

fn open_path(path: &Path, reveal: bool) -> bool {
    let spawned = open_command(path, reveal)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn();
    match spawned {
        Ok(mut child) => {
            std::thread::spawn(move || {
                let _ = child.wait();
            });
            true
        }
        Err(_) => false,
    }
}

fn open_command(path: &Path, reveal: bool) -> Command {
    #[cfg(target_os = "macos")]
    {
        let mut command = Command::new("open");
        if reveal {
            command.arg("-R");
        }
        command.arg(path);
        command
    }
    #[cfg(target_os = "windows")]
    {
        let mut command = Command::new("explorer");
        if reveal {
            let mut argument = std::ffi::OsString::from("/select,");
            argument.push(path);
            command.arg(argument);
        } else {
            command.arg(path);
        }
        command
    }
    #[cfg(all(unix, not(target_os = "macos")))]
    {
        let target = if reveal {
            path.parent().unwrap_or(path)
        } else {
            path
        };
        let mut command = Command::new("xdg-open");
        command.arg(target);
        command
    }
}
