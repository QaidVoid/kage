//! Which edits a restore of files put back.

use std::path::Path;

use kage_client::{Session, State, TranscriptItem};

use crate::ui::workbench::{change_path, made_edits};

/// The edits whose files `/restore` put back in this window, so they no
/// longer count as changes. The transcript does not tell, so a session
/// loaded again lists them.
#[derive(Debug, Default)]
pub(crate) struct PutBack {
    /// One list of call ids for each restore of a session, the last one at
    /// the end.
    restores: Vec<(String, Vec<String>)>,
}

impl PutBack {
    /// Whether the edit call `id` was put back.
    pub(crate) fn has(&self, id: &str) -> bool {
        self.restores
            .iter()
            .any(|(_, calls)| calls.iter().any(|call| call == id))
    }

    /// Keeps that a restore of `session` wrote `files`, or that `redo` took
    /// its last one back.
    pub(crate) fn note(&mut self, state: &State, session: &Session, redo: bool, files: &[String]) {
        if redo {
            let last = self.restores.iter().rposition(|(id, _)| *id == session.id);
            if let Some(last) = last {
                self.restores.remove(last);
            }
            return;
        }
        let calls = self.last_turn(state, session, files);
        if !calls.is_empty() {
            self.restores.push((session.id.clone(), calls));
        }
    }

    /// The edits of `files` in the newest turn that made any which still
    /// count, by the agent and the children its calls started.
    fn last_turn(&self, state: &State, session: &Session, files: &[String]) -> Vec<String> {
        let edits = |items: &[TranscriptItem]| -> Vec<String> {
            made_edits(items)
                .filter(|call| !self.has(&call.tool_call_id))
                .filter(|call| {
                    let path = change_path(call);
                    files.iter().any(|file| Path::new(&path).ends_with(file))
                })
                .map(|call| call.tool_call_id.clone())
                .collect()
        };
        let mut calls = Vec::new();
        for item in session.items.iter().rev() {
            match item {
                TranscriptItem::User { steered: false, .. } if !calls.is_empty() => break,
                TranscriptItem::ToolCall(call) => {
                    calls.extend(edits(std::slice::from_ref(item)));
                    for (id, agent) in &session.agents {
                        if agent.tool_call_id.as_ref() == Some(&call.tool_call_id)
                            && let Some(child) = state.session(id)
                        {
                            calls.extend(edits(&child.items));
                        }
                    }
                }
                _ => {}
            }
        }
        calls
    }
}
