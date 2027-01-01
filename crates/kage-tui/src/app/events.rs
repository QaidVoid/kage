//! Submit, mouse, scroll/fold, and render entry points.

use super::*;

impl App {
    /// Resolve a submitted draft: send the prompt and its images to the
    /// session on screen, steered into the run in flight or, with
    /// `queue`, held until it ends. A prompt the engine expands through
    /// MCP is always queued. An agent of a resumed session takes no
    /// prompts, so the text goes back into the draft. A finished agent
    /// view takes no input at all, command or prompt, so the text goes
    /// back there too; an MCP prompt command still goes to the main
    /// session. A prompt too large for one message goes back as well. A
    /// draft starting with `/` is a command instead, run
    /// through the command executor; an unknown one goes back into the
    /// draft with the reason shown. Returns the exit requested by a
    /// command, if any.
    pub(crate) fn handle_submit(&mut self, text: String, queue: bool) -> Option<AppExit> {
        if self.focused_read_only() && !self.is_mcp_command(&text) {
            self.input.give_back(&text);
            self.notify_read_only_prompt();
            return None;
        }
        if let Some(line) = text.strip_prefix('/') {
            if line.is_empty() {
                return None;
            }
            let registry = self.command_registry();
            match self.run_command_validated_queued(line, &registry, queue) {
                CommandResult::Done(exit) => return exit,
                CommandResult::ValidationError(msg) => {
                    self.input.give_back(&text);
                    self.notify(msg);
                    return None;
                }
            }
        }
        let queue = self.prompt_queue(&text, queue);
        if self.focus.is_some() && queue {
            self.input.give_back(&text);
            self.notify(super::actions::SUBAGENT_QUEUE_REFUSAL);
            return None;
        }
        if !self.fits_one_message(&text) {
            return None;
        }
        let images = self.input.take_attached();
        let pastes = self.input.take_pastes();
        self.send_prompt(text, images, pastes, queue, self.focus);
        None
    }

    /// Whether `text`, just taken from the draft, goes in one message with
    /// its pastes and images. When it does not, it is back in the draft and
    /// the user knows why.
    fn fits_one_message(&mut self, text: &str) -> bool {
        let fits = self.input.taken_fits(text);
        if !fits {
            self.input.give_back(text);
            self.push_error(format!(
                "The message was not sent, because it is too large. {}",
                crate::image::room()
            ));
        }
        fits
    }

    /// Say that the agent on screen has finished and takes no input.
    pub(crate) fn notify_read_only_prompt(&mut self) {
        let agent = self.focused_agent().unwrap_or("the agent");
        let text = format!("{agent} has finished. You can steer an agent only while it runs.");
        self.notify(text);
    }

    /// Resolve an `InputAction::QueuePrompt`: send the draft to run
    /// after the run in flight. Idle it does nothing, so a stray Tab
    /// never sends a prompt.
    fn queue_prompt(&mut self) -> Option<AppExit> {
        if self.is_run_in_flight()
            && let Some(text) = self.input.take_prompt()
        {
            return self.handle_submit(text, true);
        }
        None
    }

    /// Resolve an `InputAction::SteerNow`: stop the run in flight and
    /// send the draft as the next run. In an agent's view it steers, as
    /// `enter` does: an agent takes no prompt once stopped. A command
    /// runs as one. Idle it does nothing, like queueing.
    fn steer_now(&mut self) -> Option<AppExit> {
        if !self.is_run_in_flight() {
            return None;
        }
        let text = self.input.take_prompt()?;
        if text.starts_with('/') || self.focus.is_some() || self.mcp_expands(&text) {
            return self.handle_submit(text, false);
        }
        if !self.fits_one_message(&text) {
            return None;
        }
        let images = self.input.take_attached();
        let pastes = self.input.take_pastes();
        let pending = view::PendingPrompt {
            text: text
                .lines()
                .map(str::trim)
                .find(|line| !line.is_empty())
                .unwrap_or("[image]")
                .to_owned(),
            queued: true,
        };
        if let Err(SendError(RunRequest::SteerNow {
            text,
            images,
            pastes,
        })) = self.send_request(RunRequest::SteerNow {
            text,
            images,
            pastes,
        }) {
            self.restore_submission(None, text, images, &pastes);
            self.push_error("The prompt was not sent, because kage's worker has stopped.");
            return None;
        }
        self.follow();
        // It runs before anything queued, right after the steers the
        // stop hands back.
        let at = self.pending.partition_point(|(_, p)| !p.queued);
        self.pending.insert(at, (None, pending));
        None
    }

    /// Resolve an `InputAction::RecallPrompt`: take the newest pending
    /// prompt of the focused session back out of the engine queue. The
    /// row leaves when the engine confirms what it popped.
    fn recall_prompt(&mut self) {
        let session = self.focus;
        let Some(at) = self.pending.iter().rposition(|(s, _)| *s == session) else {
            return;
        };
        let delivery = if self.pending[at].1.queued {
            kage_core::protocol::Delivery::Queue
        } else {
            kage_core::protocol::Delivery::Steer
        };
        if self
            .send_request(RunRequest::RecallPrompt { session, delivery })
            .is_err()
        {
            self.push_error("The prompt was not taken back, because kage's worker has stopped.");
        }
    }

    /// Send a prompt to the engine and follow the conversation to its
    /// end. The user block appears when the engine delivers it. During
    /// a run that happens later, so until then it shows as a pending
    /// row above the input. Steers are listed before queued prompts,
    /// the order the engine delivers them in. A prompt for an agent
    /// `session` goes to that agent, and its row shows in that agent's
    /// view.
    pub(crate) fn send_prompt(
        &mut self,
        text: String,
        images: Vec<crate::image::AttachedImage>,
        pastes: Box<[Paste]>,
        queue: bool,
        session: Option<kage_core::SessionId>,
    ) {
        let opening = session.is_none() && self.opening.is_some();
        let pending = (opening || self.session_running(session)).then(|| view::PendingPrompt {
            text: text
                .lines()
                .map(str::trim)
                .find(|line| !line.is_empty())
                .unwrap_or("[image]")
                .to_owned(),
            queued: queue,
        });
        let submit = RunRequest::Submit {
            text,
            images,
            pastes,
            queue,
            session,
        };
        if let Err(SendError(RunRequest::Submit {
            text,
            images,
            pastes,
            session,
            ..
        })) = self.send_request(submit)
        {
            self.restore_submission(session, text, images, &pastes);
            self.push_error("The prompt was not sent, because kage's worker has stopped.");
            return;
        }
        self.follow();
        if let Some(pending) = pending {
            let at = if pending.queued {
                self.pending.len()
            } else {
                self.pending.partition_point(|(_, p)| !p.queued)
            };
            self.pending.insert(at, (session, pending));
        }
    }

    /// Put a prompt the worker never received back into its draft, text
    /// above what is already there and its images and pastes attached
    /// again.
    fn restore_submission(
        &mut self,
        session: Option<kage_core::SessionId>,
        text: String,
        images: Vec<crate::image::AttachedImage>,
        pastes: &[Paste],
    ) {
        let mut content = Vec::with_capacity(images.len() + 1);
        if !text.is_empty() {
            content.push(kage_core::Content::Text { text });
        }
        content.extend(pastes.iter().map(|paste| kage_core::Content::Text {
            text: paste.inline(),
        }));
        content.extend(images.into_iter().map(|image| kage_core::Content::Image {
            source: image.source,
            mime: image.mime,
        }));
        if !content.is_empty() {
            self.restore_prompt_into_draft(session, content);
        }
    }

    /// Resolve an `InputAction::RunShell`: send the command to the
    /// worker, which paints its own shell block, so no user block is
    /// pushed here, and follow the conversation to its end. It runs in
    /// the main session, so an agent view goes back to the main one. A
    /// finished agent view has no input to submit, so it takes no
    /// shell command.
    pub(crate) fn handle_shell(&mut self, text: String) {
        if self.focused_read_only() {
            self.notify_read_only_prompt();
            return;
        }
        self.set_focus(None);
        match self.send_request(RunRequest::RunShell(text)) {
            Ok(()) => self.follow(),
            Err(err) => {
                if let SendError(RunRequest::RunShell(text)) = err {
                    self.input.restore_shell_command(&text);
                }
                self.push_error("The command did not run, because kage's worker has stopped.");
            }
        }
    }

    pub(crate) fn apply(&mut self, action: InputAction) -> Option<AppExit> {
        match action {
            InputAction::Submit(text) => return self.handle_submit(text, false),
            InputAction::QueuePrompt => return self.queue_prompt(),
            InputAction::SteerNow => return self.steer_now(),
            InputAction::RecallPrompt => self.recall_prompt(),
            InputAction::Escape => return self.escalate(keys::Trigger::Esc),
            InputAction::RunShell(text) => self.handle_shell(text),
            InputAction::DroppedStaleAttach => {
                self.notify("The attached image was dropped, because the prompt is empty.");
            }
            InputAction::Scroll(delta) => self.scroll_by(delta),
            InputAction::ScrollToTop => self.set_scroll(0),
            InputAction::ScrollToBottom => self.follow(),
            InputAction::ToggleFold => self.toggle_last_fold(),
            InputAction::UnfoldAll => self.set_all_folds(false),
            InputAction::FoldAll => self.set_all_folds(true),
            InputAction::NextDiffPage => self.turn_diff_page(1),
            InputAction::PrevDiffPage => self.turn_diff_page(-1),
            InputAction::Cancel => {
                self.trip_cancel();
            }
            InputAction::OpenModelPicker => self.open_model_picker(),
            InputAction::OpenIvyPicker => self.open_ivy_file_picker(),
            InputAction::FocusPrev => {
                lock(&self.buffer).focus_prev();
            }
            InputAction::FocusNext => {
                lock(&self.buffer).focus_next();
            }
            InputAction::OpenSessionPicker => {
                // Always this directory's sessions first. A directory
                // with none still opens the empty picker when other
                // directories have some, so Ctrl+A is one key away
                // instead of the picker silently listing every project.
                if let Some(lister) = self.session_lister.as_ref() {
                    let items = lister(false);
                    let elsewhere = items.is_empty() && !lister(true).is_empty();
                    self.session_scope_all = false;
                    self.show_session_picker(items, elsewhere);
                }
            }
            InputAction::BeginCommand => {
                self.cmdline = Some(CommandLine::new());
            }
            InputAction::EnterMode(_) => {}
            InputAction::Yank => self.yank_screen_selection(),
            InputAction::ClearSelection => self.clear_selection(),
            InputAction::EnterVisual => self.enter_visual_mode(),
            InputAction::VisualLeft => self.move_visual_cursor(0, -1),
            InputAction::VisualRight => self.move_visual_cursor(0, 1),
            InputAction::VisualUp => self.move_visual_cursor(-1, 0),
            InputAction::VisualDown => self.move_visual_cursor(1, 0),
            InputAction::VisualLineStart => self.snap_visual_cursor_x(0),
            InputAction::VisualLineEnd => self.snap_visual_cursor_x(i32::MAX),
            InputAction::YankFocusedBlock => self.yank_focused_block(),
            InputAction::BeginSearch => self.begin_search(),
            InputAction::SearchNext => self.jump_to_search_match(true),
            InputAction::SearchPrev => self.jump_to_search_match(false),
            InputAction::CyclePane => {
                self.input.toggle_focused_pane();
            }
            InputAction::FocusPane(pane) => {
                self.input.set_focused_pane(pane);
            }
            InputAction::CycleThinkingLevel => {
                let _ = self.send_request(RunRequest::CycleThinkingLevel);
            }
            InputAction::TogglePlanMode => {
                let on = !self.plan_mode();
                let _ = self.send_request(RunRequest::PlanMode { on });
            }
            InputAction::CyclePermissionMode => self.cycle_permission_mode(),
            InputAction::OpenHelp => self.open_help(),
            InputAction::OpenJumpPicker => self.open_jump_picker(),
            InputAction::SearchHistory => self.open_prompt_history(),
            InputAction::OpenCommandPalette => self.open_command_palette(),
            InputAction::OpenAgents => self.open_agents(),
            InputAction::AttachClipboardImage => {
                if self.focused_read_only() {
                    self.notify_read_only_image();
                } else {
                    self.request_clipboard_attach();
                }
            }
        }
        None
    }

    /// Send a request to the worker. The channel is unbounded, so the
    /// only failure is a dropped receiver - the worker thread has
    /// stopped - which is reported here. The error carries the
    /// request back, so a caller that would otherwise lose user input
    /// can restore it; an action that silently vanishes reads as a
    /// program hang.
    pub(crate) fn send_request(&mut self, req: RunRequest) -> Result<(), SendError<RunRequest>> {
        let moves_session = matches!(
            &req,
            RunRequest::NewSession
                | RunRequest::ResumeSession(_)
                | RunRequest::CloneSession
                | RunRequest::SwitchSession(_)
        );
        match self.requests.send(req) {
            Ok(()) => {
                self.expected_session_changes += usize::from(moves_session);
                Ok(())
            }
            Err(err) => {
                self.notify("The request was not sent, because kage's worker has stopped.");
                Err(err)
            }
        }
    }

    /// True while a modal overlay owns the screen. While one is open,
    /// mouse events must not reach the buffer underneath: scrolling
    /// would move invisible content and clicks would change focus
    /// under a dialog. The context menu is deliberately excluded: it
    /// is itself driven by mouse events. The inline band is not modal:
    /// it owns only its own rect, which [`Self::handle_mouse_event`]
    /// hit-tests first, so the transcript above stays live. Its action
    /// menu is modal and gates the pointer.
    pub(crate) fn modal_open(&self) -> bool {
        self.plugin_overlay.is_some()
            || self
                .ivy
                .as_ref()
                .is_some_and(|panel| panel.is_open() && panel.menu().is_some())
            || self.settings_overlay.is_some()
            || self.keys_overlay.is_some()
            || self.session_tree.is_some()
            || self.cmdline.is_some()
            || self.search_line.is_some()
            || self.help_overlay.is_some()
            || self.notifications_overlay.is_some()
            || self.todo_list_overlay.is_some()
            || self.approval_panel.is_some()
    }

    /// Dispatch one crossterm mouse event. While a modal overlay is
    /// open every event is swallowed so scrolling or clicking cannot
    /// act on the hidden buffer (the context menu is the exception:
    /// it is mouse-driven and stays live). The inline band owns only
    /// its own rect: a click there selects a candidate, and any other
    /// mouse event inside it is consumed, except the rest of a
    /// selection drag that started elsewhere. Otherwise scroll moves the
    /// buffer (and closes any context menu so it cannot hang in
    /// mid-air); a right press opens the context menu; a left press
    /// either feeds the open menu or starts the normal selection
    /// gesture.
    pub(crate) fn handle_mouse_event(&mut self, mouse: ratatui::crossterm::event::MouseEvent) {
        use ratatui::crossterm::event::MouseButton;
        if self.modal_open() {
            self.mouse_drag_anchor = None;
            self.input_press = None;
        }
        if self.context_menu.is_none() && self.modal_open() {
            return;
        }
        if self.context_menu.is_none()
            && self.mouse_drag_anchor.is_none()
            && self.input_press.is_none()
            && self.ivy_open()
            && self.ivy_area.width > 0
            && self
                .ivy_area
                .contains(ratatui::layout::Position::new(mouse.column, mouse.row))
        {
            if matches!(mouse.kind, MouseEventKind::Down(MouseButton::Left))
                && let Some(panel) = self.ivy.as_mut()
            {
                panel.click(self.ivy_area, mouse.row);
            }
            return;
        }
        match mouse.kind {
            MouseEventKind::ScrollUp => {
                self.context_menu = None;
                self.scroll_by(-MOUSE_SCROLL_LINES);
            }
            MouseEventKind::ScrollDown => {
                self.context_menu = None;
                self.scroll_by(MOUSE_SCROLL_LINES);
            }
            MouseEventKind::Down(MouseButton::Right) => {
                self.open_context_menu(mouse.column, mouse.row);
            }
            MouseEventKind::Down(MouseButton::Left) => {
                if self.context_menu.is_some() {
                    self.context_menu_click(mouse.column, mouse.row);
                } else {
                    self.mouse_down(mouse.row, mouse.column);
                }
            }
            MouseEventKind::Drag(MouseButton::Left) => {
                self.mouse_drag(mouse.row, mouse.column);
            }
            MouseEventKind::Up(MouseButton::Left) => self.mouse_up(mouse.row),
            _ => {}
        }
    }

    /// Mouse left-button press: anchor a virtual-row selection at
    /// the click position. Any prior selection (and its captured
    /// text) is dropped. Focus snaps to whichever block sits under
    /// the click so subsequent keyboard gestures act on it. A press on a
    /// pinned agent row focuses that agent instead, and one on the input
    /// box puts the cursor there.
    pub(crate) fn mouse_down(&mut self, row: u16, col: u16) {
        if let Some(&(_, session)) = self.pinned_hits.iter().find(|(r, _)| *r == row) {
            self.focus_agent(session);
            return;
        }
        if self.pinned_summary_hit == Some(row) {
            self.open_agents();
            return;
        }
        if self.press_input(row, col) {
            return;
        }
        // A press on the `new output below` mark snaps back to the
        // bottom and re-arms follow instead of starting a selection.
        if lock(&self.buffer).mark_hit_at(row, col) {
            self.follow();
            return;
        }
        self.captured_rows.clear();
        let mut buf = lock(&self.buffer);
        let area_y = buf.last_area_y();
        let area_height = buf.last_area_height();
        if row < area_y || row >= area_y.saturating_add(area_height) {
            // Click landed outside the buffer rectangle. Anything
            // below the buffer is the input card or modeline; the
            // top status row is above. Clicks below the buffer
            // focus the input pane (vim-style window focus); top
            // status clicks leave focus alone.
            self.screen_selection = None;
            self.mouse_drag_anchor = None;
            if row >= area_y.saturating_add(area_height) {
                self.input.set_focused_pane(Pane::Input);
            }
            return;
        }
        // Modeless typing always goes to the input, so only vim mode
        // moves keyboard focus to the buffer on a click.
        if !self.input.is_modeless() {
            self.input.set_focused_pane(Pane::Buffer);
        }
        let on_buffer = !self.input.is_modeless() && self.input.mode() == Mode::Normal;
        let vrow = buf
            .last_virtual_top()
            .saturating_add(usize::from(row - area_y));
        self.screen_selection = Some(((vrow, col), (vrow, col)));
        let block = buf.block_at_screen_row(row);
        let selects = buf.focus().is_some() || on_buffer;
        if let Some(idx) = block.filter(|_| selects) {
            buf.focus_in_place(idx);
        }
        self.mouse_drag_anchor = Some((block, false));
    }

    /// Mouse drag while left-button is held: extend the selection
    /// cursor to the virtual-row under `(row, col)`. A drag above or
    /// below the buffer area scrolls one line toward it and extends
    /// the selection to the row that scrolled in. At either end of the
    /// conversation it clamps to the closest visible row instead.
    ///
    /// A drag that started in the input box selects its text instead.
    pub(crate) fn mouse_drag(&mut self, row: u16, col: u16) {
        if let Some((from, _)) = self.input_press {
            let to = self.input_cell(row, col);
            self.input.select(from, to);
            self.input_press = Some((from, true));
            return;
        }
        let Some((anchor, _)) = self.screen_selection else {
            return;
        };
        let mut buf = lock(&self.buffer);
        let area_y = buf.last_area_y();
        let area_height = buf.last_area_height();
        if area_height == 0 {
            return;
        }
        let last_visible_row = area_y.saturating_add(area_height).saturating_sub(1);
        let top = buf.scroll().unwrap_or_else(|| buf.last_virtual_top());
        let vrow = if row < area_y && top > 0 {
            buf.set_scroll(top - 1);
            top - 1
        } else if row > last_visible_row && !buf.is_following() {
            buf.set_scroll(top + 1);
            top + usize::from(area_height)
        } else {
            top + usize::from(row.clamp(area_y, last_visible_row) - area_y)
        };
        self.screen_selection = Some((anchor, (vrow, col)));
        if let Some((_, ref mut dragged)) = self.mouse_drag_anchor {
            *dragged = true;
        }
    }

    /// Mouse left-button release: a non-dragged release on a block's
    /// header row toggles fold and clears the just-anchored
    /// zero-width selection; a dragged release copies the highlighted
    /// selection straight to the clipboard without waiting for `y`.
    /// The toggle pins the viewport, so the header stays under the
    /// pointer instead of the bottom-anchored view pushing it up.
    ///
    /// Text selected in the input box is copied too and stays selected,
    /// so the next key can replace or delete it.
    pub(crate) fn mouse_up(&mut self, row: u16) {
        if let Some((_, dragged)) = self.input_press.take() {
            if let Some(text) = self.input.selected_text().filter(|_| dragged) {
                self.copy_and_tell(&text);
            }
            self.refresh_input_completion();
            return;
        }
        let Some((block, dragged)) = self.mouse_drag_anchor.take() else {
            return;
        };
        if dragged {
            // The render after the final drag event already captured
            // every selected row into `captured_rows`, so this sees
            // the same state a `y` press would: extract, copy, clear.
            self.yank_screen_selection();
            return;
        }
        // Plain click: clear the zero-width selection we anchored on
        // press, then maybe toggle a fold on the header row.
        self.clear_selection();
        let Some(anchor_idx) = block else {
            return;
        };
        let mut buf = lock(&self.buffer);
        if buf.screen_top_of(anchor_idx) == Some(row) {
            if buf.is_following() {
                let top = buf.last_virtual_top();
                buf.set_scroll(top);
            }
            buf.toggle_fold(anchor_idx);
        }
    }

    /// Take a press at `row` and `col` when it is on the input box: focus
    /// it and put the cursor there. Returns whether it was.
    fn press_input(&mut self, row: u16, col: u16) -> bool {
        let on_box = self
            .input_area
            .contains(ratatui::layout::Position::new(col, row));
        if !on_box || self.keyboard_modal_open() {
            return false;
        }
        self.clear_selection();
        self.mouse_drag_anchor = None;
        self.input.set_focused_pane(Pane::Input);
        let cell = self.input_cell(row, col);
        self.input.click(cell.0);
        if self.input.mode() == Mode::Insert {
            lock(&self.buffer).set_focus(None);
        }
        self.input_press = Some((cell, false));
        true
    }

    /// The character of the prompt under a screen cell. See
    /// [`view::input_cell`].
    fn input_cell(&self, row: u16, col: u16) -> (usize, usize) {
        let body = view::input_body_area(self.input_area);
        view::input_cell(&self.input, body, row, col)
    }

    pub(crate) fn scroll_by(&mut self, delta: i32) {
        let mut buf = lock(&self.buffer);
        // Positive delta = move toward newest (increment the absolute
        // anchor); negative = toward oldest (decrement). Anchor on the
        // last painted viewport top so a pinned viewport stays exactly
        // where the user is reading while content streams in below;
        // while following, the anchor is the previous frame's top
        // (bottom row), so a scroll wheel tick detaches from there.
        let anchor = buf.scroll().unwrap_or_else(|| buf.last_virtual_top());
        let current = i64::try_from(anchor).unwrap_or(i64::MAX);
        let target = (current + i64::from(delta)).max(0);
        let clamped = usize::try_from(target).unwrap_or(0);
        buf.scroll_to(clamped);
        drop(buf);
        if clamped == 0 && delta < 0 {
            self.request_older_history();
        }
    }

    pub(crate) fn set_scroll(&mut self, scroll: usize) {
        lock(&self.buffer).scroll_to(scroll);
        if scroll == 0 {
            self.request_older_history();
        }
    }

    /// Ask the host for the next older page once the viewport reaches
    /// the top. The store ignores the request while a page is in flight
    /// or the start is reached. Only the main transcript pages: an
    /// agent view is built from live updates and has no stored page.
    fn request_older_history(&mut self) {
        if self.acp_feed.is_none() || self.focus.is_some() {
            return;
        }
        let _ = self.send_request(RunRequest::LoadHistory {
            session: self.active_session,
        });
    }

    pub(crate) fn follow(&mut self) {
        let mut buf = lock(&self.buffer);
        buf.set_focus(None);
        buf.follow();
    }

    /// Fold or unfold the selected block, else the last one on screen
    /// that opens. A block opens downward from its header and closes to
    /// it. One that is off the screen is selected too, which shows it.
    pub(crate) fn toggle_last_fold(&mut self) {
        let mut buf = lock(&self.buffer);
        let Some(idx) = buf.fold_target() else {
            return;
        };
        if let Some((top, _)) = buf.block_virtual_rows(idx) {
            let view = buf.last_virtual_top();
            if buf.is_following() || top < view {
                buf.set_scroll(top.min(view));
            }
        } else {
            buf.set_focus(Some(idx));
        }
        buf.toggle_fold(idx);
    }

    fn turn_diff_page(&mut self, delta: isize) {
        lock(&self.buffer).turn_diff_page(delta);
    }

    pub(crate) fn set_all_folds(&mut self, folded: bool) {
        let mut buf = lock(&self.buffer);
        buf.set_all_folded(folded);
    }

    /// Read-only borrow of the input state. Tests use this to assert
    /// mode transitions without driving a real terminal.
    #[must_use]
    pub fn input(&self) -> &InputState {
        &self.input
    }

    /// Apply a key directly without going through crossterm. Used by
    /// tests and by external command handlers that want to
    /// drive the modal state machine programmatically.
    pub fn handle_key(&mut self, key: ratatui::crossterm::event::KeyEvent) -> Option<AppExit> {
        self.dispatch_key(key)
    }

    /// Force a redraw onto an arbitrary terminal. Tests use this with
    /// [`ratatui::backend::TestBackend`] to capture the rendered frame.
    pub fn render_into<B>(&mut self, terminal: &mut ratatui::Terminal<B>) -> Result<(), TuiError>
    where
        B: ratatui::backend::Backend,
        B::Error: std::error::Error + Send + Sync + 'static,
    {
        self.paint(terminal)
    }
}
