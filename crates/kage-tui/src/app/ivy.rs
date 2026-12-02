//! The modal file picker and its key dispatch.

use std::path::{Path, PathBuf};
use std::process::Command;

use ratatui::crossterm::event::KeyEvent;

use super::*;
use crate::overlay::completion::file_entries;
use crate::overlay::ivy::{
    Action as IvyAction, Candidate, CandidateId, CandidateKind, CandidatePayload, IvyOutcome,
    IvyPanel, PreviewSpec, actions_for,
};
use crate::overlay::widget::OverlayWidget;

impl App {
    /// Open the modal file picker over the working directory.
    ///
    /// Reopening an existing panel keeps its query and selection.
    pub(crate) fn open_ivy_file_picker(&mut self) {
        let Some(workdir) = self.completion_workdir.clone() else {
            self.push_error("ivy: no working directory");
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
        match self.ivy.as_mut() {
            Some(panel) => {
                panel.set_candidates(candidates);
                panel.open();
            }
            None => {
                self.ivy = Some(IvyPanel::new("files", candidates).with_multi_select(true));
            }
        }
    }

    /// Whether the file picker is open.
    pub(crate) fn ivy_open(&self) -> bool {
        self.ivy.as_ref().is_some_and(IvyPanel::is_open)
    }

    /// Route one key to the open file picker. Returns `None` because
    /// the panel owns every key it receives.
    pub(crate) fn dispatch_ivy_key(&mut self, key: KeyEvent) -> Option<AppExit> {
        let outcome = match self.ivy.as_mut() {
            Some(panel) => panel.handle_key(key),
            None => return None,
        };
        match outcome {
            IvyOutcome::Stay => {}
            IvyOutcome::Close => self.close_ivy(),
            IvyOutcome::Accept(candidates) => self.accept_ivy(&candidates),
            IvyOutcome::Action { action, candidate } => {
                self.run_ivy_action(action, *candidate);
            }
        }
        None
    }

    /// Route a bracketed paste to the open file picker.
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

    /// Advance the preview loader for the open file picker. Returns
    /// whether the visible state changed.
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

    /// Close the inline band, keeping its query and selection.
    pub(crate) fn close_ivy(&mut self) {
        if let Some(panel) = self.ivy.as_mut() {
            panel.close();
        }
    }

    fn accept_ivy(&mut self, candidates: &[Candidate]) {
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
            self.pending_ivy_action = Some((action, candidate));
            self.plugin_overlay = Some(Box::new(crate::overlay::ConfirmOverlay::new(
                "confirm action",
                format!("Run {}? This cannot be undone.", action.label()),
            )));
            return;
        }
        self.perform_ivy_action(action, &candidate);
    }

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
                self.notify("copied to clipboard");
            }
            IvyAction::CopySessionId => {
                let id = Path::new(&value)
                    .file_stem()
                    .map_or_else(|| value.clone(), |stem| stem.to_string_lossy().into_owned());
                self.close_ivy();
                App::copy_to_clipboard(&id);
                self.notify("copied session id");
            }
            IvyAction::CopyBlockText => {
                self.close_ivy();
                App::copy_to_clipboard(&value);
                self.notify("copied block text");
            }
            IvyAction::OpenFile => {
                self.close_ivy();
                if !open_path(Path::new(&value), false) {
                    self.notify("could not open the file");
                }
            }
            IvyAction::RevealFile => {
                self.close_ivy();
                if !open_path(Path::new(&value), true) {
                    self.notify("could not reveal the file");
                }
            }
            IvyAction::ResumeSession => {
                self.close_ivy();
                let _ = self.send_request(RunRequest::ResumeSession(PathBuf::from(value)));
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
                let _ = self.send_request(RunRequest::Rewind { at: value });
            }
            IvyAction::SwitchModel => {
                self.close_ivy();
                let _ = self.send_request(RunRequest::SwitchModel(value));
            }
            _ => self.notify(format!("{} is not available here", action.label())),
        }
    }
}

fn candidate_value(candidate: &Candidate) -> String {
    match &candidate.payload {
        CandidatePayload::Path(path) | CandidatePayload::Session(path) => {
            path.to_string_lossy().into_owned()
        }
        CandidatePayload::Text(text) => text.clone(),
        CandidatePayload::Index(index) => index.to_string(),
    }
}

fn open_path(path: &Path, reveal: bool) -> bool {
    match open_command(path, reveal).spawn() {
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
