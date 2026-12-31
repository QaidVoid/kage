//! The selection a mouse drag makes in the prompt.

use super::*;

impl InputState {
    /// Put the cursor at byte `at`, as a click there does, and end any
    /// selection. In vim Normal mode the cursor stays on a character.
    pub(crate) fn click(&mut self, at: usize) {
        self.drop_input_visual();
        self.set_cursor(at);
        if self.mode == Mode::Normal {
            self.step_off_line_end();
        }
    }

    /// Select from the character spanning `from` through the one spanning
    /// `to`, with the cursor at `to`. Vim Normal mode turns into Visual,
    /// so its operators act on the selection. Elsewhere a chip is
    /// selected as a whole.
    pub(crate) fn select(&mut self, from: (usize, usize), to: (usize, usize)) {
        if self.mode != Mode::Insert {
            self.mode = Mode::Visual;
            self.pending = None;
            self.set_cursor(from.0);
            self.step_off_line_end();
            self.visual_anchor = Some(self.content.cursor);
            self.set_cursor(to.0);
            self.step_off_line_end();
            return;
        }
        let forward = from.0 <= to.0;
        let (mut start, mut end) = (from.0.min(to.0), from.1.max(to.1));
        let images = image_marker_spans(&self.content.text);
        for (open, close, _) in images.into_iter().chain(self.paste_placeholder_spans()) {
            if open < end && start < close {
                (start, end) = (start.min(open), end.max(close));
            }
        }
        let (anchor, cursor) = if forward { (start, end) } else { (end, start) };
        self.set_cursor(cursor);
        self.selection = Some((anchor, cursor));
    }

    /// Byte range of the selected text, in Visual mode the range its
    /// operators act on.
    #[must_use]
    pub fn selected_range(&self) -> Option<(usize, usize)> {
        if self.visual_anchor.is_some() {
            return self.input_visual_range();
        }
        let (anchor, cursor) = self.selection?;
        let (start, end) = (anchor.min(cursor), anchor.max(cursor));
        let selected = self.content.text.get(start..end)?;
        (cursor == self.content.cursor && !selected.is_empty()).then_some((start, end))
    }

    /// The selected text as it would be sent, with collapsed pastes in
    /// full.
    pub(crate) fn selected_text(&self) -> Option<String> {
        let (start, end) = self.selected_range()?;
        let text = expand_pastes(&self.content.text[start..end], &self.content.pastes);
        Some(text.replace(IMAGE_MARK_SENTINEL, ""))
    }

    /// Handle `key` while text is selected outside Visual mode. Typing
    /// replaces the selection, a delete key removes it and `esc` ends it.
    /// `None` leaves the key to the editor with the selection ended.
    pub(super) fn handle_selected(&mut self, key: KeyEvent) -> Option<Vec<InputAction>> {
        if self.visual_anchor.is_some() {
            return None;
        }
        if self.selected_range().is_none() {
            self.selection = None;
            return None;
        }
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        let alt = key.modifiers.contains(KeyModifiers::ALT);
        let shift = key.modifiers.contains(KeyModifiers::SHIFT);
        let typed = match key.code {
            KeyCode::Char(c) if ctrl == alt => Some(c),
            KeyCode::Enter if shift || alt => Some('\n'),
            _ => None,
        };
        if let Some(c) = typed {
            self.reset_history_navigation();
            self.cut_selection();
            self.content.undo_dirty = false;
            self.insert_char(c);
            return Some(Vec::new());
        }
        match key.code {
            KeyCode::Backspace | KeyCode::Delete => {
                self.reset_history_navigation();
                self.cut_selection();
            }
            KeyCode::Esc => self.selection = None,
            KeyCode::Char('y') if ctrl => {
                self.cut_selection();
                return None;
            }
            _ => {
                self.selection = None;
                return None;
            }
        }
        Some(Vec::new())
    }

    /// Remove the selected text. Returns whether there was any.
    pub(super) fn cut_selection(&mut self) -> bool {
        let range = self.selected_range();
        if let Some((start, end)) = range {
            self.cut(start, end);
        }
        range.is_some()
    }

    /// Remove `start..end` as one undo step, put the cursor there and end
    /// any selection, whose ends no longer fit the text.
    pub(super) fn cut(&mut self, start: usize, end: usize) {
        self.snapshot_for_undo();
        self.content.text.drain(start..end);
        self.drop_unused_chips();
        self.drop_input_visual();
        self.content.cursor = start;
    }

    /// Forget the images and pastes no chip stands for, neither in the
    /// draft nor in what a yank or a put can bring back.
    fn drop_unused_chips(&mut self) {
        let content = &mut self.content;
        let texts: Vec<&str> = [&content.text, &content.register]
            .into_iter()
            .chain(&content.kill_ring)
            .map(String::as_str)
            .collect();
        let images: Vec<u32> = texts
            .iter()
            .flat_map(|text| image_marker_ids(text))
            .collect();
        content.attached.retain(|(id, _)| images.contains(id));
        content.pastes.retain(|paste| {
            let chip = paste.placeholder();
            texts.iter().any(|text| text.contains(&chip))
        });
    }

    /// First row of the wrapped text the last frame showed.
    pub(crate) fn top(&self) -> u16 {
        self.top
    }

    /// Remember the first row of the wrapped text a frame showed, so the
    /// next one scrolls only as far as the cursor needs.
    pub(crate) fn set_top(&mut self, top: u16) {
        self.top = top;
    }

    /// Move the cursor from the end of a line that has text onto its last
    /// character.
    fn step_off_line_end(&mut self) {
        let (text, cursor) = (&self.content.text, self.content.cursor);
        if cursor == current_line_end(text, cursor) && cursor > current_line_start(text, cursor) {
            self.content.cursor = self.cursor_after_char_move(-1);
        }
    }
}
