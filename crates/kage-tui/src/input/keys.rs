//! Normal-mode key dispatch.

use super::*;

impl InputState {
    /// Drive the state machine forward by one key.
    pub fn handle_key(&mut self, key: KeyEvent) -> Vec<InputAction> {
        if let Some(actions) = self.handle_selected(key) {
            return actions;
        }
        if self.modeless {
            return self.handle_modeless(key);
        }
        match self.mode {
            Mode::Normal => self.handle_normal(key),
            Mode::Insert => self.handle_insert(key),
            Mode::Visual => self.handle_visual(key),
        }
    }

    /// Non-modal dispatch. The editor is always insert-like: `Esc`
    /// goes to the host as [`InputAction::Escape`] (never enters
    /// Normal) and every other key goes through the insert handler. The insert handler's
    /// only mode transition is its own `Esc` arm, which is intercepted
    /// here, so the editor can never leave the insert state.
    ///
    /// On an empty prompt, `!` and `?` act as command prefixes
    /// (the shell escape and the keyboard reference) instead of
    /// literal text, keeping them reachable without a mode switch.
    pub(crate) fn handle_modeless(&mut self, key: KeyEvent) -> Vec<InputAction> {
        match key.code {
            KeyCode::Esc => {
                self.reset_history_navigation();
                vec![InputAction::Escape]
            }
            KeyCode::Char('?')
                if self.content.text.is_empty()
                    && !self.content.shell
                    && !key.modifiers.contains(KeyModifiers::CONTROL) =>
            {
                vec![InputAction::OpenHelp]
            }
            _ => self.handle_insert(key),
        }
    }

    pub(crate) fn handle_normal(&mut self, key: KeyEvent) -> Vec<InputAction> {
        // Awaiting `r{ch}` replacement: the next char literally
        // replaces `count` chars, stopping at the end of the line.
        // Esc cancels.
        if let Some(count) = self.pending_replace.take() {
            if matches!(key.code, KeyCode::Esc) {
                return vec![InputAction::ClearSelection];
            }
            if let KeyCode::Char(c) = key.code {
                self.replace_chars_at_cursor(c, count);
            }
            return Vec::new();
        }

        if let Some(prev) = self.pending.take() {
            return self.handle_pending(prev, key);
        }

        // Operator pending (`d`, `c`, `y`): the next key is either a
        // motion, a doubled operator key for linewise, a count
        // multiplier, or Esc.
        if self.pending_op.is_some() {
            return self.handle_op_pending(key);
        }

        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);

        // Cross-pane keys: behaviour is identical regardless of which
        // pane has window focus. `g` and `z` wait for the next key:
        // the host's keymap resolves `gg`, `gw` and the `z` fold keys
        // first and replays the keys here when nothing matched.
        match key.code {
            KeyCode::Esc => {
                self.pending_count = None;
                self.pending_op_count = None;
                return vec![InputAction::ClearSelection];
            }
            KeyCode::Char('c') if ctrl => return vec![InputAction::Cancel],
            KeyCode::Char('g') => {
                self.pending = Some('g');
                return Vec::new();
            }
            KeyCode::Char('z') => {
                self.pending = Some('z');
                return Vec::new();
            }
            _ => {}
        }

        match self.focused_pane {
            Pane::Buffer => self.handle_normal_buffer(key),
            Pane::Input => self.handle_normal_input(key),
        }
    }

    /// Operator pending: `d`/`c`/`y` was pressed and the next key
    /// must complete the action. Handles the doubled-key linewise
    /// case (`dd`/`cc`/`yy`), motion-driven ranges (`dw`, `c$`,
    /// `yh`), digit counts (`d3w`), and Esc cancel.
    pub(crate) fn handle_op_pending(&mut self, key: KeyEvent) -> Vec<InputAction> {
        let Some(op) = self.pending_op else {
            return Vec::new();
        };
        match key.code {
            KeyCode::Esc => {
                self.pending_op = None;
                self.pending_count = None;
                self.pending_op_count = None;
                return vec![InputAction::ClearSelection];
            }
            // Counts after the operator: `d3w` etc. The post-operator
            // digits accumulate on their own and multiply the
            // pre-operator count when the operator resolves, so
            // `3d2w` acts on 6 words, not 32.
            KeyCode::Char(c @ '0'..='9') => {
                if c == '0' && self.pending_op_count.is_none() {
                    // `d0` is "delete to line start", not "count 0".
                } else {
                    self.accumulate_op_count(c);
                    return Vec::new();
                }
            }
            KeyCode::Char(c) if c == op.double_key() => {
                let count = self.take_combined_count();
                self.pending_op = None;
                return self.apply_op_linewise(op, count);
            }
            _ => {}
        }
        // Try resolving as a motion key.
        let count = self.take_combined_count();
        if let KeyCode::Char(motion_key) = key.code
            && let Some(range) = self.motion_operator_range(motion_key, count)
        {
            self.pending_op = None;
            return self.apply_op_charwise(op, range);
        }
        // Unrecognised key cancels the operator (vim convention).
        self.pending_op = None;
        self.pending_op_count = None;
        Vec::new()
    }

    /// The effective count an operator resolves with: the pre-operator
    /// count times the post-operator digits, clamped to [`MAX_COUNT`].
    fn take_combined_count(&mut self) -> usize {
        let pre = self.pending_count.take().unwrap_or(1);
        let post = self.pending_op_count.take().unwrap_or(1);
        pre.saturating_mul(post).min(MAX_COUNT)
    }

    /// Normal-mode keys the grammar handles in the conversation pane:
    /// insert-mode entry, which switches focus to the input pane so
    /// the user lands in a typable card, and the horizontal keys,
    /// which only re-anchor the scroll. Scrolling, yanking and visual
    /// selection there are keymaps.
    pub(crate) fn handle_normal_buffer(&mut self, key: KeyEvent) -> Vec<InputAction> {
        match key.code {
            KeyCode::Char('i' | 'a') => {
                self.focused_pane = Pane::Input;
                self.snapshot_for_undo();
                self.enter_mode(Mode::Insert)
            }
            KeyCode::Char('h' | 'l') | KeyCode::Left | KeyCode::Right => {
                vec![InputAction::Scroll(0)]
            }
            _ => Vec::new(),
        }
    }

    /// Normal-mode keys that act on the input card: vim-style motions
    /// (`h`/`l`/`0`/`$`/`^`/`w`/`b`/`e`/`j`/`k`/`G`), single-char
    /// edits (`x`/`X`/`r`/`D`/`C`/`Y`), operator entry (`d`/`c`/`y`
    /// followed by a motion or doubled key), the count prefix
    /// (`3dw`, `5j`), undo / redo (`u`, `<C-r>`), and the insert-
    /// entry variants (`i`/`a`/`I`/`A`/`o`/`O`). Cursor movement and
    /// edits mutate state in place; mode transitions return an
    /// [`InputAction`] for the host to react to.
    #[expect(clippy::too_many_lines, reason = "one match over the normal-mode keys")]
    pub(crate) fn handle_normal_input(&mut self, key: KeyEvent) -> Vec<InputAction> {
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        if ctrl && matches!(key.code, KeyCode::Char('r')) {
            self.redo();
            return Vec::new();
        }

        // Count prefix: digits 1-9 always, `0` only after a count has
        // already started (otherwise `0` is the "go to line start"
        // motion).
        if let KeyCode::Char(c @ '0'..='9') = key.code
            && !(c == '0' && self.pending_count.is_none())
        {
            self.accumulate_count(c);
            return Vec::new();
        }

        // Operator entry: stash the operator and wait for a motion or
        // doubled key. Counts that came before stay in
        // `pending_count`; they multiply with whatever follows.
        if let KeyCode::Char(c) = key.code
            && let Some(op) = Operator::from_key(c)
        {
            self.pending_op = Some(op);
            return Vec::new();
        }

        // `r{ch}` replace: stash the count; the next keystroke is the
        // literal replacement char, applied `count` times.
        if matches!(key.code, KeyCode::Char('r')) {
            self.pending_replace = Some(self.pending_count.take().unwrap_or(1));
            return Vec::new();
        }

        let count = self.pending_count.take().unwrap_or(1);

        match key.code {
            // Insert-entry variants. Vim doesn't repeat insert-entry
            // by count in a meaningful way for our use, so we drop
            // the count silently.
            KeyCode::Char('i') => {
                self.snapshot_for_undo();
                self.enter_mode(Mode::Insert)
            }
            KeyCode::Char('a') => {
                self.snapshot_for_undo();
                if let Some((_, w)) = char_at(&self.content.text, self.content.cursor) {
                    self.content.cursor += w;
                }
                self.enter_mode(Mode::Insert)
            }
            KeyCode::Char('I') => {
                self.snapshot_for_undo();
                let start = current_line_start(&self.content.text, self.content.cursor);
                self.content.cursor = first_non_whitespace_at(&self.content.text, start);
                self.enter_mode(Mode::Insert)
            }
            KeyCode::Char('A') => {
                self.snapshot_for_undo();
                self.content.cursor = current_line_end(&self.content.text, self.content.cursor);
                self.enter_mode(Mode::Insert)
            }
            KeyCode::Char('o') => {
                self.snapshot_for_undo();
                let end = current_line_end(&self.content.text, self.content.cursor);
                self.content.text.insert(end, '\n');
                self.content.cursor = end + 1;
                self.enter_mode(Mode::Insert)
            }
            KeyCode::Char('O') => {
                self.snapshot_for_undo();
                let start = current_line_start(&self.content.text, self.content.cursor);
                self.content.text.insert(start, '\n');
                self.content.cursor = start;
                self.enter_mode(Mode::Insert)
            }
            // Single-char edits. Snapshot once per `x`/`X` press so a
            // count repeats inside a single undo unit.
            KeyCode::Char('x') => {
                self.snapshot_for_undo();
                for _ in 0..count {
                    self.delete_char_at_cursor();
                }
                Vec::new()
            }
            KeyCode::Char('X') => {
                self.snapshot_for_undo();
                for _ in 0..count {
                    self.backspace();
                }
                Vec::new()
            }
            KeyCode::Char('u') => {
                self.undo();
                Vec::new()
            }
            KeyCode::Char('p') => {
                self.paste_after(count);
                Vec::new()
            }
            KeyCode::Char('P') => {
                self.paste_before(count);
                Vec::new()
            }
            // Vim's line-shorthand operators.
            KeyCode::Char('D') => self.apply_op_charwise(
                Operator::Delete,
                (
                    self.content.cursor,
                    current_line_end(&self.content.text, self.content.cursor),
                ),
            ),
            KeyCode::Char('C') => self.apply_op_charwise(
                Operator::Change,
                (
                    self.content.cursor,
                    current_line_end(&self.content.text, self.content.cursor),
                ),
            ),
            KeyCode::Char('Y') => self.apply_op_linewise(Operator::Yank, count),
            // Charwise motions (cursor movement only).
            KeyCode::Char('h') | KeyCode::Left => {
                self.content.cursor =
                    self.cursor_after_char_move(-i32::try_from(count).unwrap_or(i32::MAX));
                Vec::new()
            }
            KeyCode::Char('l') | KeyCode::Right => {
                self.content.cursor =
                    self.cursor_after_char_move(i32::try_from(count).unwrap_or(i32::MAX));
                Vec::new()
            }
            KeyCode::Char('j') | KeyCode::Down => {
                for _ in 0..count {
                    if !self.move_cursor_down() {
                        break;
                    }
                }
                Vec::new()
            }
            KeyCode::Char('k') | KeyCode::Up => {
                for _ in 0..count {
                    if !self.move_cursor_up() {
                        break;
                    }
                }
                Vec::new()
            }
            KeyCode::Char('0') | KeyCode::Home => {
                self.content.cursor = current_line_start(&self.content.text, self.content.cursor);
                Vec::new()
            }
            KeyCode::Char('$') | KeyCode::End => {
                self.content.cursor = current_line_end(&self.content.text, self.content.cursor);
                Vec::new()
            }
            KeyCode::Char('^') => {
                let start = current_line_start(&self.content.text, self.content.cursor);
                self.content.cursor = first_non_whitespace_at(&self.content.text, start);
                Vec::new()
            }
            KeyCode::Char('w') => {
                for _ in 0..count {
                    self.content.cursor = vim_word_forward(&self.content.text, self.content.cursor);
                }
                Vec::new()
            }
            KeyCode::Char('b') => {
                for _ in 0..count {
                    self.content.cursor =
                        backward_word_start(&self.content.text, self.content.cursor);
                }
                Vec::new()
            }
            KeyCode::Char('e') => {
                for _ in 0..count {
                    self.content.cursor = vim_word_end(&self.content.text, self.content.cursor);
                }
                Vec::new()
            }
            KeyCode::Char('G') => {
                self.content.cursor = self.content.text.len();
                Vec::new()
            }
            KeyCode::Char('v') => {
                // Input-pane char-visual: anchor at current cursor
                // and switch to Visual mode. The host detects this
                // via `input_visual_range()` and renders an inline
                // highlight; buffer-cell selection is suppressed.
                self.visual_anchor = Some(self.content.cursor);
                self.enter_mode(Mode::Visual)
            }
            _ => Vec::new(),
        }
    }
}
