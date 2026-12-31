//! The App run loop, frame draw, and run-state queries.

use std::io;

use crossbeam_channel::{Receiver, select_biased};

use super::*;

use crate::overlay::widget::paint_modal;
use crate::terminal::InputReader;

impl App {
    /// The main session's transcript the App draws now, which an ACP
    /// connection swaps as it adopts sessions.
    #[must_use]
    pub fn root_buffer(&self) -> SharedBuffer {
        Arc::clone(&self.root_buffer)
    }

    /// Drive the event loop until the user quits. Returns the exit
    /// reason. The caller is expected to drop the [`Tui`] (which
    /// restores the terminal) before printing anything to stdout.
    /// Dispatch terminal-suspending chords, wait for input, engine
    /// events and deadlines, and drive the worker.
    #[expect(clippy::too_many_lines, reason = "the whole event loop")]
    pub fn run(&mut self, tui: &mut Tui) -> Result<AppExit, TuiError> {
        // Shortest gap between two paints driven by engine events, so a
        // burst of streamed deltas repaints at most once per frame.
        const FRAME: Duration = Duration::from_millis(16);
        let input = InputReader::spawn()?;
        self.forward_engine_events();
        let mut engine = Some(self.wake.1.clone());
        let fresh = crate::view::motion() && lock(&self.buffer).blocks().is_empty();
        self.greeting = fresh.then(Instant::now);
        // Always paint once before the steady-state loop.
        let mut last_buffer_version = self.buffer_version();
        let mut last_notification_revision = self.notification_revision();
        let mut last_frame = crate::view::animation_frame();
        let mut last_draw = Instant::now();
        let mut needs_redraw = true;
        self.color_depth = tui.color_depth();
        loop {
            if self.apply_option_changes() {
                needs_redraw = true;
            }
            if let Some(enable) = self.pending_mouse_capture.take() {
                tui.set_mouse_capture(enable);
            }
            self.drain_clipboard_attach();
            if self.drain_acp_feed() {
                needs_redraw = true;
            }
            if self.drain_model_choices() {
                needs_redraw = true;
            }
            if self.drain_start_sessions() {
                needs_redraw = true;
            }
            // Dialog + theme drains can mutate the visible screen
            // (overlay open, theme swap). Without this, the worker
            // pushes a select request from a /command, we
            // open the overlay, but `needs_redraw` is still false and
            // the loop waits until the user happens to press a key.
            // Force a paint on the next pass.
            if self.drain_plugin_dialog() {
                needs_redraw = true;
            }
            if self.drain_engine_events() {
                needs_redraw = true;
            }
            if self.refresh_highlights() {
                needs_redraw = true;
            }
            if self.preview_selected_theme() {
                needs_redraw = true;
            }
            let now = Instant::now();
            if lock(&self.buffer).show_more(now) {
                needs_redraw = true;
            }
            if self.tick_ivy_preview(now) {
                needs_redraw = true;
            }
            if self.escalation.is_some_and(|(_, until)| until <= now) {
                self.escalation = None;
                needs_redraw = true;
            }
            if self.keymap_deadline().is_some_and(|at| at <= now) {
                needs_redraw = true;
                if let Some(exit) = self.apply_keeping_read_only_draft(|app| app.tick_keymap(now)) {
                    if let Some(state) = self.active_dialog.take() {
                        let _ = state.reply().send(None);
                    }
                    return Ok(exit);
                }
                self.refresh_input_completion();
            }
            if self.notification_revision() != last_notification_revision {
                needs_redraw = true;
            }
            if needs_redraw {
                let notification_revision = self.notification_revision();
                self.draw(tui)?;
                last_draw = Instant::now();
                last_buffer_version = self.draw_snapshot_version;
                last_notification_revision = notification_revision;
                last_frame = crate::view::animation_frame();
                needs_redraw = false;
            }
            // A frame drawn inside the reparse throttle shows the stale
            // render of the streaming block. Wake when the reparse is
            // due so the new text paints within a frame of it.
            let reparse_at = lock(&self.buffer)
                .stream_reparse_at()
                .filter(|at| *at > last_draw);
            // Timers and the spinner tick with no input or deltas, so a
            // run in flight wakes about once per spinner frame.
            // Computed once and reused for the redraw gate below;
            // `has_running_tool_call` locks the buffer and scans every
            // block, so calling it twice per iteration is wasteful.
            let animating = self.opening.is_some()
                || self.greeting.is_some()
                || self.is_working()
                || self.is_run_in_flight()
                || self.has_running_tool_call();
            let tick = if animating {
                // 50ms keeps the spinner and the timers moving, and
                // shaves the worst-case lag after `working` flips false
                // (e.g. after a cancel takes effect) so the spinner
                // stops effectively at once. The redraw it may trigger
                // is gated on actual visible change below.
                Duration::from_millis(50)
            } else {
                // 200ms idle wake (5 Hz) picks up state that worker and
                // plugin threads change without waking the loop: plugin
                // dialogs, hot-reload snapshots, plugin output, clipboard
                // reads and host log lines. A 1s wake felt frozen: after
                // a /command that opened a dialog, the
                // overlay would not appear until the next keypress. The
                // redraw gate below still skips repaints when nothing
                // visible changed.
                Duration::from_millis(200)
            };
            let mut deadline = Instant::now() + tick;
            // A flash leaves the prompt's rule on its own.
            if let Some(until) = self.flash_deadline() {
                deadline = deadline.min(until);
                needs_redraw |= until <= Instant::now();
            }
            // A pending key sequence resolves at its timeout even when
            // no further key arrives.
            if let Some(keymap_deadline) = self.keymap_deadline() {
                deadline = deadline.min(keymap_deadline);
            }
            // The popup with the next keys opens a moment after the last
            // key of a pending sequence.
            if let Some(at) = self.next_keys_at().filter(|at| last_draw < *at) {
                deadline = deadline.min(at);
                needs_redraw |= at <= Instant::now();
            }
            // An armed quit and the cleared-draft note lapse on their
            // own, and the footer hint changes with them.
            if let Some((_, until)) = self.escalation {
                deadline = deadline.min(until);
            }
            if let Some(at) = reparse_at {
                deadline = deadline.min(at);
            }
            if let Some(at) = lock(&self.buffer).show_more_at() {
                deadline = deadline.min(at);
            }
            if let Some(at) = self.ivy_preview_deadline() {
                deadline = deadline.min(at);
            }
            if let Some(event) = wait(input.events(), &mut engine, deadline, last_draw + FRAME) {
                // Only events that can change the screen set the
                // redraw flag. `Moved` mouse events (the terminal
                // reports one per pixel of travel while capture is
                // on) and focus flips mutate nothing visible, and
                // repainting per event would pin a core.
                match event? {
                    Event::Key(key) if key.kind == KeyEventKind::Press => {
                        log_key_event(&key);
                        needs_redraw = true;
                        // `Ctrl+G` suspends the terminal for an
                        // external editor, so it bypasses dispatch.
                        if self.external_edit_key(key) {
                            self.edit_in_external_editor(tui);
                        } else if let Some(exit) = self.dispatch_key(key) {
                            if let Some(state) = self.active_dialog.take() {
                                let _ = state.reply().send(None);
                            }
                            return Ok(exit);
                        }
                        // `:login` defers here: only this loop
                        // owns the [`Tui`] it suspends.
                        if self.consume_pending_login(tui) {
                            needs_redraw = true;
                        }
                    }
                    Event::Paste(text) => {
                        needs_redraw = true;
                        self.handle_paste(&text);
                    }
                    Event::Mouse(mouse) => {
                        if !matches!(mouse.kind, MouseEventKind::Moved) {
                            needs_redraw = true;
                        }
                        self.handle_mouse_event(mouse);
                    }
                    Event::Resize(_, _) => {
                        // Width changed; every cached height is
                        // measured against the prior width and is
                        // now stale.
                        needs_redraw = true;
                        let mut buf = lock(&self.buffer);
                        buf.invalidate_all_heights();
                    }
                    _ => {}
                }
                input.resume();
            } else if self.buffer_version() != last_buffer_version
                || reparse_at.is_some_and(|at| at <= Instant::now())
            {
                // Another thread changed the buffer, or a streaming
                // reparse came due. Engine events wait for the drain
                // at the top of the loop.
                needs_redraw = true;
            }
            // Periodic-wake fallthrough: while the agent is mid-turn or
            // a tool is in-flight, the only thing that changes without
            // a buffer mutation is the modeline spinner, and it only
            // advances on a 100ms cadence. Repaint solely when its
            // frame index has actually moved since the last paint, so a
            // static buffer during a long tool call (build, test run,
            // sleep) costs ~10 redraws/s rather than one per 50ms wake,
            // and never repaints a byte-identical frame.
            if let Some(at) = self.greeting {
                needs_redraw = true;
                if at.elapsed() >= crate::view::GREETING {
                    self.greeting = None;
                }
            }
            if !needs_redraw && animating {
                let now = crate::view::animation_frame();
                if now != last_frame {
                    last_frame = now;
                    needs_redraw = true;
                }
            }
        }
    }

    /// Move the engine events onto a thread that passes them back
    /// through `engine_rx` and signals each arrival on the App's wake
    /// channel, so the run loop can wait on them next to terminal
    /// input.
    fn forward_engine_events(&mut self) {
        let Some(source) = self.engine_rx.take() else {
            return;
        };
        let (tx, rx) = std::sync::mpsc::channel();
        let wake_tx = self.wake.0.clone();
        self.engine_rx = Some(rx);
        std::thread::spawn(move || {
            for envelope in source {
                if tx.send(envelope).is_err() {
                    break;
                }
                let _ = wake_tx.try_send(());
            }
        });
    }

    /// Use `wake` as the event loop's wake channel, for a thread that
    /// changes what the App draws without sending it an event, such as
    /// an ACP connection folding a transcript. Its sender pings with
    /// `try_send`; a full channel already holds a wake.
    pub fn set_wake(
        &mut self,
        wake: (
            crossbeam_channel::Sender<()>,
            crossbeam_channel::Receiver<()>,
        ),
    ) {
        self.wake = wake;
    }

    /// True when the worker has marked the [`crate::usage::SessionUsage`]
    /// snapshot as `working`. The render path uses it to drive the
    /// spinner and the working row; the event loop uses it to force
    /// periodic redraws so they animate.
    pub(crate) fn is_working(&self) -> bool {
        self.session_usage.as_ref().is_some_and(|h| lock(h).working)
    }

    /// Read the buffer's current mutation counter without holding
    /// the lock across the rest of the loop.
    pub(crate) fn buffer_version(&self) -> u64 {
        lock(&self.buffer).version()
    }

    /// Recompute `search_match_set` when stale (pattern changed or
    /// buffer version moved) and clear it when no pattern is active.
    /// Blocks that enter or leave the set drop their render caches,
    /// which bake in the match rule. Call before `search_matches`.
    /// Streaming deltas inside the re-parse throttle window skip the
    /// rescan: the match list may lag the live text by one window,
    /// which the counter and jump already tolerate.
    pub(crate) fn refresh_search_matches(&mut self) {
        let Some(pattern) = self.search_pattern.as_deref() else {
            if !self.search_match_set.is_empty() {
                let mut buf = lock(&self.buffer);
                for &idx in &self.search_match_set {
                    buf.invalidate_height(idx);
                }
            }
            self.search_match_set.clear();
            self.search_match_pattern.clear();
            return;
        };
        let pattern_changed = pattern != self.search_match_pattern;
        let version = self.buffer_version();
        if !pattern_changed
            && version != self.search_match_version
            && lock(&self.buffer).stream_edits_pending()
        {
            return;
        }
        if pattern_changed || version != self.search_match_version {
            let mut buf = lock(&self.buffer);
            let matches = buf.match_indices(pattern);
            let old = &self.search_match_set;
            let entered = matches.iter().filter(|i| old.binary_search(i).is_err());
            let left = old.iter().filter(|i| matches.binary_search(i).is_err());
            for &idx in entered.chain(left) {
                buf.invalidate_height(idx);
            }
            self.search_match_version = buf.version();
            drop(buf);
            self.search_match_set = matches;
            self.search_match_pattern = pattern.to_owned();
        }
    }

    /// Cached block indices matching the active pattern, in buffer
    /// order. Empty when no search is active. Call
    /// `refresh_search_matches` first.
    pub(crate) fn search_matches(&self) -> &[usize] {
        &self.search_match_set
    }

    /// True when there's at least one in-flight tool call. The
    /// renderer ticks its timer, so the loop repaints even when
    /// otherwise idle.
    pub(crate) fn has_running_tool_call(&self) -> bool {
        lock(&self.buffer).has_running_tool_call()
    }

    /// Emit a DECSCUSR cursor-shape escape if the desired shape for
    /// the current mode + pane focus differs from the last shape we
    /// emitted. Reapplying the same shape every frame causes some
    /// terminals (kitty, mlterm) to flicker the cursor briefly.
    pub(crate) fn sync_cursor_style(&mut self) {
        use ratatui::crossterm::cursor::SetCursorStyle;
        let pane_focused = self.input.focused_pane() == Pane::Input;
        let key = (self.input.mode(), pane_focused, self.input.is_modeless());
        if self.last_cursor_style == Some(key) {
            return;
        }
        // Only vim insert mode keeps the bar, as vim does. The buffer
        // pane hides the input cursor, so it hands the shape back to
        // the terminal's own default.
        let style = match key {
            (_, false, _) => SetCursorStyle::DefaultUserShape,
            (Mode::Insert, true, false) => SetCursorStyle::SteadyBar,
            (_, true, _) => SetCursorStyle::SteadyBlock,
        };
        let _ = ratatui::crossterm::execute!(std::io::stdout(), style);
        self.last_cursor_style = Some(key);
    }

    pub(crate) fn draw(&mut self, tui: &mut Tui) -> Result<(), TuiError> {
        crate::terminal::keep_blocking();
        self.sync_cursor_style();
        self.paint(tui.terminal())
    }

    /// Paint one frame into `terminal`: the chrome, the buffer and
    /// every open overlay.
    #[expect(clippy::too_many_lines, reason = "one frame, drawn in order")]
    pub(crate) fn paint<B>(&mut self, terminal: &mut ratatui::Terminal<B>) -> Result<(), TuiError>
    where
        B: ratatui::backend::Backend,
        B::Error: std::error::Error + Send + Sync + 'static,
    {
        let width = terminal
            .size()
            .map_err(|err| TuiError::Io(std::io::Error::other(err.to_string())))?
            .width;
        self.settle_notifications(width);
        // Enforce the scrollback cap before anything reads block
        // indices: compaction shifts them, and its version bump makes
        // the search-match list below rebuild against the new numbering.
        lock(&self.buffer).trim_scrollback();
        // compute_search_match_count locks self.buffer internally; do
        // it BEFORE we hold the lock or we'll deadlock the moment a
        // search is active.
        let search_match_count = self.compute_search_match_count();
        let search_match_set = if self.search_pattern.is_some() {
            Some(self.search_matches().to_vec())
        } else {
            None
        };
        let render_width = terminal.size().map_or(80, |r| r.width.max(1));
        let branch = self.branch();
        let (mut buffer, buffer_version) = self.take_draw_snapshot();
        let todos = view::todo::from_blocks(buffer.blocks());
        let mut session_usage = self.session_usage_snapshot();
        if self.focus.is_some()
            && let Some(usage) = session_usage.as_mut()
        {
            usage.working = self.is_run_in_flight();
        }
        let hint = self.footer_hint();
        let activity = self.activity_label(&buffer, render_width);
        let title = self
            .slots
            .as_ref()
            .and_then(|slots| lock(&slots.ui_state()).session_title.clone());
        let model_id = self.model_id(session_usage.as_ref());
        let model_label = self.model_label(model_id.as_deref());
        let start_keys = self.start_keys();
        let agents_listed = self.ivy_surface == Some(IvySurface::Agents) && self.ivy_open();
        let agents_key = self.key_label("OpenAgents").filter(|_| !agents_listed);
        let plan_placeholder =
            self.plan_mode()
                .then(|| match self.key_label("CyclePermissionMode") {
                    Some(key) => format!("Describe what to plan ({key} leaves plan mode)"),
                    None => "Describe what to plan".to_owned(),
                });
        self.refresh_agents_list();
        self.refresh_usage_list();
        if self.todo_list_overlay.is_some() {
            let strip = crate::view::todo::from_blocks(buffer.blocks());
            if let Some(overlay) = self.todo_list_overlay.as_mut() {
                overlay.set_strip(&strip);
            }
        }
        let cwd = self
            .completion_workdir
            .as_ref()
            .map(|dir| dir.display().to_string());
        let cmdline = self.cmdline.as_ref();
        let agent_rows = if agents_listed {
            Vec::new()
        } else {
            self.agent_rows()
        };
        let pending: Vec<view::PendingPrompt> = self
            .pending
            .iter()
            .filter(|(session, _)| *session == self.focus)
            .map(|(_, p)| p.clone())
            .collect();
        let breadcrumb = self.breadcrumb();
        // A finished agent cannot be messaged, so its view gives the
        // input's rows to the transcript.
        let read_only = self.focused_read_only();
        let placeholder = self.agent_placeholder().or(plan_placeholder);
        let agents_total = if agents_listed {
            0
        } else {
            self.agents_under_view()
        };
        let (unread_notifications, unread_errors, flash) = {
            let notifications = lock(&self.notifications);
            (
                notifications.unread_count(),
                notifications
                    .history
                    .iter()
                    .any(|entry| entry.unread && entry.level == NoticeLevel::Error),
                notifications.current_flash().cloned(),
            )
        };
        let status = view::StatusCtx {
            model: model_label.as_deref(),
            session_id: self.status_session_id.as_deref(),
            title: title.as_deref(),
            search_pattern: self.search_pattern.as_deref(),
            search_match_set: search_match_set.as_deref(),
            search_line: self.search_line.as_ref(),
            search_match_count,
            plugin_status: &self.plugin_status_cache,
            slots: self.slot_frame(render_width),
            hint: Some(hint.as_str()),
            activity: activity.as_deref(),
            cwd: cwd.as_deref(),
            branch: branch.as_deref(),
            model_id: model_id.as_deref(),
            start: self.start_info.as_ref(),
            greeting: self.greeting.map(|at| at.elapsed()),
            start_keys,
            pending: &pending,
            agents: &agent_rows,
            agents_total,
            agents_key: agents_key.as_deref(),
            breadcrumb: breadcrumb.as_ref(),
            placeholder: placeholder.as_deref(),
            command_end: self.draft_command_end(),
            flash: flash.as_ref(),
            unread_notifications,
            unread_errors,
        };
        let screen_selection = self.screen_selection;
        let mut captured_rows = std::mem::take(&mut self.captured_rows);
        // The autocomplete popup yields to every modal layer; it only
        // paints during plain input editing.
        let show_completion = self.input_completion.is_some()
            && !read_only
            && self.cmdline.is_none()
            && self.search_line.is_none()
            && !self.ivy_open()
            && self.settings_overlay.is_none()
            && self.keys_overlay.is_none()
            && self.session_tree.is_none()
            && self.todo_list_overlay.is_none()
            && self.approval_panel.is_none()
            && self.help_overlay.is_none()
            && self.notifications_overlay.is_none()
            && self.plugin_overlay.is_none();
        let next_keys = self.next_keys(Instant::now());
        let agents_band = self.ivy_surface == Some(IvySurface::Agents);
        let ivy = self.ivy.as_mut();
        let settings_overlay = self.settings_overlay.as_mut();
        let keys_overlay = self.keys_overlay.as_mut();
        let session_tree = self.session_tree.as_mut();
        let help_overlay = self.help_overlay.as_mut();
        let notifications_overlay = self.notifications_overlay.as_mut();
        let todo_list_overlay = self.todo_list_overlay.as_mut();
        let plugin_overlay = self.plugin_overlay.as_mut();
        let approval = self
            .approval_panel
            .as_ref()
            .map(|panel| (panel, self.permission_queue.len()));
        let input_completion = if show_completion {
            self.input_completion.as_ref()
        } else {
            None
        };
        let context_menu = self.context_menu.as_ref();
        let input = &self.input;
        let color_depth = self.color_depth;
        let mut pinned_area = ratatui::layout::Rect::default();
        let mut ivy_area = ratatui::layout::Rect::default();
        let mut input_area = ratatui::layout::Rect::default();
        terminal
            .draw(|frame| {
                let area = frame.area();
                let mut heights = view::chrome_heights(
                    &status,
                    session_usage.as_ref(),
                    input,
                    area.width,
                    &todos,
                );
                if let Some((panel, _)) = approval {
                    heights.input = panel.height(area.width, area.height);
                } else if read_only {
                    heights.input = 0;
                }
                if approval.is_none() && read_only {
                    heights.activity += view::activity_height(&status);
                }
                let show_band = (approval.is_none() || agents_band)
                    && ivy.as_ref().is_some_and(|panel| panel.is_open());
                if show_band {
                    heights.ivy = IvyPanel::band_height(area);
                    heights.ivy = crate::layout::clamp_ivy_height(area, heights);
                } else if approval.is_none()
                    && let Some(cmdline) = cmdline
                {
                    heights.ivy = crate::view::cmdline_band_height(area, cmdline);
                    heights.ivy = crate::layout::clamp_ivy_height(area, heights);
                }
                let regions = split(area, heights);
                ivy_area = regions.ivy;
                let mut view_regions = regions;
                // The completion popup anchors to the
                // input box, below the pinned agents and pending rows.
                let mut box_regions = regions;
                if approval.is_some() || read_only {
                    view_regions.input.height = 0;
                } else {
                    let pinned_rows = view::pinned_area_rows(&agent_rows, agents_total);
                    let (agents, _, input_box) =
                        view::split_input(regions.input, pinned_rows, status.pending.len());
                    pinned_area = agents;
                    box_regions.input = input_box;
                    input_area = input_box;
                }
                view::render(
                    frame,
                    view_regions,
                    &mut buffer,
                    input,
                    cmdline,
                    &status,
                    screen_selection,
                    &mut captured_rows,
                    session_usage.as_ref(),
                    if show_band { ivy } else { None },
                );
                if let Some(approval) = approval {
                    let usage = session_usage.as_ref();
                    view::render_approval(frame, regions.input, approval, input, &status, usage);
                }
                // Dialogs open on the input box and share its upper edge.
                let on_box = approval.is_none() && !read_only;
                let bottom = box_regions.input.y + u16::from(on_box);
                let above_input = ratatui::layout::Rect::new(
                    area.x,
                    regions.buffer.y,
                    area.width,
                    bottom.saturating_sub(regions.buffer.y),
                );
                if let Some(settings) = settings_overlay {
                    paint_modal(frame, settings, above_input, on_box);
                }
                if let Some(keys) = keys_overlay {
                    paint_modal(frame, keys, above_input, on_box);
                }
                if let Some(tree) = session_tree {
                    paint_modal(frame, tree, above_input, on_box);
                }
                if let Some(todos) = todo_list_overlay {
                    paint_modal(frame, todos, above_input, on_box);
                }
                if let Some(notifications) = notifications_overlay {
                    paint_modal(frame, notifications, above_input, on_box);
                }
                if let Some(help) = help_overlay {
                    paint_modal(frame, help, above_input, on_box);
                }
                if let Some(completion) = input_completion {
                    completion.render(frame, box_regions);
                }
                if let Some((pending, rows)) = &next_keys {
                    view::which_key::render(frame, above_input, on_box, pending, rows);
                }
                if let Some(menu) = context_menu {
                    menu.render(frame, regions.buffer);
                }
                if let Some(overlay) = plugin_overlay {
                    paint_modal(frame, overlay.as_mut(), above_input, on_box);
                }
                color_depth.apply(frame.buffer_mut());
                view::strip_decoration(frame.buffer_mut());
            })
            .map_err(|err| TuiError::Io(std::io::Error::other(err.to_string())))?;
        // Merge renderer-owned state (caches, clamped scroll, last-frame
        // geometry) from the snapshot back into the live buffer. The
        // mutex is never held across the paint itself. Then park the
        // drawn snapshot: an unchanged version redraws it verbatim.
        lock(&self.buffer).merge_render_state(&buffer);
        self.park_draw_snapshot(buffer, buffer_version);
        self.captured_rows = captured_rows;
        self.ivy_area = ivy_area;
        self.input_area = input_area;
        if input_area.width > 0 {
            let body = view::input_body_area(input_area);
            let top = view::input_scroll_offset(&self.input, body);
            self.input.set_top(top);
        }
        self.pinned_hits = (pinned_area.y..pinned_area.bottom())
            .zip(view::pinned_shown_agents(&agent_rows))
            .map(|(row, agent)| (row, agent.session))
            .collect();
        // The summary row is the pinned area's last one, and a click on
        // it opens the agents list.
        self.pinned_summary_hit = view::pinned_summary_hit(&agent_rows, agents_total, pinned_area);
        Ok(())
    }

    /// Produce the buffer to draw on and the live version it was
    /// taken at. When the live buffer is untouched since the last
    /// draw (and no stream reparse is pending), the parked snapshot
    /// is returned instead of deep-cloning every block again; on a
    /// large resumed session that clone dominates idle-frame cost.
    /// A fresh clone is already warm: every draw merges its renderer
    /// caches back into the live buffer before parking.
    pub(crate) fn take_draw_snapshot(&mut self) -> (crate::Buffer, u64) {
        let (live_version, stream_pending) = {
            let live = lock(&self.buffer);
            (live.version(), live.stream_edits_pending())
        };
        let reuse = !stream_pending && self.draw_snapshot_version == live_version;
        match self.draw_snapshot.take() {
            Some(snap) if reuse => (snap, live_version),
            _ => {
                let live = lock(&self.buffer);
                (live.clone(), live.version())
            }
        }
    }

    /// Park a drawn snapshot for [`Self::take_draw_snapshot`] to
    /// hand back on the next unchanged frame.
    pub(crate) fn park_draw_snapshot(&mut self, buffer: crate::Buffer, version: u64) {
        self.draw_snapshot_version = version;
        self.draw_snapshot = Some(buffer);
    }
}

/// Block until terminal input arrives or `deadline` passes. An engine
/// wake-up ends the wait at `frame_at` instead, so engine events paint
/// at once after a quiet spell and at most once per frame in a burst.
/// A closed engine channel is dropped from later waits.
fn wait(
    input: &Receiver<io::Result<Event>>,
    engine: &mut Option<Receiver<()>>,
    mut deadline: Instant,
    frame_at: Instant,
) -> Option<io::Result<Event>> {
    let idle = crossbeam_channel::never();
    let mut woken = false;
    loop {
        let engine_arm = engine.as_ref().filter(|_| !woken).unwrap_or(&idle);
        let open = select_biased! {
            recv(input) -> event => {
                return Some(event.unwrap_or_else(|_| {
                    Err(io::Error::other("kage stopped reading the keyboard."))
                }));
            }
            recv(engine_arm) -> wake => wake.is_ok(),
            default(deadline.saturating_duration_since(Instant::now())) => return None,
        };
        if !open {
            *engine = None;
        }
        woken = true;
        deadline = deadline.min(frame_at);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const LONG: Duration = Duration::from_secs(30);

    #[test]
    fn input_wins_over_a_waiting_engine_event() {
        let (input_tx, input) = crossbeam_channel::bounded(1);
        let (wake_tx, wake) = crossbeam_channel::bounded(1);
        input_tx.send(Ok(Event::FocusGained)).unwrap();
        wake_tx.send(()).unwrap();
        let now = Instant::now();
        let event = wait(&input, &mut Some(wake), now + LONG, now);
        assert!(matches!(event, Some(Ok(Event::FocusGained))));
    }

    #[test]
    fn an_engine_event_ends_the_wait_at_the_frame() {
        let (_input_tx, input) = crossbeam_channel::bounded(1);
        let (wake_tx, wake) = crossbeam_channel::bounded(1);
        wake_tx.send(()).unwrap();
        let mut engine = Some(wake);
        let start = Instant::now();
        let frame_at = start + Duration::from_millis(20);
        assert!(wait(&input, &mut engine, start + LONG, frame_at).is_none());
        assert!(Instant::now() >= frame_at);
        assert!(start.elapsed() < LONG);
        assert!(engine.is_some());
    }

    #[test]
    fn a_closed_engine_channel_is_dropped() {
        let (_input_tx, input) = crossbeam_channel::bounded(1);
        let (_, wake) = crossbeam_channel::bounded::<()>(1);
        let mut engine = Some(wake);
        let now = Instant::now();
        assert!(wait(&input, &mut engine, now + LONG, now).is_none());
        assert!(engine.is_none());
    }
}
