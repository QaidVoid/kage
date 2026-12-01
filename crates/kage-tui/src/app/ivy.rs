//! The modal file picker and its key dispatch.

use std::path::PathBuf;

use ratatui::crossterm::event::KeyEvent;

use super::*;
use crate::overlay::completion::file_entries;
use crate::overlay::ivy::{Candidate, CandidateId, CandidateKind, CandidatePayload, IvyPanel};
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
                let suffix = if is_dir { "/" } else { "" };
                let path = format!("{path}{suffix}");
                Candidate {
                    id: CandidateId(u64::try_from(index).unwrap_or(u64::MAX)),
                    kind: CandidateKind::File,
                    label: path.clone(),
                    detail: Some(if is_dir { "dir" } else { "file" }.to_owned()),
                    right: None,
                    group: None,
                    badge: None,
                    preview: None,
                    actions: Vec::new(),
                    disabled: None,
                    payload: CandidatePayload::Path(PathBuf::from(&path)),
                    range: None,
                }
            })
            .collect();
        match self.ivy.as_mut() {
            Some(panel) => {
                panel.set_candidates(candidates);
                panel.open();
            }
            None => self.ivy = Some(IvyPanel::new("files", candidates)),
        }
    }

    /// Whether the file picker is open.
    pub(crate) fn ivy_open(&self) -> bool {
        self.ivy.as_ref().is_some_and(IvyPanel::is_open)
    }

    /// Route one key to the open file picker. Returns `None` because
    /// the panel owns every key it receives.
    pub(crate) fn dispatch_ivy_key(&mut self, key: KeyEvent) -> Option<AppExit> {
        let action = match self.ivy.as_mut() {
            Some(panel) => panel.handle_key(key),
            None => return None,
        };
        match action {
            OverlayAction::Resolve(value) => {
                if let Some(panel) = self.ivy.as_mut() {
                    panel.close();
                }
                if self.focused_read_only() {
                    self.notify_read_only_prompt();
                    return None;
                }
                if let Some(text) = value.as_str() {
                    let cursor = self.input.cursor();
                    self.input.splice(cursor, cursor, text);
                }
                self.refresh_input_completion();
            }
            OverlayAction::Close => {
                if let Some(panel) = self.ivy.as_mut() {
                    panel.close();
                }
            }
            OverlayAction::Stay | OverlayAction::PropagateKey => {}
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
}
