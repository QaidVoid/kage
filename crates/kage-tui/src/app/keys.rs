//! Key-event dispatch across the App modes and overlays.

use kage_core::keymap::{Lookup as KeyLookup, Mods, parse_key};

use super::*;
use crate::keymap::Continuation;

/// How long a pending key sequence waits before the popup with its
/// next keys opens.
const NEXT_KEYS_DELAY: Duration = Duration::from_millis(300);

/// How long an armed quit, or the note that the draft was cleared,
/// waits for the next press.
const ESCALATION_WINDOW: Duration = Duration::from_secs(2);

/// How long a first `Esc` waits for a second one to open the rewind
/// picker. Tighter than [`ESCALATION_WINDOW`] so two unrelated
/// escapes never read as "rewind".
const DOUBLE_ESC_WINDOW: Duration = Duration::from_millis(600);

/// The key that asked [`App::escalate`] to step.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum Trigger {
    /// `Esc` in the modeless editor.
    Esc,
    /// The global `Ctrl+C` hatch.
    CtrlC,
}

/// Whether the global quit hatch consumed a key, and the exit it
/// asks for when it did.
enum Hatch {
    /// The hatch does not apply; dispatch routes the key onward.
    Pass,
    /// The hatch took the key; dispatch stops at the given exit.
    Consumed(Option<AppExit>),
}

/// What the last escalation step left for the next press.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum Escalation {
    /// Idle with an empty draft: one more `Ctrl+C` quits.
    QuitArmed,
    /// Idle with an empty draft: one more `Esc` within
    /// [`DOUBLE_ESC_WINDOW`] opens the rewind picker.
    RewindArmed,
}

/// What an open search line restores on `Esc`: the pattern and the
/// view from before it opened.
#[derive(Debug)]
pub(crate) struct SearchOrigin {
    pattern: Option<String>,
    focus: Option<usize>,
    scroll: Option<usize>,
}

impl App {
    /// The editing state keys resolve in, which selects the keymap
    /// modes to search.
    pub(crate) fn edit_state(&self) -> EditState {
        match (self.input.is_modeless(), self.input.mode()) {
            (true, _) | (false, Mode::Insert) => EditState::Insert,
            (false, Mode::Visual) => EditState::Visual,
            (false, Mode::Normal) if self.input.focused_pane() == Pane::Buffer => {
                EditState::NormalBuffer
            }
            (false, Mode::Normal) => EditState::NormalInput,
        }
    }

    /// Whether `kage.config.stav` mapped `key` alone in the
    /// current editing state. The global hatches and the external
    /// editor key yield to such a mapping.
    pub(crate) fn user_mapped(&self, key: &ratatui::crossterm::event::KeyEvent) -> bool {
        let Some(key) = key_from_event(key) else {
            return false;
        };
        match lock(&self.keymap).lookup(self.edit_state().modes(), &[key]) {
            Lookup::Exact(m) | Lookup::Prefix { exact: Some(m) } => m.user_owned(),
            _ => false,
        }
    }

    /// Whether `key` alone runs the built-in action `action` in the
    /// current editing state.
    fn runs_action(&self, key: &ratatui::crossterm::event::KeyEvent, action: &str) -> bool {
        let Some(key) = key_from_event(key) else {
            return false;
        };
        match lock(&self.keymap).lookup(self.edit_state().modes(), &[key]) {
            Lookup::Exact(m) | Lookup::Prefix { exact: Some(m) } => {
                matches!(m.rhs, Rhs::Action { name, .. } if name == action)
            }
            _ => false,
        }
    }

    /// Global escape hatches before any modal layer: ctrl+q quits,
    /// ctrl+c escalates from every mode (insert, modeless, any open
    /// overlay while a run is in flight). Idle, ctrl+c reaches an
    /// open overlay, which closes. Both yield to a mapping from
    /// `kage.config.stav` on the chord, so `quit` and
    /// `:cancel` stay reachable through whatever the user mapped
    /// instead.
    fn global_quit_hatch(&mut self, key: &ratatui::crossterm::event::KeyEvent) -> Hatch {
        use ratatui::crossterm::event::{KeyCode, KeyModifiers};
        if !key.modifiers.contains(KeyModifiers::CONTROL) {
            return Hatch::Pass;
        }
        match key.code {
            KeyCode::Char('q') if !self.user_mapped(key) => Hatch::Consumed(Some(AppExit::Quit)),
            KeyCode::Char('c')
                if !self.user_mapped(key)
                    && (self.is_run_in_flight() || !self.keyboard_modal_open()) =>
            {
                Hatch::Consumed(self.escalate(Trigger::CtrlC))
            }
            _ => Hatch::Pass,
        }
    }

    /// `true` when `key` must leave an armed quit or rewind alone:
    /// the `Esc` that is the second half of the rewind chord has to
    /// reach `escalate` with the arm still set. Every other key
    /// disarms.
    fn keeps_escalation(&self, key: &ratatui::crossterm::event::KeyEvent) -> bool {
        key.code == ratatui::crossterm::event::KeyCode::Esc
            && matches!(self.escalation, Some((Escalation::RewindArmed, _)))
    }

    /// Dispatch one key event through the overlay layers, the keymap,
    /// and the editor grammar. Grows with every overlay; the line
    /// count is layer plumbing, not complexity.
    pub(crate) fn dispatch_key(
        &mut self,
        key: ratatui::crossterm::event::KeyEvent,
    ) -> Option<AppExit> {
        use ratatui::crossterm::event::KeyCode;
        if self
            .keys_overlay
            .as_ref()
            .is_some_and(crate::overlay::KeysOverlay::recording)
        {
            self.dispatch_keys_key(key);
            return None;
        }
        if let Hatch::Consumed(exit) = self.global_quit_hatch(&key) {
            return exit;
        }
        if !self.keeps_escalation(&key) {
            self.escalation = None;
        }

        // The agents list may open over an approval panel. It takes
        // every key until it closes.
        if self.ivy_surface == Some(IvySurface::Agents) && self.ivy_open() {
            return self.dispatch_ivy_key(key);
        }

        // An approval panel outranks the plugin hooks below: the worker
        // is parked inside the permission gate awaiting the decision,
        // and a hook must not see or consume the approval keys. Ctrl+C
        // already hit the global cancel hatch above. The agents key
        // still opens the overlay, so the user can look before answering.
        if self.approval_panel.is_some() {
            if self.runs_action(&key, "OpenAgents") {
                self.open_agents();
                return None;
            }
            return self.dispatch_permission_key(key);
        }

        // A blocking plugin dialog parks the worker waiting for its
        // answer.
        if self.plugin_overlay.is_some() {
            return self.dispatch_plugin_overlay_key(key);
        }

        if self.context_menu.is_some() {
            return self.dispatch_context_menu_key(key);
        }

        if self.settings_overlay.is_some() {
            return self.dispatch_settings_key(key);
        }

        if self.keys_overlay.is_some() {
            self.dispatch_keys_key(key);
            return None;
        }

        // The `:tree` session browser is also a modal sibling.
        if self.session_tree.is_some() {
            return self.dispatch_session_tree_key(key);
        }

        if self.notifications_overlay.is_some() {
            self.dispatch_notifications_key(key);
            return None;
        }

        // The help reference is a scroll-only modal sibling: any key
        // it does not scroll with closes it.
        if self.help_overlay.is_some() {
            self.dispatch_help_key(key);
            return None;
        }

        // The todo-list viewer is also a scroll-only modal sibling.
        if self.todo_list_overlay.is_some() {
            self.dispatch_todo_list_key(key);
            return None;
        }

        // The `:` command line is the next-most-modal layer.
        if self.cmdline.is_some() {
            return self.dispatch_cmdline_key(key);
        }

        // The `/` search line is also modal while open.
        if self.search_line.is_some() {
            return self.dispatch_search_key(key);
        }

        if self.ivy_open() {
            return self.dispatch_ivy_key(key);
        }

        if self.focused_read_only() {
            self.input_completion = None;
        }
        // The autocomplete popup is non-modal: it only consumes its
        // own navigation/accept/dismiss keys, before any mapping.
        // Anything else falls through to the keymap and the editor
        // and then re-queries the stack.
        if self.input_completion.is_some() {
            let action = self
                .input_completion
                .as_mut()
                .expect("input completion present")
                .handle_key(key);
            match action {
                CompletionAction::Navigated => return None,
                CompletionAction::Dismissed => {
                    self.input_completion = None;
                    return None;
                }
                CompletionAction::Accepted(item)
                    if key.code != KeyCode::Enter || !self.completion_is_noop(&item) =>
                {
                    self.accept_completion(&item);
                    return None;
                }
                CompletionAction::Accepted(_) | CompletionAction::PassThrough => {}
            }
        }

        let exit = self.with_read_only_editor(|app| app.dispatch_editor_key(key));
        if exit.is_none() {
            self.refresh_input_completion();
        }
        exit
    }

    /// The editor layers under the autocomplete popup: the read-only
    /// Esc shortcut and the keymap/grammar route. Vim normal mode has
    /// no Escape action, so its plain Esc is the way back from an agent
    /// view there. A finished agent view shows no editor, so its Esc
    /// leaves from any mode and does not wait on hidden state: the
    /// draft's Insert mode or a half-typed command must not swallow the
    /// key and demand a second press.
    fn dispatch_editor_key(&mut self, key: ratatui::crossterm::event::KeyEvent) -> Option<AppExit> {
        use ratatui::crossterm::event::KeyCode;
        if key.code == KeyCode::Esc && self.sequence_waits() {
            self.sequencer.clear();
            return None;
        }
        if self.dispatch_selection_key(&key) {
            return None;
        }
        let read_only = self.focused_read_only();
        if self.focus.is_some()
            && key.code == KeyCode::Esc
            && (read_only
                || matches!(
                    self.edit_state(),
                    EditState::NormalInput | EditState::NormalBuffer
                ))
            && (read_only || !self.input.is_pending())
            && self.sequencer.deadline().is_none()
            && self.screen_selection.is_none()
            && !self.user_mapped(&key)
        {
            self.leave_agent();
            return None;
        }

        let selecting = lock(&self.buffer).focus().is_some();
        let draft = selecting.then(|| self.input.text().to_owned());
        let routed = self.route_editor_key(key, Instant::now());
        let exit = self.apply_routed(routed);
        if draft.is_some_and(|draft| draft != self.input.text()) {
            lock(&self.buffer).set_focus(None);
        }
        exit
    }

    /// The keys that act on the selected message: up and down move the
    /// selection, enter, left and right open and close it, and esc ends
    /// it. Returns whether `key` was one of them. Every other key goes on
    /// to the editor, and one that changes the draft ends the selection.
    fn dispatch_selection_key(&mut self, key: &ratatui::crossterm::event::KeyEvent) -> bool {
        use ratatui::crossterm::event::{KeyCode, KeyModifiers};
        let (selected, folded) = {
            let buf = lock(&self.buffer);
            (buf.focus().is_some(), buf.focus_folded())
        };
        if !selected
            || self.edit_state() == EditState::Visual
            || self.input.is_pending()
            || self.sequence_waits()
            || self.user_mapped(key)
        {
            return false;
        }
        match (key.code, key.modifiers) {
            (KeyCode::Up, KeyModifiers::NONE) => {
                lock(&self.buffer).focus_prev();
            }
            (KeyCode::Down, KeyModifiers::NONE) => {
                lock(&self.buffer).focus_next();
            }
            (KeyCode::Esc, _) => {
                self.search_pattern = None;
                lock(&self.buffer).leave_focus();
            }
            (KeyCode::Enter, KeyModifiers::NONE) | (KeyCode::Char('o'), KeyModifiers::CONTROL)
                if folded.is_some() =>
            {
                self.toggle_last_fold();
            }
            (KeyCode::Left, KeyModifiers::NONE) if folded.is_some() => {
                if folded == Some(false) {
                    self.toggle_last_fold();
                }
            }
            (KeyCode::Right, KeyModifiers::NONE) if folded.is_some() => {
                if folded == Some(true) {
                    self.toggle_last_fold();
                }
            }
            _ => return false,
        }
        true
    }

    /// One step of the Esc and Ctrl+C escalation: interrupt the run in
    /// flight, else, for Esc, clear the search highlight, else, for
    /// Ctrl+C, arm quit, which a second press within
    /// [`ESCALATION_WINDOW`] carries out. A second Esc within
    /// [`DOUBLE_ESC_WINDOW`] opens the rewind picker instead. Neither
    /// key touches the draft, so interrupting a run never eats a
    /// queued prompt. Over an open overlay Ctrl+C only interrupts. In
    /// an agent view Esc goes back one level and never interrupts,
    /// while Ctrl+C stops the agent when it runs, else goes back.
    pub(crate) fn escalate(&mut self, trigger: Trigger) -> Option<AppExit> {
        let now = Instant::now();
        let previous = self
            .escalation
            .take()
            .filter(|(_, until)| *until > now)
            .map(|(step, _)| step);
        if trigger == Trigger::CtrlC && self.keyboard_modal_open() {
            self.trip_cancel();
            return None;
        }
        if self.focus.is_some() {
            if trigger == Trigger::CtrlC && self.is_run_in_flight() {
                self.trip_cancel();
            } else {
                self.leave_agent();
            }
        } else if self.is_run_in_flight() {
            self.trip_cancel();
        } else if trigger == Trigger::Esc {
            if previous == Some(Escalation::RewindArmed) {
                self.begin_rewind();
            } else {
                self.escalation = Some((Escalation::RewindArmed, now + DOUBLE_ESC_WINDOW));
            }
            self.search_pattern = None;
        } else if previous == Some(Escalation::QuitArmed) {
            return Some(AppExit::Quit);
        } else {
            self.escalation = Some((Escalation::QuitArmed, now + ESCALATION_WINDOW));
        }
        None
    }

    /// Resolve a key in the editing state: through the keymap
    /// sequencer, then the editor grammar for keys no mapping takes.
    /// A key that finishes a grammar command (after `g`, `z`, an
    /// operator or `r`) goes straight to the grammar.
    pub(crate) fn route_editor_key(
        &mut self,
        key: ratatui::crossterm::event::KeyEvent,
        now: Instant,
    ) -> Vec<Routed> {
        self.route_editor_key_unguarded(key, now)
    }

    /// Run `route` and, on a read-only agent view, put back the editor
    /// state it changed: that view shows no input, so keys still act
    /// (scroll, go back, commands) but never type into a hidden draft.
    /// The state is restored after the route runs, because some of its
    /// actions consume the draft. A route that changes focus leaves
    /// the snapshot with the view it came from, so the draft now on
    /// screen is not overwritten.
    pub(super) fn with_read_only_editor<R>(&mut self, route: impl FnOnce(&mut Self) -> R) -> R {
        let Some((focus, kept)) = self
            .focused_read_only()
            .then(|| (self.focus, self.input.snapshot_editor()))
        else {
            return route(self);
        };
        let out = route(self);
        if self.focus == focus {
            self.input.restore_editor(kept);
        } else {
            let draft = kept.into_content();
            self.drafts.insert(focus, draft);
        }
        out
    }

    /// Route a key and apply the actions it produced, keeping the
    /// hidden editor state on a read-only view.
    pub(super) fn apply_keeping_read_only_draft(
        &mut self,
        route: impl FnOnce(&mut Self) -> Vec<Routed>,
    ) -> Option<AppExit> {
        self.with_read_only_editor(|app| {
            let routed = route(app);
            app.apply_routed(routed)
        })
    }

    fn route_editor_key_unguarded(
        &mut self,
        key: ratatui::crossterm::event::KeyEvent,
        now: Instant,
    ) -> Vec<Routed> {
        let focus = self.focus;
        self.input
            .set_recallable(self.pending.iter().any(|(session, _)| *session == focus));
        let mapped = if self.input.is_pending() {
            None
        } else {
            key_from_event(&key)
        };
        let Some(mapped) = mapped else {
            return self.grammar(key);
        };
        let modes = self.edit_state().modes();
        let keymap = lock(&self.keymap);
        // With nothing buffered, a key that is not a prefix resolves
        // on its own, without the sequencer's buffers. Typing hits
        // this path on every key.
        if self.sequencer.deadline().is_none() {
            match keymap.lookup(modes, &[mapped]) {
                Lookup::None => {
                    drop(keymap);
                    return self.grammar(key);
                }
                Lookup::Exact(mapping) => {
                    let rhs = mapping.rhs.clone();
                    drop(keymap);
                    let mut routed = Vec::new();
                    Self::resolve_rhs(rhs, &mut routed);
                    return routed;
                }
                Lookup::Prefix { .. } => {}
            }
        }
        let steps = self.sequencer.feed(&keymap, modes, mapped, now);
        drop(keymap);
        self.resolve_steps(steps)
    }

    fn grammar(&mut self, key: ratatui::crossterm::event::KeyEvent) -> Vec<Routed> {
        self.input
            .handle_key(key)
            .into_iter()
            .map(Routed::Input)
            .collect()
    }

    /// Resolve a pending key sequence whose timeout passed. A modal
    /// layer that opened meanwhile drops it instead.
    pub(crate) fn tick_keymap(&mut self, now: Instant) -> Vec<Routed> {
        self.tick_keymap_unguarded(now)
    }

    fn tick_keymap_unguarded(&mut self, now: Instant) -> Vec<Routed> {
        if self.keymap_deadline().is_none() {
            return Vec::new();
        }
        if self.keyboard_modal_open() {
            self.sequencer.clear();
            return Vec::new();
        }
        let modes = self.edit_state().modes();
        let steps = {
            let keymap = lock(&self.keymap);
            self.sequencer.tick(&keymap, modes, now)
        };
        self.resolve_steps(steps)
    }

    /// When a pending key sequence resolves on its own, if one is
    /// buffered and does not wait for its next key.
    pub(crate) fn keymap_deadline(&self) -> Option<Instant> {
        self.sequencer
            .deadline()
            .filter(|_| self.keyboard_modal_open() || !self.sequence_waits())
    }

    /// When the popup with the next keys of a pending sequence opens.
    pub(crate) fn next_keys_at(&self) -> Option<Instant> {
        self.sequencer.since().map(|since| since + NEXT_KEYS_DELAY)
    }

    /// The pending keys and what continues them, once the popup is due.
    pub(crate) fn next_keys(&self, now: Instant) -> Option<(String, Vec<Continuation>)> {
        self.next_keys_at().filter(|at| *at <= now)?;
        if self.keyboard_modal_open() {
            return None;
        }
        let pending = self.sequencer.pending();
        let modes = self.edit_state().modes();
        let rows = keymap::continuations(&lock(&self.keymap), modes, pending);
        Some((keymap::key_labels(pending), rows))
    }

    /// Whether a pending sequence waits for its next key instead of
    /// timing out, so the popup stays open to be read. That holds for a
    /// prefix that is not mapped itself and types no text: a key with
    /// ctrl, alt or super, and outside text entry the leader.
    fn sequence_waits(&self) -> bool {
        let pending = self.sequencer.pending();
        let Some(first) = pending.first() else {
            return false;
        };
        let state = self.edit_state();
        let alone =
            lock(&self.keymap).lookup(state.modes(), pending) == KeyLookup::Prefix { exact: None };
        let chord = [Mods::CTRL, Mods::ALT, Mods::SUPER]
            .into_iter()
            .any(|held| first.mods().contains(held));
        let leader = || {
            let options = lock(&self.options);
            let leader = options.get("leader").and_then(OptionValue::as_str);
            leader.and_then(|leader| parse_key(leader).ok()) == Some(*first)
        };
        alone && (chord || (state != EditState::Insert && leader()))
    }

    fn resolve_rhs(rhs: Rhs, routed: &mut Vec<Routed>) {
        match rhs {
            Rhs::Action { name, arg } => {
                routed.extend(keymap::action(name, arg).map(Routed::Input));
            }
            Rhs::Command(command) => routed.push(Routed::Command(command)),
            Rhs::Nop => {}
        }
    }

    fn resolve_steps(&mut self, steps: Vec<Step>) -> Vec<Routed> {
        let mut routed = Vec::new();
        for step in steps {
            match step {
                Step::Fire(rhs) => Self::resolve_rhs(rhs, &mut routed),
                Step::Pending { .. } => {}
                Step::Replay(keys) => {
                    for key in keys {
                        let actions = self.input.handle_key(event_from_key(key));
                        routed.extend(actions.into_iter().map(Routed::Input));
                    }
                }
            }
        }
        routed
    }

    /// Carry out resolved keys in order. Stops at the first that
    /// exits.
    pub(crate) fn apply_routed(&mut self, routed: Vec<Routed>) -> Option<AppExit> {
        for item in routed {
            let exit = match item {
                Routed::Input(action) => self.apply(action),
                Routed::Command(command) => self.run_mapped_command(&command),
            };
            if exit.is_some() {
                return exit;
            }
        }
        None
    }

    /// Run a mapping's command line through the same executor as the
    /// `:` cmdline, so `quit`, plugin commands, everything works.
    fn run_mapped_command(&mut self, command: &str) -> Option<AppExit> {
        let registry = self.command_registry();
        match self.run_command_line(command, &registry, ':') {
            CommandResult::Done(exit) => exit,
            CommandResult::ValidationError(msg) => {
                self.push_error(format!("The key bound to `:{command}` failed. {msg}"));
                None
            }
        }
    }

    /// Rebuild the completion popup from the current prompt text: the
    /// command line after `/`, else files and MCP mentions. Closes it
    /// unless the user is typing in the visible input pane.
    pub(crate) fn refresh_input_completion(&mut self) {
        if self.focused_read_only()
            || self.input.focused_pane() != Pane::Input
            || self.input.mode() != Mode::Insert
        {
            self.input_completion = None;
            return;
        }
        // While Up/Down walks the prompt history the arrows belong to
        // history: a popup opened on a recalled command would swallow
        // every further Up. It returns once real editing resumes.
        if self.input.history_browsing() {
            self.input_completion = None;
            return;
        }
        // A draft starting with `/` is a command: the popup offers the
        // same candidates the `:` line gets, so command names carry
        // their argument hints and argument positions complete
        // against models, themes and plugin commands.
        let text = self.input.text();
        let cursor = self.input.cursor();
        if text.starts_with('/') {
            let raw = if cursor >= 1 {
                text[1..cursor].to_owned()
            } else {
                String::new()
            };
            let resolver = self.input_resolver();
            let completions =
                crate::cmdparse::complete(&self.command_registry(), &raw, raw.len(), &resolver);
            let mut items = completions
                .items
                .into_iter()
                .map(|c| crate::overlay::completion::AutocompleteItem {
                    label: c.value.clone(),
                    detail: match (&c.hint, &c.description) {
                        (Some(hint), Some(desc)) => Some(format!("{hint} \u{b7} {desc}")),
                        (Some(hint), None) => Some(hint.clone()),
                        (None, desc) => desc.clone(),
                    },
                    value: crate::cmdparse::quote_token(&c.value),
                    range: Some((c.replace_range.start + 1, c.replace_range.end + 1)),
                })
                .collect::<Vec<_>>();
            if let [only] = items.as_slice()
                && self.completion_is_noop(only)
            {
                items.clear();
            }
            self.input_completion = InputCompletion::new(items);
            return;
        }
        let prefix = prefix_before_cursor(text, cursor);
        let mcp = crate::overlay::completion::mcp_completions(&self.mcp_servers, prefix, cursor);
        let mut items = Vec::new();
        if (!prefix.contains(':') || mcp.is_empty())
            && let Some(workdir) = self.completion_workdir.as_deref()
        {
            items = file_completions(workdir, prefix, cursor);
        }
        items.extend(mcp);
        if let [only] = items.as_slice()
            && self.completion_is_noop(only)
        {
            items.clear();
        }
        self.input_completion = InputCompletion::new(items);
        if self.packages_complete && cursor > 0 {
            let text = self.input.text()[..cursor].to_owned();
            let _ = self.send_request(RunRequest::Complete(text));
        }
    }

    /// Show what packages offer to follow `text` in place of the
    /// built-in candidates, unless the draft moved on since they were
    /// asked. Returns whether it did.
    pub(crate) fn offer_completions(
        &mut self,
        text: &str,
        mut items: Vec<crate::overlay::completion::AutocompleteItem>,
    ) -> bool {
        let before = self.input.text().get(..self.input.cursor());
        if before != Some(text)
            || self.input.focused_pane() != Pane::Input
            || self.input.mode() != Mode::Insert
            || self.input.history_browsing()
        {
            return false;
        }
        if let [only] = items.as_slice()
            && self.completion_is_noop(only)
        {
            items.clear();
        }
        if items.is_empty() {
            return false;
        }
        self.input_completion = InputCompletion::new(items);
        true
    }

    /// Splice an accepted candidate into the input. Uses the item's
    /// explicit `range` when present, otherwise replaces the prefix
    /// span the host computed. Completes again afterward, so a path continues into its next
    /// segment. An MCP resource template
    /// leaves the cursor on its first placeholder instead.
    pub(crate) fn accept_completion(
        &mut self,
        item: &crate::overlay::completion::AutocompleteItem,
    ) {
        let (start, end) = self.completion_span(item);
        self.input.splice(start, end, &item.value);
        self.input_completion = None;
        if let Some(at) = self.template_placeholder(&item.value) {
            self.input.set_cursor(start + at);
            return;
        }
        self.refresh_input_completion();
    }

    /// The input span an accepted `item` replaces: its explicit
    /// `range`, extended to the end of the token, else the prefix
    /// before the cursor.
    fn completion_span(
        &self,
        item: &crate::overlay::completion::AutocompleteItem,
    ) -> (usize, usize) {
        let (start, end) = item.range.unwrap_or_else(|| {
            let cursor = self.input.cursor();
            let plen = prefix_before_cursor(self.input.text(), cursor).len();
            (cursor.saturating_sub(plen), cursor)
        });
        (
            start,
            end.max(crate::cmdparse::token_end(self.input.text(), start, end)),
        )
    }

    /// Whether accepting `item` would leave the input as it is, so
    /// Enter sends the prompt instead.
    fn completion_is_noop(&self, item: &crate::overlay::completion::AutocompleteItem) -> bool {
        let (start, end) = self.completion_span(item);
        self.input.text().get(start..end) == Some(item.value.as_str())
    }

    /// Theme names offered by completion, scanned once and reused
    /// until [`Self::set_theme_dirs`] or a plugin reload invalidates
    /// the cache.
    pub(crate) fn theme_names(&mut self) -> Vec<String> {
        if let Some(names) = &self.theme_names_cache {
            return names.clone();
        }
        let names = crate::theme::Theme::available_names(&self.theme_dirs);
        self.theme_names_cache = Some(names.clone());
        names
    }

    /// The resolver the in-prompt command completion asks for dynamic
    /// argument values. Sessions stay out on purpose: resolving them
    /// hits the disk, and this runs on every keystroke.
    fn input_resolver(&mut self) -> InputResolver {
        InputResolver {
            models: self.model_choices.iter().map(|p| p.value.clone()).collect(),
            themes: self.theme_names(),
            plugin_commands: self.plugin_commands.clone(),
            permission_modes: self.agent_mode_values(),
        }
    }

    /// Byte offset of the first `{...}` placeholder in `value` when it
    /// is a live MCP server's resource template mention.
    fn template_placeholder(&self, value: &str) -> Option<usize> {
        let (server, uri) = value.strip_prefix('@')?.split_once(':')?;
        self.mcp_servers
            .iter()
            .find(|s| s.name == server)?
            .templates
            .iter()
            .find(|t| t.uri_template == uri)?;
        value.find('{')
    }

    /// Open an empty search line on the footer row, remembering the
    /// pattern and the view that `Esc` restores. The old pattern stops
    /// matching until the line does, so Up and Down only walk what the
    /// line shows.
    pub(crate) fn begin_search(&mut self) {
        let buf = lock(&self.buffer);
        self.search_origin = Some(SearchOrigin {
            pattern: self.search_pattern.take(),
            focus: buf.focus(),
            scroll: buf.scroll(),
        });
        drop(buf);
        self.search_line = Some(CommandLine::new());
    }

    /// Drive the open search line. Every edit searches live, Up and
    /// Down walk the matches, Enter keeps the pattern for `n` and `N`,
    /// and `Esc` restores the pattern and view from before.
    pub(crate) fn dispatch_search_key(
        &mut self,
        key: ratatui::crossterm::event::KeyEvent,
    ) -> Option<AppExit> {
        use ratatui::crossterm::event::{KeyCode, KeyEventKind};
        let line = self.search_line.as_mut()?;
        if key.kind == KeyEventKind::Press && matches!(key.code, KeyCode::Up | KeyCode::Down) {
            self.jump_to_search_match(key.code == KeyCode::Down);
            return None;
        }
        match line.handle_key(key, &[], &EmptyResolver) {
            CommandLineEvent::Pending => self.preview_search(),
            CommandLineEvent::Cancelled => self.cancel_search(),
            CommandLineEvent::Submit(text) => {
                self.search_line = None;
                self.search_origin = None;
                self.search_pattern = Some(text);
            }
        }
        None
    }

    /// Search for the open line's text and focus the first match at or
    /// after where the search began, else the last match before it.
    /// With no match the view goes back to where it was.
    pub(crate) fn preview_search(&mut self) {
        let (Some(line), Some(origin)) = (&self.search_line, &self.search_origin) else {
            return;
        };
        let text = line.text();
        let (focus, scroll) = (origin.focus, origin.scroll);
        self.search_pattern = (!text.trim().is_empty()).then(|| text.to_owned());
        self.refresh_search_matches();
        let matches = self.search_matches();
        let mut buf = lock(&self.buffer);
        let from = focus.or_else(|| buf.last_selectable_index()).unwrap_or(0);
        let hit = matches
            .get(matches.partition_point(|&i| i < from))
            .or_else(|| matches.last());
        if let Some(&hit) = hit {
            buf.set_focus(Some(hit));
        } else {
            restore_view(&mut buf, focus, scroll);
        }
    }

    fn cancel_search(&mut self) {
        self.search_line = None;
        if let Some(origin) = self.search_origin.take() {
            self.search_pattern = origin.pattern;
            restore_view(&mut lock(&self.buffer), origin.focus, origin.scroll);
        }
    }

    /// Build `(current_1_indexed, total)` for the right-edge match
    /// counter, or `None` when no search is active.
    pub(crate) fn compute_search_match_count(&mut self) -> Option<(usize, usize)> {
        self.refresh_search_matches();
        self.search_pattern.as_ref()?;
        let focus = lock(&self.buffer).effective_focus().unwrap_or(usize::MAX);
        let matches = self.search_matches();
        let current = matches.binary_search(&focus).map_or(0, |p| p + 1);
        Some((current, matches.len()))
    }

    /// Jump focus to the next or previous block whose content matches
    /// the active search pattern, wrapping around at either end. No-op
    /// when no pattern is set.
    pub(crate) fn jump_to_search_match(&mut self, forward: bool) {
        self.refresh_search_matches();
        if self.search_pattern.is_none() {
            return;
        }
        let matches = self.search_matches();
        let mut buf = lock(&self.buffer);
        let from = buf.effective_focus().unwrap_or(0);
        let pos = if forward {
            // First match strictly after `from`.
            matches.partition_point(|&i| i <= from)
        } else {
            // First match at-or-before `from`; step back one for the
            // strict predecessor.
            matches.partition_point(|&i| i < from)
        };
        let next = if forward {
            matches.get(pos).or_else(|| matches.first())
        } else {
            pos.checked_sub(1)
                .and_then(|p| matches.get(p))
                .or_else(|| matches.last())
        };
        if let Some(&n) = next {
            buf.set_focus(Some(n));
        }
    }

    pub(crate) fn dispatch_cmdline_key(
        &mut self,
        key: ratatui::crossterm::event::KeyEvent,
    ) -> Option<AppExit> {
        let registry = self.command_registry();
        let resolver = AppResolver {
            models: &self.model_choices,
            plugin_commands: &self.plugin_commands,
            sessions: self.session_lister.as_ref(),
            theme_dirs: &self.theme_dirs,
            permission_modes: self.agent_mode_values(),
        };
        let event = self
            .cmdline
            .as_mut()
            .map(|cl| cl.handle_key(key, &registry, &resolver));
        let event = event?;
        match event {
            CommandLineEvent::Pending => None,
            CommandLineEvent::Cancelled => {
                self.cmdline = None;
                None
            }
            CommandLineEvent::Submit(text) => {
                let result = self.run_command_line(&text, &registry, ':');
                match result {
                    CommandResult::Done(exit) => {
                        self.cmdline = None;
                        exit
                    }
                    CommandResult::ValidationError(msg) => {
                        if let Some(cl) = self.cmdline.as_mut() {
                            cl.set_error(msg);
                        }
                        None
                    }
                }
            }
        }
    }
}

fn restore_view(buf: &mut crate::Buffer, focus: Option<usize>, scroll: Option<usize>) {
    buf.set_focus(focus);
    match scroll {
        Some(scroll) => buf.set_scroll(scroll),
        None => buf.follow(),
    }
}

/// The [`crate::cmdparse::Resolver`] behind the in-prompt command
/// completion: cheap, in-memory sources only.
struct InputResolver {
    models: Vec<String>,
    themes: Vec<String>,
    plugin_commands: Vec<(String, String)>,
    permission_modes: Option<Vec<String>>,
}

impl crate::cmdparse::Resolver for InputResolver {
    fn dynamic_choice(&self, source: &crate::command::ArgSource) -> Vec<String> {
        match source {
            crate::command::ArgSource::Models => self.models.clone(),
            crate::command::ArgSource::Themes => self.themes.clone(),
            crate::command::ArgSource::PluginCommands => self
                .plugin_commands
                .iter()
                .map(|(n, _)| n.clone())
                .collect(),
            crate::command::ArgSource::Sessions => Vec::new(),
        }
    }

    fn choice_values(&self, command: &str, arg: &str) -> Option<Vec<String>> {
        match (command, arg) {
            ("permission", "mode") => self.permission_modes.clone(),
            _ => None,
        }
    }
}
