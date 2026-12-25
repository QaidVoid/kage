//! Key-event dispatch across the App modes and overlays.

use super::*;

/// How long an armed quit, or the note that the draft was cleared,
/// waits for the next press.
const ESCALATION_WINDOW: Duration = Duration::from_secs(2);

/// How long a first `Esc` waits for a second one to open the rewind
/// picker. Tighter than [`ESCALATION_WINDOW`] so two unrelated
/// escapes never read as "rewind".
const DOUBLE_ESC_WINDOW: Duration = Duration::from_millis(600);

/// How long a key waits for a plugin terminal-input hook's verdict.
#[cfg(not(test))]
const HOOK_DEADLINE: Duration = kage_plugin::terminal_input::INPUT_DEADLINE;
/// Tests check the verdict itself, so a loaded machine must not turn
/// it into a pass-through.
#[cfg(test)]
const HOOK_DEADLINE: Duration = Duration::from_secs(10);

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

    /// Whether this view uses retained slots and native shortcut precedence.
    pub(super) fn native_shell(&self) -> bool {
        match self.slots {
            #[cfg(target_os = "linux")]
            Some(super::SlotSource::Retained { .. }) => true,
            _ => false,
        }
    }

    /// Use the same ownership rule for recovery shortcuts and their labels.
    pub(super) fn authored_mapping(&self, mapping: &kage_core::keymap::Mapping) -> bool {
        #[cfg(target_os = "linux")]
        if self.native_shell() {
            return mapping.owner == super::shell::USER;
        }
        mapping.user_owned()
    }

    /// Whether the user's own mapping claims this key by itself in the
    /// current editing state, ahead of recovery and external editor keys.
    pub(crate) fn user_mapped(&self, key: &ratatui::crossterm::event::KeyEvent) -> bool {
        let Some(key) = key_from_event(key) else {
            return false;
        };
        match lock(&self.keymap).lookup(self.edit_state().modes(), &[key]) {
            Lookup::Exact(m) | Lookup::Prefix { exact: Some(m) } => self.authored_mapping(m),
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

    /// Whether a raw plugin terminal-input hook consumed `key`. See
    /// the call site in [`Self::dispatch_key`] for the ordering
    /// rationale.
    fn consumed_by_terminal_hook(&self, key: &ratatui::crossterm::event::KeyEvent) -> bool {
        let Some(hooks) = self.terminal_hooks.as_ref() else {
            return false;
        };
        let snapshot = lock(hooks).clone();
        if snapshot.is_empty() {
            return false;
        }
        let descriptor = key_event_to_json(*key);
        snapshot
            .iter()
            .any(|hook| hook.handle(&descriptor, HOOK_DEADLINE))
    }

    /// Unsupported modifiers have no lossless keymap representation.
    /// Never let them alias a plain key or a recovery shortcut.
    fn unsupported_modifiers(key: &ratatui::crossterm::event::KeyEvent) -> bool {
        use ratatui::crossterm::event::KeyModifiers;
        let supported =
            KeyModifiers::CONTROL | KeyModifiers::ALT | KeyModifiers::SHIFT | KeyModifiers::SUPER;
        !supported.contains(key.modifiers)
    }

    /// Classify native recovery chords with the same shift folding as the
    /// keymap. A terminal may report Shift+Q as either q or Q with Shift.
    pub(super) fn recovery_letter(
        &self,
        key: &ratatui::crossterm::event::KeyEvent,
    ) -> Option<char> {
        use ratatui::crossterm::event::{KeyCode, KeyModifiers};
        if !key.modifiers.contains(KeyModifiers::CONTROL)
            || (self.native_shell() && Self::unsupported_modifiers(key))
        {
            return None;
        }
        if self.native_shell() {
            return match key_from_event(key)?.code() {
                kage_core::keymap::KeyCode::Char(c) => Some(c),
                _ => None,
            };
        }
        match key.code {
            KeyCode::Char(c) => Some(c),
            _ => None,
        }
    }

    /// Global escape hatches before any modal layer: ctrl+q quits,
    /// ctrl+c escalates from every mode (insert, modeless, any open
    /// overlay while a run is in flight). Idle, ctrl+c reaches an
    /// open overlay, which closes. Both yield to a mapping from
    /// the user on that chord, so `quit` and
    /// `:cancel` stay reachable through whatever the user mapped
    /// instead.
    fn global_quit_hatch(&mut self, key: &ratatui::crossterm::event::KeyEvent) -> Hatch {
        match self.recovery_letter(key) {
            Some('q') if !self.user_mapped(key) => Hatch::Consumed(Some(AppExit::Quit)),
            Some('c')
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

    /// Apply each action before routing the next key in a failed sequence.
    pub(crate) fn dispatch_key(
        &mut self,
        key: ratatui::crossterm::event::KeyEvent,
    ) -> Option<AppExit> {
        if self.native_shell() && key.kind != ratatui::crossterm::event::KeyEventKind::Press {
            return None;
        }
        if self.native_shell() && self.keymap_deadline().is_some() {
            let focus = self.focus;
            let exit = self.expire_keymap(Instant::now());
            if exit.is_some() || self.focus != focus {
                return exit;
            }
        }
        let key = if self.native_shell() {
            if Self::unsupported_modifiers(&key) {
                self.discard_native_input();
                return None;
            }
            key_from_event(&key).map_or(key, event_from_key)
        } else {
            key
        };
        let exit = self.dispatch_one(key);
        self.finish_dispatch(exit)
    }

    fn finish_dispatch(&mut self, exit: Option<AppExit>) -> Option<AppExit> {
        #[cfg(target_os = "linux")]
        {
            let mut exit = exit;
            while exit.is_none() {
                let Some(key) = self.replay.pop_front() else {
                    break;
                };
                exit = self.dispatch_one(event_from_key(key));
            }
            self.replay.clear();
            exit
        }
        #[cfg(not(target_os = "linux"))]
        exit
    }

    fn dispatch_one(&mut self, key: ratatui::crossterm::event::KeyEvent) -> Option<AppExit> {
        use ratatui::crossterm::event::KeyCode;
        if self.native_shell() && self.keyboard_modal_open() {
            self.invalidate_draft_bindings();
        }
        if let Hatch::Consumed(exit) = self.global_quit_hatch(&key) {
            self.discard_native_input();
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

        // Raw plugin terminal-input hooks see the key before the
        // remaining modal layers (but never before the global hatches
        // above, so a hook cannot wedge the UI). A truthy return
        // consumes it.
        if self.consumed_by_terminal_hook(&key) {
            return None;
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
        if self.input_completion.is_some()
            && !(self.native_shell() && self.keymap_deadline().is_some())
        {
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
        if exit.is_none() && !(self.native_shell() && self.keymap_deadline().is_some()) {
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

        let routed = self.route_editor_key(key, Instant::now());
        self.apply_routed(routed)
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

    /// Stop delivery of remaining keys when their original view is gone or
    /// a recovery chord has interrupted dispatch.
    pub(super) fn discard_native_input(&mut self) {
        self.invalidate_draft_bindings();
        #[cfg(target_os = "linux")]
        self.replay.clear();
    }

    /// A draft edit invalidates earlier completion ranges and prefixes.
    /// Keystrokes following that edit still belong to the same view.
    pub(super) fn invalidate_draft_bindings(&mut self) {
        if self.native_shell() {
            self.sequencer.clear();
            self.input.cancel_pending_command();
            self.input_completion = None;
        }
    }

    /// Resolve a pending shortcut before an edit outside normal key dispatch.
    pub(super) fn before_edit(&mut self) -> Option<AppExit> {
        if !self.native_shell() {
            return None;
        }
        let exit = self
            .keymap_deadline()
            .and_then(|deadline| self.expire_keymap(deadline));
        self.input.cancel_pending_command();
        exit
    }

    /// Finish one expired sequence, including any suffix that is a prefix
    /// in its own right. Every pass consumes at least one buffered key.
    /// No fresh input joins a suffix whose original wait has elapsed.
    pub(super) fn expire_keymap(&mut self, now: Instant) -> Option<AppExit> {
        if self.keymap_deadline()? > now {
            return None;
        }
        let exit = self.apply_timeout(now);
        if exit.is_none() && !self.native_shell() {
            self.refresh_input_completion();
        }
        if exit.is_none() && self.native_shell() {
            while let Some(deadline) = self.keymap_deadline() {
                if let Some(exit) = self.apply_timeout(deadline) {
                    return Some(exit);
                }
            }
        }
        exit
    }

    fn apply_timeout(&mut self, now: Instant) -> Option<AppExit> {
        let exit = self.with_read_only_editor(|app| {
            let routed = app.tick_keymap(now);
            app.apply_routed(routed)
        });
        if self.native_shell() && exit.is_none() {
            self.refresh_input_completion();
        }
        self.finish_dispatch(exit)
    }

    fn route_editor_key_unguarded(
        &mut self,
        key: ratatui::crossterm::event::KeyEvent,
        now: Instant,
    ) -> Vec<Routed> {
        let focus = self.focus;
        self.input
            .set_recallable(self.pending.iter().any(|(session, _)| *session == focus));
        #[cfg(target_os = "linux")]
        if self.native_shell() {
            use ratatui::crossterm::event::KeyModifiers;
            if key
                .modifiers
                .intersects(KeyModifiers::CONTROL | KeyModifiers::ALT | KeyModifiers::SUPER)
            {
                self.input.cancel_pending_command();
            } else {
                self.input.discard_missed_prefix(key);
            }
        }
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
        #[cfg(target_os = "linux")]
        if self.native_shell() {
            let steps =
                self.sequencer
                    .route_next(&keymap, modes, Some(mapped), now, &mut self.replay);
            drop(keymap);
            return self.resolve_steps(steps);
        }
        let steps = self.sequencer.feed(&keymap, modes, mapped, now);
        drop(keymap);
        self.resolve_steps(steps)
    }

    fn grammar(&mut self, key: ratatui::crossterm::event::KeyEvent) -> Vec<Routed> {
        use ratatui::crossterm::event::{KeyCode, KeyModifiers};
        if self.native_shell() && matches!(key.code, KeyCode::Char(_)) {
            let modified = key
                .modifiers
                .intersects(KeyModifiers::CONTROL | KeyModifiers::ALT | KeyModifiers::SUPER);
            let redo = key.modifiers == KeyModifiers::CONTROL && key.code == KeyCode::Char('r');
            if self.input.mode() != Mode::Insert && modified && !redo {
                return Vec::new();
            }
            if self.input.mode() == Mode::Insert
                && self
                    .recovery_letter(&key)
                    .is_some_and(|c| c.is_ascii_uppercase())
                && !key.modifiers.contains(KeyModifiers::ALT)
            {
                return Vec::new();
            }
        }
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
        if self.sequencer.deadline().is_none() {
            return Vec::new();
        }
        if self.keyboard_modal_open() {
            self.sequencer.clear();
            return Vec::new();
        }
        let modes = self.edit_state().modes();
        let steps = {
            let keymap = lock(&self.keymap);
            match self.slots {
                #[cfg(target_os = "linux")]
                Some(super::SlotSource::Retained { .. }) => {
                    self.sequencer
                        .route_next(&keymap, modes, None, now, &mut self.replay)
                }
                _ => self.sequencer.tick(&keymap, modes, now),
            }
        };
        self.resolve_steps(steps)
    }

    /// When a pending key sequence resolves on its own, if one is
    /// buffered.
    pub(crate) fn keymap_deadline(&self) -> Option<Instant> {
        self.sequencer.deadline()
    }

    fn resolve_rhs(rhs: Rhs, routed: &mut Vec<Routed>) {
        match rhs {
            Rhs::Action { name, arg } => {
                routed.extend(keymap::action(name, arg).map(Routed::Input));
            }
            Rhs::Command(command) => routed.push(Routed::Command(command)),
            Rhs::Extension { id, revision } => routed.push(Routed::Extension { id, revision }),
            Rhs::Lua(id) => routed.push(Routed::Lua(id)),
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
                        routed.extend(self.grammar(event_from_key(key)));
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
                Routed::Extension { id, revision } => {
                    self.run_extension_command(&id, revision);
                    None
                }
                Routed::Lua(id) => {
                    let _ = self.send_request(RunRequest::InvokeKeymap { id });
                    None
                }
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
                self.push_error(format!("mapping `:{command}`: {msg}"));
                None
            }
        }
    }

    /// Re-query the autocomplete provider stack from the current
    /// prompt text and rebuild the popup. A no-op (and closes any open
    /// popup) unless plugins registered providers and the user is
    /// actively typing in the visible input pane.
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
                .map(|c| kage_plugin::AutocompleteItem {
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
        let has_sources = !self.autocomplete_providers.is_empty()
            || self.completion_workdir.is_some()
            || !self.mcp_servers.is_empty();
        if !has_sources {
            self.input_completion = None;
            return;
        }
        let mut items = Vec::new();
        for provider in self.autocomplete_providers.iter().rev() {
            let got = provider.complete(prefix, text, cursor);
            if !got.is_empty() {
                items = got;
                break;
            }
        }
        if items.is_empty() {
            let mcp =
                crate::overlay::completion::mcp_completions(&self.mcp_servers, prefix, cursor);
            let resources = prefix.contains(':') && !mcp.is_empty();
            if !resources && let Some(workdir) = self.completion_workdir.as_deref() {
                items = file_completions(workdir, prefix, cursor);
            }
            items.extend(mcp);
        }
        if let [only] = items.as_slice()
            && self.completion_is_noop(only)
        {
            items.clear();
        }
        self.input_completion = InputCompletion::new(items);
    }

    /// Splice an accepted candidate into the input. Uses the item's
    /// explicit `range` when present, otherwise replaces the prefix
    /// span the host computed. Re-queries afterward so a provider can
    /// offer a follow-up (e.g. path segments). An MCP resource template
    /// leaves the cursor on its first placeholder instead.
    pub(crate) fn accept_completion(&mut self, item: &kage_plugin::AutocompleteItem) {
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
    fn completion_span(&self, item: &kage_plugin::AutocompleteItem) -> (usize, usize) {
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
    fn completion_is_noop(&self, item: &kage_plugin::AutocompleteItem) -> bool {
        let (start, end) = self.completion_span(item);
        self.input.text().get(start..end) == Some(item.value.as_str())
    }

    /// Theme names offered by completion, scanned once and reused
    /// until [`Self::set_themes_dir`] or a plugin reload invalidates
    /// the cache. A native shell completes only names it can read as
    /// checked documents.
    pub(crate) fn theme_names(&mut self) -> Vec<String> {
        if let Some(names) = &self.theme_names_cache {
            return names.clone();
        }
        let names = if self.native_shell() {
            crate::theme::Theme::available_checked_names(self.themes_dir.as_deref())
        } else {
            crate::theme::Theme::available_names(self.themes_dir.as_deref())
        };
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
            themes_dir: self.themes_dir.as_deref(),
            native: self.native_shell(),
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
