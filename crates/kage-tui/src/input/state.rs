//! State accessors, undo/redo, and prompt history.

use super::*;

/// The editor state a key routed through the grammar can change while
/// a read-only view hides the input.
pub(crate) struct EditorSnapshot {
    content: Draft,
    mode: Mode,
    pending: Option<char>,
    pending_op: Option<Operator>,
    pending_count: Option<usize>,
    pending_op_count: Option<usize>,
    pending_replace: Option<usize>,
    visual_anchor: Option<usize>,
    history: Vec<String>,
    history_cursor: Option<usize>,
    history_stash: Option<String>,
}

/// Whether one prompt can carry `text` with `pastes` and `images`.
fn fits_one_message<'a>(
    text: &str,
    pastes: &[Paste],
    images: impl Iterator<Item = &'a crate::image::AttachedImage>,
) -> bool {
    let pastes = pastes
        .iter()
        .filter(|paste| text.contains(&paste.placeholder()))
        .map(|paste| &*paste.text);
    let images = images.filter_map(|image| match &image.source {
        kage_core::MediaSource::Base64 { data } => Some(data.as_str()),
        _ => None,
    });
    kage_client::fits_one_prompt([text].into_iter().chain(pastes).chain(images))
}

impl EditorSnapshot {
    /// The draft content taken with the snapshot. A key that changes
    /// focus files it under the view it came from, leaving the view
    /// now on screen with the fresh transient state `swap_draft` gave
    /// it.
    pub(crate) fn into_content(self) -> Draft {
        self.content
    }
}

impl InputState {
    /// Construct a state in [`Mode::Insert`] with an empty prompt.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Force the mode to [`Mode::Normal`] without emitting any
    /// [`InputAction`]. Used by tests that need to start in Normal.
    #[cfg(test)]
    pub(crate) fn force_normal(&mut self) {
        self.mode = Mode::Normal;
    }

    /// Current editing mode.
    #[must_use]
    pub fn mode(&self) -> Mode {
        self.mode
    }

    /// Record whether a sent prompt waits in the engine queue. While
    /// one does, `Up` on the draft's top row asks for it back
    /// ([`InputAction::RecallPrompt`]) instead of walking the history.
    pub fn set_recallable(&mut self, on: bool) {
        self.recallable = on;
    }

    /// Switch between vim-modal and non-modal (modeless) editing.
    /// Turning modeless on snaps the editor into the insert-like
    /// state and keeps it there; `Esc` then interrupts the turn
    /// (idle, a second `esc` opens the rewind picker) rather than
    /// entering Normal. Live-applicable from the settings
    /// dialog.
    pub fn set_modeless(&mut self, on: bool) {
        self.modeless = on;
        if on {
            self.mode = Mode::Insert;
        }
    }

    /// Whether the grammar is waiting for the rest of a command: a
    /// `g` or `z` prefix, an operator, the character after `r`, or
    /// post-operator count digits. The host then passes the next key
    /// straight to [`Self::handle_key`] instead of looking it up as a
    /// keymap.
    #[must_use]
    pub fn is_pending(&self) -> bool {
        self.pending.is_some()
            || self.pending_op.is_some()
            || self.pending_replace.is_some()
            || self.pending_op_count.is_some()
    }

    /// Whether the editor is in non-modal mode.
    #[must_use]
    pub fn is_modeless(&self) -> bool {
        self.modeless
    }

    /// Whether shell-escape mode is armed (`!` typed on an empty
    /// prompt). The next submit runs as a shell command.
    #[must_use]
    pub fn shell_armed(&self) -> bool {
        self.content.shell
    }

    /// Put a shell command that never reached the worker back into the
    /// prompt and re-arm the shell escape so the next submit runs it.
    pub(crate) fn restore_shell_command(&mut self, command: &str) {
        self.splice(0, 0, command);
        self.content.shell = true;
    }

    /// Current prompt-input text.
    #[must_use]
    pub fn text(&self) -> &str {
        &self.content.text
    }

    /// Queue an image and drop an editable `[{IMAGE_MARK_SENTINEL}image
    /// #N ...]` chip into the prompt at the cursor. The chip is text
    /// branded with a zero-width sentinel, so typed `[image #N]`
    /// lookalikes are never mistaken for it. Deleting the chip
    /// (backspace / edit) removes the image, and the reconcile on
    /// submit drops any image whose chip is gone.
    pub fn attach_image(&mut self, image: crate::image::AttachedImage) {
        let id = self.content.next_image_id;
        self.content.next_image_id = self.content.next_image_id.wrapping_add(1);
        let marker = format!("[{IMAGE_MARK_SENTINEL}image #{id} {}] ", image.summary());
        self.cut_selection();
        self.content.text.insert_str(self.content.cursor, &marker);
        self.content.cursor += marker.len();
        self.content.attached.push((id, image));
        self.content.undo_dirty = true;
    }

    /// Whether `image` still goes along with the draft in one message.
    pub(crate) fn has_room_for(&self, image: &crate::image::AttachedImage) -> bool {
        let text = &self.content.text;
        let shown = image_marker_ids(text);
        let attached = self.content.attached.iter();
        let images = attached
            .filter(|(id, _)| shown.contains(id))
            .map(|(_, image)| image)
            .chain([image]);
        fits_one_message(text, &self.content.pastes, images)
    }

    /// Whether `text`, just taken with [`Self::take_prompt`], goes in one
    /// message with the pastes and images that wait to be taken.
    pub(crate) fn taken_fits(&self, text: &str) -> bool {
        let images = self.content.attached.iter().map(|(_, image)| image);
        fits_one_message(text, &self.content.pastes, images)
    }

    /// Queued images still referenced by a chip in the prompt.
    #[must_use]
    pub fn attached(&self) -> &[(u32, crate::image::AttachedImage)] {
        &self.content.attached
    }

    /// Take every queued image and clear the queue. This does NOT
    /// reconcile against the prompt text: dropping the images whose
    /// chips the user deleted is [`Self::take_draft`]'s job and must
    /// run first (the host calls it on submit).
    pub fn take_attached(&mut self) -> Vec<crate::image::AttachedImage> {
        std::mem::take(&mut self.content.attached)
            .into_iter()
            .map(|(_, img)| img)
            .collect()
    }

    /// Clone the editor state a key can change: the whole draft with
    /// its undo and redo history, collapsed pastes, and attached
    /// images, plus the grammar's transient mode, pending commands,
    /// selection anchor, and prompt history. Used to put a read-only
    /// view's hidden editor back exactly as it was.
    pub(crate) fn snapshot_editor(&self) -> EditorSnapshot {
        EditorSnapshot {
            content: self.content.clone(),
            mode: self.mode,
            pending: self.pending,
            pending_op: self.pending_op,
            pending_count: self.pending_count,
            pending_op_count: self.pending_op_count,
            pending_replace: self.pending_replace,
            visual_anchor: self.visual_anchor,
            history: self.history.clone(),
            history_cursor: self.history_cursor,
            history_stash: self.history_stash.clone(),
        }
    }

    /// Put back an editor state taken by [`Self::snapshot_editor`].
    pub(crate) fn restore_editor(&mut self, snapshot: EditorSnapshot) {
        self.mode = snapshot.mode;
        self.pending = snapshot.pending;
        self.pending_op = snapshot.pending_op;
        self.pending_count = snapshot.pending_count;
        self.pending_op_count = snapshot.pending_op_count;
        self.pending_replace = snapshot.pending_replace;
        self.visual_anchor = snapshot.visual_anchor;
        self.history = snapshot.history;
        self.history_cursor = snapshot.history_cursor;
        self.history_stash = snapshot.history_stash;
        self.content = snapshot.content;
    }

    /// Put `draft` in the editor and return the draft it held. A
    /// pending command, an input selection (Visual mode included) and
    /// history browsing start over. The whole per-view [`Draft`] swaps as one unit, so no
    /// field can be forgotten on a new addition.
    pub(crate) fn swap_draft(&mut self, draft: Draft) -> Draft {
        self.pending = None;
        self.pending_op = None;
        self.pending_count = None;
        self.pending_op_count = None;
        self.pending_replace = None;
        self.drop_input_visual();
        self.reset_history_navigation();
        std::mem::replace(&mut self.content, draft)
    }

    /// Byte offset of the cursor in the prompt text.
    #[must_use]
    pub fn cursor(&self) -> usize {
        self.content.cursor
    }

    /// Move the cursor to byte offset `at`. Ignored when `at` is past
    /// the end or not on a `char` boundary.
    pub(crate) fn set_cursor(&mut self, at: usize) {
        if self.content.text.is_char_boundary(at) {
            self.content.cursor = at;
        }
    }

    /// True if there is a pending two-key sequence waiting on its second
    /// keystroke.
    #[must_use]
    pub fn has_pending(&self) -> bool {
        self.pending.is_some()
    }

    /// Currently focused vim-style pane. See [`Pane`] for semantics.
    #[must_use]
    pub fn focused_pane(&self) -> Pane {
        self.focused_pane
    }

    /// Force focus to `pane`. Returns whether the focus actually
    /// changed; callers can use that signal to redraw or emit a
    /// cursor-style escape only when necessary.
    pub fn set_focused_pane(&mut self, pane: Pane) -> bool {
        if self.focused_pane == pane {
            return false;
        }
        if pane != Pane::Input {
            self.drop_input_visual();
        }
        self.focused_pane = pane;
        true
    }

    /// Toggle the focused pane. Same return convention as
    /// [`Self::set_focused_pane`] (always `true`, since the toggle
    /// changes state by definition; the bool stays for symmetry with
    /// the setter so callers can use them interchangeably).
    pub fn toggle_focused_pane(&mut self) -> bool {
        if self.focused_pane == Pane::Input {
            self.drop_input_visual();
        }
        self.focused_pane = self.focused_pane.opposite();
        true
    }

    /// Leave input-pane Visual when focus moves away from the input.
    /// A selection left dangling across a focus change would let an
    /// operator key act on the unsent draft while the conversation
    /// pane holds focus, deleting draft text the user never saw
    /// selected.
    pub(crate) fn drop_input_visual(&mut self) {
        self.visual_anchor = None;
        self.selection = None;
        if self.mode == Mode::Visual {
            self.mode = Mode::Normal;
        }
    }

    /// Push a snapshot of the draft onto the undo stack and drop the
    /// redo stack (any forward history is invalidated by taking a new
    /// branch). Call this *before* a mutation so undo can return to
    /// the pre-mutation state. Marks the live state as diverged from
    /// the stack top so the next typed char opens a fresh undo unit.
    pub(crate) fn snapshot_for_undo(&mut self) {
        self.content.undo_stack.push(EditSnapshot {
            text: self.content.text.clone(),
            cursor: self.content.cursor,
            pastes: self.content.pastes.clone(),
            attached: self.content.attached.clone(),
        });
        if self.content.undo_stack.len() > UNDO_MAX {
            self.content.undo_stack.remove(0);
        }
        self.content.redo_stack.clear();
        self.content.undo_dirty = true;
        self.content.taken = None;
    }

    /// Undo [`Self::take_prompt`] for a prompt that was refused: the draft,
    /// its cursor, its collapsed pastes and its images are back as they
    /// were. A `text` that was not taken from the draft goes in front of
    /// it.
    pub(crate) fn give_back(&mut self, text: &str) {
        match self.content.taken.take() {
            Some(draft) => self.restore(draft),
            None => {
                self.splice(0, 0, text);
            }
        }
    }

    /// Make `draft` the live editor state.
    fn restore(&mut self, draft: EditSnapshot) {
        self.content.text = draft.text;
        self.content.cursor = draft.cursor;
        self.content.pastes = draft.pastes;
        self.content.attached = draft.attached;
        self.content.undo_dirty = true;
    }

    /// Baseline a typing run: snapshot unless the stack top already
    /// matches the live state, so an insert session records one
    /// pre-typing unit instead of one per keystroke. A snapshot a
    /// previous insert-entry (`i`/`a`/...) just took matches and is
    /// reused rather than duplicated.
    pub(crate) fn snapshot_for_typing(&mut self) {
        if self.content.undo_dirty
            && self.content.undo_stack.last().is_none_or(|snap| {
                snap.text != self.content.text || snap.cursor != self.content.cursor
            })
        {
            self.snapshot_for_undo();
        }
        self.content.undo_dirty = false;
    }

    /// Pop one undo snapshot, push the current state to redo, and
    /// restore the popped state. Skips snapshots that match the
    /// current state (which can happen when an Insert session
    /// produced no actual mutations).
    pub fn undo(&mut self) {
        while let Some(snap) = self.content.undo_stack.pop() {
            if snap == self.current_snapshot() {
                continue;
            }
            let current = self.take_snapshot();
            self.content.redo_stack.push(current);
            self.restore(snap);
            return;
        }
    }

    /// Pop one redo snapshot, push the current state to undo, and
    /// restore the popped state.
    pub fn redo(&mut self) {
        if let Some(snap) = self.content.redo_stack.pop() {
            let current = self.take_snapshot();
            self.content.undo_stack.push(current);
            self.restore(snap);
        }
    }

    /// Snapshot the live editor state without changing the stacks.
    pub(super) fn current_snapshot(&self) -> EditSnapshot {
        EditSnapshot {
            text: self.content.text.clone(),
            cursor: self.content.cursor,
            pastes: self.content.pastes.clone(),
            attached: self.content.attached.clone(),
        }
    }

    /// Move the live editor state out into a snapshot for the opposite
    /// stack, leaving empty text, pastes and attachments behind.
    fn take_snapshot(&mut self) -> EditSnapshot {
        EditSnapshot {
            text: std::mem::take(&mut self.content.text),
            cursor: self.content.cursor,
            pastes: std::mem::take(&mut self.content.pastes),
            attached: std::mem::take(&mut self.content.attached),
        }
    }

    /// Replace the byte range `start..end` of the prompt with
    /// `replacement` and move the cursor to just past the inserted
    /// text. Used by the autocomplete popup to accept a candidate.
    ///
    /// Returns `false` without mutating when the range is out of
    /// bounds, inverted, or not on `char` boundaries, so a bad range
    /// from a plugin provider degrades to a no-op rather than a panic.
    /// A successful splice records one undo snapshot.
    pub fn splice(&mut self, start: usize, end: usize, replacement: &str) -> bool {
        if start > end || end > self.content.text.len() {
            return false;
        }
        if !self.content.text.is_char_boundary(start) || !self.content.text.is_char_boundary(end) {
            return false;
        }
        self.snapshot_for_undo();
        self.content.text.replace_range(start..end, replacement);
        self.content.cursor = start + replacement.len();
        true
    }

    /// Read-only slice of history entries, oldest first.
    #[must_use]
    pub fn history(&self) -> &[String] {
        &self.history
    }

    /// Replace the in-memory history (e.g. when seeding from the
    /// persisted file at startup). Truncated to [`HISTORY_MAX`]
    /// entries, keeping the most recent.
    pub fn set_history(&mut self, entries: Vec<String>) {
        self.history = entries;
        if self.history.len() > HISTORY_MAX {
            let drop = self.history.len() - HISTORY_MAX;
            self.history.drain(..drop);
        }
        self.history_cursor = None;
        self.history_stash = None;
    }

    /// Make `entry` the newest of the history, which holds each prompt
    /// once and no empty ones. Truncates to [`HISTORY_MAX`]
    /// from the front when full.
    pub fn push_history(&mut self, entry: &str) {
        if entry.is_empty() {
            return;
        }
        self.history.retain(|earlier| earlier != entry);
        self.history.push(entry.to_owned());
        if self.history.len() > HISTORY_MAX {
            self.history.remove(0);
        }
    }

    pub(crate) fn history_prev(&mut self) {
        if self.history.is_empty() {
            return;
        }
        let next = match self.history_cursor {
            None => {
                self.history_stash = Some(self.content.text.clone());
                self.history.len() - 1
            }
            Some(0) => 0,
            Some(idx) => idx - 1,
        };
        self.history_cursor = Some(next);
        self.recall_history(next);
        self.content.cursor = self.content.text.len();
        self.content.undo_dirty = true;
    }

    /// Replace the draft with `entry`, an earlier prompt. Undo brings the
    /// draft back.
    pub(crate) fn use_history(&mut self, entry: String) {
        self.reset_history_navigation();
        self.snapshot_for_undo();
        self.content.shell = false;
        self.content.text = self.history_text(entry);
        self.content.cursor = self.content.text.len();
    }

    /// Shows entry `at` as the draft.
    fn recall_history(&mut self, at: usize) {
        self.content.text = self.history_text(self.history[at].clone());
    }

    /// The draft that stands for `entry`: its text, or the placeholder of
    /// a held paste when it is too large for the prompt.
    fn history_text(&mut self, entry: String) -> String {
        if entry.len() > FILE_BYTES {
            self.hold_paste(entry)
        } else {
            entry
        }
    }

    pub(crate) fn history_next(&mut self) {
        let Some(idx) = self.history_cursor else {
            return;
        };
        if idx + 1 < self.history.len() {
            let next = idx + 1;
            self.history_cursor = Some(next);
            self.recall_history(next);
            self.content.cursor = self.content.text.len();
        } else {
            self.history_cursor = None;
            self.content.text = self.history_stash.take().unwrap_or_default();
            self.content.cursor = self.content.text.len();
        }
        self.content.undo_dirty = true;
    }

    pub(crate) fn reset_history_navigation(&mut self) {
        self.history_cursor = None;
        self.history_stash = None;
    }

    /// Whether Up/Down is currently walking the prompt history
    /// ([`Self::history_prev`]) rather than editing the draft. While
    /// this holds, the arrow keys belong to history, so the host keeps
    /// the completion popup out of the way.
    pub(crate) fn history_browsing(&self) -> bool {
        self.history_cursor.is_some()
    }
}
