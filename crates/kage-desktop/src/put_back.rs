//! Which edits a restore or a rewind of files put back.

use std::path::Path;

use kage_client::{Session, State, ToolCallItem, TranscriptItem};

use crate::ui::workbench::{change_path, made_edits};

/// The edits whose files `/restore` or a rewind put back in this window, so
/// they no longer count as changes. The transcript does not tell, so a
/// session loaded again lists them.
#[derive(Debug, Default)]
pub(crate) struct PutBack {
    /// One list of call ids for each time files of a session were put back,
    /// the last one at the end. A list can be empty, because `/redo` takes
    /// that one back as well.
    times: Vec<(String, Vec<String>)>,
}

/// An edit that still counts as a change.
#[derive(Debug)]
pub(crate) struct MadeEdit {
    call: String,
    path: String,
}

impl MadeEdit {
    fn is_of(&self, files: &[String]) -> bool {
        let path = Path::new(&self.path);
        files.iter().any(|file| path.ends_with(file))
    }
}

impl PutBack {
    /// Whether the edit call `id` was put back.
    pub(crate) fn has(&self, id: &str) -> bool {
        self.times
            .iter()
            .any(|(_, calls)| calls.iter().any(|call| call == id))
    }

    /// Keeps that `/restore` wrote `files` of `session`, which are those of
    /// its newest turn with edits that still count.
    pub(crate) fn restored(&mut self, state: &State, session: &Session, files: &[String]) {
        let mut edits = Vec::new();
        for item in session.items.iter().rev() {
            if matches!(item, TranscriptItem::User { steered: false, .. }) && !edits.is_empty() {
                break;
            }
            let made = self.edits(state, session, std::slice::from_ref(item));
            edits.extend(made.into_iter().filter(|edit| edit.is_of(files)));
        }
        self.rewound(&session.id, edits, files);
    }

    /// Keeps that the `files` of `edits`, made in `session`, were put back
    /// at once.
    pub(crate) fn rewound(&mut self, session: &str, edits: Vec<MadeEdit>, files: &[String]) {
        let edits = edits.into_iter().filter(|edit| edit.is_of(files));
        let calls = edits.map(|edit| edit.call).collect();
        self.times.push((session.to_owned(), calls));
    }

    /// Forgets the last time files of `session` were put back, which `/redo`
    /// took back.
    pub(crate) fn redone(&mut self, session: &str) {
        let last = self.times.iter().rposition(|(id, _)| id == session);
        if let Some(last) = last {
            self.times.remove(last);
        }
    }

    /// The edits in `items` of `session` that still count, by the agent and
    /// the children its calls started.
    pub(crate) fn edits(
        &self,
        state: &State,
        session: &Session,
        items: &[TranscriptItem],
    ) -> Vec<MadeEdit> {
        let started = |call: &ToolCallItem| {
            session
                .agents
                .iter()
                .filter(|(_, agent)| agent.tool_call_id.as_ref() == Some(&call.tool_call_id))
                .filter_map(|(id, _)| state.session(id))
                .collect::<Vec<_>>()
        };
        let children = items
            .iter()
            .filter_map(|item| match item {
                TranscriptItem::ToolCall(call) => Some(started(call)),
                _ => None,
            })
            .flatten();
        made_edits(items)
            .chain(children.flat_map(|child| made_edits(&child.items)))
            .filter(|call| !self.has(&call.tool_call_id))
            .map(|call| MadeEdit {
                call: call.tool_call_id.clone(),
                path: change_path(call),
            })
            .collect()
    }
}
