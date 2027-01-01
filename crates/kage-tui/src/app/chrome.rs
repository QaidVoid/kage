//! Footer hints, the working row, the pinned agent list and the
//! other chrome around the conversation.

use super::*;

/// The swarm item of `node`, capped so a whole-sentence item leaves
/// the card's live activity and stats room on the same line.
fn swarm_item(node: &kage_core::protocol::AgentNode) -> String {
    const ITEM_CAP: usize = 64;
    let Some(item) = node.swarm.as_ref().map(|s| s.item.trim()) else {
        return String::new();
    };
    if item.chars().count() <= ITEM_CAP {
        return item.to_owned();
    }
    let cut: String = item.chars().take(ITEM_CAP - 1).collect();
    format!("{cut}\u{2026}")
}

/// The name a row shows for the agent of `node`, tagged `bg` when it
/// runs in the background.
fn tagged_name(node: &kage_core::protocol::AgentNode) -> String {
    if node.background {
        format!("{} bg", node.agent)
    } else {
        node.agent.clone()
    }
}

/// How long the footer trusts a branch it read.
const BRANCH_TTL: Duration = Duration::from_secs(3);

/// The branch checked out in the git repository that holds `dir`, read
/// from its `HEAD`. A linked worktree's `.git` file names its git
/// directory, which is resolved against the worktree root. `None`
/// outside a repository and on a detached `HEAD`, as in a jj
/// repository.
fn git_branch(dir: &std::path::Path) -> Option<String> {
    let dot_git = dir
        .ancestors()
        .map(|d| d.join(".git"))
        .find(|p| p.exists())?;
    let git_dir = match std::fs::read_to_string(&dot_git) {
        Ok(link) => {
            let target = std::path::Path::new(link.strip_prefix("gitdir:")?.trim());
            dot_git.parent()?.join(target)
        }
        Err(_) => dot_git,
    };
    let head = std::fs::read_to_string(git_dir.join("HEAD")).ok()?;
    head.trim()
        .strip_prefix("ref: refs/heads/")
        .map(str::to_owned)
}

/// Whether the agent of `node` is queued or running.
fn is_live(node: &kage_core::protocol::AgentNode) -> bool {
    use kage_core::protocol::AgentState;
    matches!(node.state, AgentState::Queued | AgentState::Running)
}

impl App {
    /// The branch the `cwd` component shows, reread once
    /// [`BRANCH_TTL`] has passed.
    pub(crate) fn branch(&mut self) -> Option<String> {
        let dir = self.completion_workdir.as_deref()?;
        let fresh = self
            .branch
            .as_ref()
            .is_some_and(|(read, _)| read.elapsed() < BRANCH_TTL);
        if !fresh {
            self.branch = Some((Instant::now(), git_branch(dir)));
        }
        self.branch.as_ref().and_then(|(_, branch)| branch.clone())
    }

    /// Snapshot the slot specs for one frame and report the frame's
    /// width and editor mode to the plugin runtime.
    pub(crate) fn slot_frame(&self, width: u16) -> kage_plugin::SlotSpecs {
        let Some(slots) = &self.slots else {
            return kage_plugin::SlotSpecs::default();
        };
        slots.report(width, mode_label(self.input.mode()));
        slots.specs()
    }

    /// The hint for an armed quit or rewind, when one is live: the
    /// next `esc` opens the rewind picker, the next `ctrl+c` quits
    /// (stopping any live agents with it).
    fn escalation_hint(&mut self) -> Option<String> {
        let now = Instant::now();
        let note = self.escalation.filter(|(_, until)| *until > now)?;
        if matches!(note, (crate::app::keys::Escalation::RewindArmed, _)) {
            return Some("esc again to rewind".to_owned());
        }
        let live = self.live_agents_under_main();
        Some(match live {
            0 => "ctrl+c again to quit".to_owned(),
            1 => "ctrl+c again to quit and stop 1 agent".to_owned(),
            n => format!("ctrl+c again to quit and stop {n} agents"),
        })
    }

    /// What the keys do while a message, or text of the prompt outside
    /// Visual mode, is selected.
    fn selection_hint(&self) -> Option<String> {
        if self.input.mode() != Mode::Visual && self.input.selected_range().is_some() {
            let parts = ["type to replace", "backspace to delete", "esc to go back"];
            return Some(parts.join(HINT_SEP));
        }
        let buffer = lock(&self.buffer);
        buffer.focus()?;
        let mut parts = vec!["up/down to move"];
        parts.extend(buffer.focus_folded().map(|folded| {
            if folded {
                "enter to open"
            } else {
                "enter to close"
            }
        }));
        parts.push("esc to go back");
        Some(parts.join(HINT_SEP))
    }

    /// The footer hint: the pending keys of a mapping sequence, else
    /// the keys of the open panel or overlay, else what the next keys
    /// do in the current state. Kept short so it fits at 80 columns
    /// next to the session facts: while the main session has agents,
    /// the key that lists them takes the place of the queue or help
    /// hint of a run in flight.
    pub(crate) fn footer_hint(&mut self) -> String {
        let keys = self.sequencer.pending();
        if !keys.is_empty() {
            return format!("{} ...", crate::keymap::key_labels(keys));
        }
        if let Some(hint) = self.layer_hint() {
            return hint;
        }
        if let Some(hint) = self.escalation_hint() {
            return hint;
        }
        if let Some(hint) = self.selection_hint() {
            return hint;
        }
        let live = self.live_agents_under_main();
        let working = self.is_run_in_flight();
        let draft = !self.input.text().is_empty();
        if self.input.shell_armed() {
            return if draft {
                "enter to run the command"
            } else {
                "backspace to leave shell mode"
            }
            .to_owned();
        }
        let label =
            |app: &mut Self, action, what| app.key_label(action).map(|key| format!("{key} {what}"));
        let queue = label(self, "QueuePrompt", "for after the run").filter(|_| working);
        let now = label(self, "SteerNow", "steers now").filter(|_| working && draft);
        let recall = self
            .pending
            .iter()
            .any(|(s, _)| *s == self.focus)
            .then(|| "up to edit pending".to_owned());
        if !draft
            && recall.is_none()
            && let Some(hint) = self.agent_hint(working)
        {
            return hint;
        }
        let agents = label(self, "OpenAgents", "for agents").filter(|_| live > 0);
        let (queue, agents, now) = (queue.as_deref(), agents.as_deref(), now.as_deref());
        let mut parts: Vec<&str> = Vec::new();
        if working && (self.input.is_modeless() || self.input.mode() == Mode::Insert) {
            if draft {
                parts.extend(recall.as_deref());
                parts.push("enter queues");
                parts.extend(now);
            } else {
                parts.extend(recall.as_deref().or(agents.or(queue)));
            }
            parts.push(if self.input.is_modeless() {
                "esc to interrupt"
            } else {
                "ctrl+c to interrupt"
            });
            return parts.join(HINT_SEP);
        }
        if self.input.is_modeless() {
            if draft {
                parts.extend(["enter to send", "shift+enter for a newline"]);
            } else if self.search_pattern.is_some() {
                parts.extend(["esc to clear the search", "? for shortcuts"]);
            } else {
                parts.extend(agents);
                parts.push("? for shortcuts");
                if agents.is_none() {
                    parts.push("/ for commands");
                }
            }
            return parts.join(HINT_SEP);
        }
        let help = label(self, "OpenHelp", "for shortcuts");
        let commands = label(self, "BeginCommand", "for commands");
        match self.input.mode() {
            Mode::Normal => {
                if working {
                    parts.push("ctrl+c to interrupt");
                }
                parts.push("i to type");
                parts.extend(agents.filter(|_| !draft).or(help.as_deref()));
                if !working && !draft {
                    parts.extend(commands.as_deref());
                }
            }
            Mode::Insert => {
                if draft {
                    parts.extend(["enter to send", "esc for normal mode"]);
                } else {
                    parts.extend(agents);
                    parts.push("esc for normal mode");
                }
            }
            Mode::Visual => parts.push("esc to leave visual mode"),
        }
        parts.join(HINT_SEP)
    }

    /// The footer hint of the highest layer above the editor that
    /// takes the keys: an overlay, the inline band, a line editor, or
    /// the completion popup.
    fn layer_hint(&self) -> Option<String> {
        use crate::overlay::OverlayWidget;
        if let Some(overlay) = self.plugin_overlay.as_deref() {
            return Some(overlay.footer_hint().to_owned());
        }
        if let Some(panel) = &self.approval_panel {
            return Some(panel.hint());
        }
        let overlay: Option<&dyn OverlayWidget> = if let Some(s) = &self.settings_overlay {
            Some(s)
        } else if let Some(k) = &self.keys_overlay {
            Some(k)
        } else if let Some(t) = &self.session_tree {
            Some(t)
        } else if let Some(n) = &self.notifications_overlay {
            Some(n)
        } else if let Some(h) = &self.help_overlay {
            Some(h)
        } else if let Some(t) = &self.todo_list_overlay {
            Some(t)
        } else if let Some(panel) = self.ivy.as_ref().filter(|panel| panel.is_open()) {
            Some(panel)
        } else {
            None
        };
        if let Some(overlay) = overlay.filter(|_| self.context_menu.is_none()) {
            return Some(overlay.footer_hint().to_owned());
        }
        let parts: &[&str] = if self.context_menu.is_some() {
            &["enter to run", "esc to close"]
        } else if self.cmdline.is_some() {
            &["tab to complete", "enter to run", "esc to close"]
        } else if self.search_line.is_some() {
            &["up/down for matches", "enter to keep", "esc to cancel"]
        } else if self.input_completion.is_some() {
            &["enter to complete", "esc to close"]
        } else {
            return None;
        };
        Some(parts.join(HINT_SEP))
    }

    /// The footer hint of an agent view with an empty draft: how to
    /// steer the agent, go back and stop it while `working`. A finished
    /// agent is read-only and only goes back. `None` in the main view
    /// and in visual mode.
    fn agent_hint(&self, working: bool) -> Option<String> {
        self.focus?;
        let stop = "ctrl+c to stop";
        let parts = match (self.input.is_modeless(), self.input.mode(), working) {
            (false, Mode::Visual, _) => return None,
            (true, _, false) | (false, Mode::Normal, false) => vec!["esc to go back"],
            (false, Mode::Insert, false) => vec!["ctrl+c to go back"],
            (true, _, true) => vec!["enter steers", "esc back", "ctrl+c stops"],
            (false, Mode::Insert, true) => vec!["enter to steer", stop],
            (false, Mode::Normal, true) => vec!["ctrl+c stops", "esc back", "i to type"],
        };
        Some(parts.join(HINT_SEP))
    }

    /// The key that runs `action` in the current editing state, as
    /// `ctrl+p`. A mapping from `kage.config.stav` wins over
    /// the defaults. Cached per keymap generation and editing state.
    pub(crate) fn key_label(&mut self, action: &'static str) -> Option<String> {
        let keymap = lock(&self.keymap);
        let state = self.edit_state();
        let key = (keymap.generation(), state);
        if self.key_labels.key != Some(key) {
            self.key_labels = KeyLabels {
                key: Some(key),
                labels: Vec::new(),
            };
        }
        if let Some((_, label)) = self.key_labels.labels.iter().find(|(a, _)| *a == action) {
            return label.clone();
        }
        let modes = state.modes();
        let entries = keymap.entries();
        let runs = |e: &&kage_core::keymap::Entry<'_>| {
            modes.contains(&e.mode)
                && matches!(e.mapping.rhs, Rhs::Action { name, .. } if name == action)
        };
        let label = entries
            .iter()
            .filter(runs)
            .find(|e| e.mapping.user_owned())
            .or_else(|| entries.iter().find(runs))
            .map(|e| crate::keymap::key_labels(e.lhs));
        self.key_labels.labels.push((action, label.clone()));
        label
    }

    /// The working row text while another session opens, or while a
    /// run of the session on screen is in flight: what it is doing, the
    /// run's elapsed time, the tokens it received so far and, in the
    /// main view when the next key would reach the editor with an empty
    /// draft, the key that interrupts the run. At `width` columns what
    /// it is doing is cut first, so the time and the key stay.
    pub(crate) fn activity_label(&self, buffer: &crate::Buffer, width: u16) -> Option<String> {
        use kage_core::protocol::AgentState;
        if self.focus.is_none()
            && let Some(at) = self.opening
        {
            return Some(format!("Opening session ({}s)", at.elapsed().as_secs()));
        }
        let started = match self.focus {
            None => self.run_started?,
            Some(session) => {
                self.agents
                    .get(session)
                    .filter(|n| n.state == AgentState::Running)?
                    .started?
            }
        };
        let approving = self.pending_permission.is_some();
        let asking = self
            .pending_permission
            .as_ref()
            .is_some_and(|p| p.tool == kage_core::protocol::ASK_USER_QUESTION_TOOL);
        let doing = if asking {
            "Waiting for your answer".to_owned()
        } else if approving {
            "Waiting for your approval".to_owned()
        } else {
            self.current_work(buffer)
        };
        let elapsed = started.elapsed();
        let elapsed = if elapsed.as_secs() < 60 {
            format!("{}s", elapsed.as_secs())
        } else {
            view::tool_view::format_elapsed(u64::try_from(elapsed.as_millis()).unwrap_or(u64::MAX))
        };
        let received = buffer.received().map_or_else(String::new, |tokens| {
            format!(", \u{2193} {} tokens", crate::usage::format_tokens(tokens))
        });
        let spent = format!("{elapsed}{received}");
        let tail = if self.focus.is_some() || approving || !self.input.text().is_empty() {
            format!(" ({spent})")
        } else {
            let key = if self.input.is_modeless() {
                "esc"
            } else {
                "ctrl+c"
            };
            format!(" ({spent}, {key} to interrupt)")
        };
        let room = usize::from(width).saturating_sub(ACTIVITY_CHROME + tail.chars().count());
        let doing = view::truncate_to_width(&doing, room, "...");
        Some(format!("{doing}{tail}"))
    }

    /// How many foreground agents directly under the session on screen
    /// are queued or running: the ones its run waits for. Their own
    /// agents are theirs to wait for, and background agents nobody's.
    fn live_agents(&self) -> usize {
        self.view_root().map_or(0, |root| {
            self.agents
                .under(root)
                .into_iter()
                .filter(|(depth, node)| *depth == 1 && !node.background && is_live(node))
                .count()
        })
    }

    /// How many agents of the main session, at any depth and in the
    /// background or not, are queued or running.
    pub(crate) fn live_agents_under_main(&self) -> usize {
        self.active_session.map_or(0, |main| {
            self.agents
                .under(main)
                .into_iter()
                .filter(|(_, node)| is_live(node))
                .count()
        })
    }

    /// What the current run is doing, from the newest blocks back to
    /// the prompt that started it: running a tool, thinking, waiting
    /// for its live agents, or just working. A running tool shows only
    /// its verb, since the call row above already names the target. A
    /// running `swarm` call reports batch progress instead.
    fn current_work(&self, buffer: &crate::Buffer) -> String {
        use crate::view::tool_view::{ToolPhase, describe, plural};
        if self.focus.is_none()
            && let Some((summarized, _)) = self.compacting
        {
            return format!(
                "Compacting {} {}",
                summarized,
                plural(summarized, "turn", "turns")
            );
        }
        for block in buffer.blocks().iter().rev() {
            match block.as_ref() {
                crate::Block::User { .. } => break,
                crate::Block::ToolCall {
                    name,
                    phase: ToolPhase::Running,
                    ..
                } if name == "agent" => {}
                crate::Block::ToolCall {
                    call_id,
                    name,
                    input,
                    phase: ToolPhase::Running,
                    ..
                } if name == "swarm" => {
                    return self.swarm_work(call_id).unwrap_or_else(|| {
                        let label = describe(name, input);
                        format!("{} {}", label.verb_live, label.target)
                            .trim_end()
                            .to_owned()
                    });
                }
                crate::Block::ToolCall {
                    name,
                    input,
                    phase: ToolPhase::Running,
                    ..
                } => return describe(name, input).verb_live.to_owned(),
                crate::Block::Thinking { live: true, .. } if self.live_agents() == 0 => {
                    return "Thinking".to_owned();
                }
                _ => {}
            }
        }
        match self.live_agents() {
            0 => "Working".to_owned(),
            1 => "Waiting for 1 agent".to_owned(),
            n => format!("Waiting for {n} agents"),
        }
    }

    /// Batch progress for the running `swarm` call `call_id`, from
    /// its children in the agent tree. `None` while no child is known
    /// yet, so the plain tool label shows instead. The description
    /// stays off: the call row right above already names the batch.
    fn swarm_work(&self, call_id: &str) -> Option<String> {
        use kage_core::protocol::AgentState;
        let root = self.view_root()?;
        let children: Vec<_> = self
            .agents
            .under(root)
            .into_iter()
            .filter(|(depth, n)| *depth == 1 && n.tool_call_id.0 == call_id)
            .map(|(_, n)| n)
            .collect();
        if children.is_empty() {
            return None;
        }
        let total = children
            .iter()
            .find_map(|n| n.swarm.as_ref().map(|s| s.total as usize))
            .filter(|total| *total > 0)
            .unwrap_or(children.len());
        let done = children
            .iter()
            .filter(|n| n.state == AgentState::Done)
            .count();
        let running = children
            .iter()
            .filter(|n| n.state == AgentState::Running)
            .count();
        let mut text = format!("Swarm {done}/{total} done");
        if running > 0 {
            use std::fmt::Write as _;
            let _ = write!(text, " \u{b7} {running} running");
        }
        Some(text)
    }

    /// The pinned list: the queued, running and waiting agents under
    /// the session on screen in tree order, with what each does now.
    /// Direct agents follow the order of their cards in the
    /// conversation, which can differ from the order they started in.
    /// Empty while the approval panel is open.
    pub(crate) fn agent_rows(&self) -> Vec<view::AgentRow> {
        use kage_core::protocol::AgentState;
        let Some(root) = self.view_root().filter(|_| self.approval_panel.is_none()) else {
            return Vec::new();
        };
        let cards: std::collections::HashMap<String, usize> = lock(&self.buffer)
            .blocks()
            .iter()
            .enumerate()
            .filter_map(|(i, block)| match block.as_ref() {
                crate::Block::ToolCall { call_id, name, .. } if name == "agent" => {
                    Some((call_id.clone(), i))
                }
                _ => None,
            })
            .collect();
        let mut card = usize::MAX;
        let mut nodes: Vec<_> = self
            .agents
            .under(root)
            .into_iter()
            .map(|(depth, node)| {
                if depth == 1 {
                    card = cards
                        .get(&node.tool_call_id.0)
                        .copied()
                        .unwrap_or(usize::MAX);
                }
                (card, depth, node)
            })
            .collect();
        nodes.sort_by_key(|(card, _, _)| *card);
        nodes
            .into_iter()
            .filter_map(|(_, depth, node)| {
                let state = match node.state {
                    AgentState::Queued => view::AgentRowState::Queued,
                    AgentState::Running if node.waiting > 0 => view::AgentRowState::Waiting,
                    AgentState::Running => view::AgentRowState::Running,
                    AgentState::Done | AgentState::Failed | AgentState::Cancelled => return None,
                };
                let activity = match (state, self.agent_buffers.get(&node.session)) {
                    (view::AgentRowState::Running, Some(buffer)) => {
                        super::engine::agent_activity(&lock(buffer))
                    }
                    _ => String::new(),
                };
                Some(view::AgentRow {
                    session: node.session,
                    depth,
                    background: node.background,
                    agent: node.agent.clone(),
                    description: node.description.clone(),
                    item: swarm_item(node),
                    state,
                    activity,
                    elapsed_ms: node
                        .elapsed()
                        .map(|t| u64::try_from(t.as_millis()).unwrap_or(u64::MAX)),
                })
            })
            .collect()
    }

    /// How many agents sit under the session on screen, live or
    /// finished. The pinned list's summary row names them while none
    /// is live, so finished ones stay reachable through their list.
    pub(crate) fn agents_under_view(&self) -> usize {
        self.view_root()
            .map_or(0, |root| self.agents.under(root).len())
    }

    /// The agents list's rows: the main session, then every agent under
    /// it in tree order, live or finished. The main row counts the main
    /// session alone, so the rows add up to the footer's totals in the
    /// main view.
    pub(crate) fn agents_list_rows(&self) -> Vec<crate::overlay::AgentsRow> {
        use crate::overlay::{AgentsRow, AgentsRowState};
        use kage_core::protocol::AgentState;
        let Some(main) = self.active_session else {
            return Vec::new();
        };
        let ms = |d: std::time::Duration| u64::try_from(d.as_millis()).unwrap_or(u64::MAX);
        let usage = self.main_usage().unwrap_or_default();
        let running = self.session_running(None);
        let title = self
            .slots
            .as_ref()
            .and_then(|slots| lock(&slots.ui_state()).session_title.clone())
            .or_else(|| first_prompt(&lock(&self.root_buffer)))
            .unwrap_or_else(|| "main session".to_owned());
        let mut rows = vec![AgentsRow {
            session: None,
            depth: 0,
            name: "kage".to_owned(),
            title,
            item: String::new(),
            state: if running {
                AgentsRowState::Running
            } else {
                AgentsRowState::Idle
            },
            activity: String::new(),
            error: None,
            model: usage.model.clone(),
            thinking: usage.thinking_level,
            elapsed_ms: self
                .run_started
                .filter(|_| running)
                .map(|t| ms(t.elapsed())),
            usage: kage_core::TokenUsage {
                input: usage.input_tokens,
                output: usage.output_tokens,
                cache_read: usage.cache_read_tokens,
                cache_write: usage.cache_write_tokens,
            },
            cost: usage.total_cost,
            cost_status: usage.cost_status,
            tool_calls: None,
        }];
        rows.extend(self.agents.under(main).into_iter().map(|(depth, node)| {
            let state = match node.state {
                AgentState::Queued => AgentsRowState::Queued,
                AgentState::Running if node.waiting > 0 => AgentsRowState::Waiting,
                AgentState::Running => AgentsRowState::Running,
                AgentState::Done => AgentsRowState::Done,
                AgentState::Failed => AgentsRowState::Failed,
                AgentState::Cancelled => AgentsRowState::Stopped,
            };
            let activity = match (state, self.agent_buffers.get(&node.session)) {
                (AgentsRowState::Running, Some(buffer)) => {
                    super::engine::agent_activity(&lock(buffer))
                }
                _ => String::new(),
            };
            AgentsRow {
                session: Some(node.session),
                depth,
                name: tagged_name(node),
                title: node.description.clone(),
                item: swarm_item(node),
                state,
                activity,
                error: node
                    .error
                    .clone()
                    .filter(|_| state == AgentsRowState::Failed),
                model: node.model.clone(),
                thinking: node.thinking,
                elapsed_ms: node.elapsed().map(ms),
                usage: node.usage.total,
                cost: node.usage.cost,
                cost_status: node.usage.cost_status,
                tool_calls: Some(node.tool_calls),
            }
        }));
        rows
    }

    /// What the `breadcrumb` component shows for the agent on screen:
    /// its ancestry, task, state, time, tokens and tool count. `None` in
    /// the main view.
    pub(crate) fn breadcrumb(&self) -> Option<view::Breadcrumb> {
        use kage_core::protocol::AgentState;
        let node = self.agents.get(self.focus?)?;
        let mut trail = vec![node.agent.clone()];
        let mut parent = node.parent;
        while let Some(up) = self.agents.get(parent) {
            trail.insert(0, up.agent.clone());
            parent = up.parent;
        }
        let state = match node.state {
            AgentState::Queued => "queued",
            AgentState::Running if node.waiting > 0 => "waiting",
            AgentState::Running => "running",
            AgentState::Done => "done",
            AgentState::Failed => "failed",
            AgentState::Cancelled => "stopped",
        };
        Some(view::Breadcrumb {
            trail,
            description: node.description.clone(),
            state,
            elapsed_ms: node
                .elapsed()
                .map(|d| u64::try_from(d.as_millis()).unwrap_or(u64::MAX)),
            tokens: node.usage.total.input + node.usage.total.output,
            tool_calls: if node.restored {
                self.agent_buffers.get(&node.session).map_or(0, |buffer| {
                    let calls = lock(buffer)
                        .blocks()
                        .iter()
                        .filter(|b| matches!(b.as_ref(), crate::Block::ToolCall { .. }))
                        .count();
                    u32::try_from(calls).unwrap_or(u32::MAX)
                })
            } else {
                node.tool_calls
            },
        })
    }

    /// The empty draft's placeholder in an agent view: steer the agent
    /// while it runs, else message it, or say that an agent of a
    /// resumed session cannot be messaged. `None` in the main view.
    pub(crate) fn agent_placeholder(&self) -> Option<String> {
        let agent = self.focused_agent()?;
        (!self.focused_read_only()).then(|| format!("Steer {agent}"))
    }

    /// The active model's id: the engine's last report, else the
    /// model the host started with.
    pub(crate) fn model_id(&self, usage: Option<&crate::usage::SessionUsage>) -> Option<String> {
        match usage.map(|u| u.model.as_str()).filter(|m| !m.is_empty()) {
            Some(id) => Some(id.to_owned()),
            None => self.status_model.as_ref().map(|m| lock(m).clone()),
        }
    }

    /// The model picker's label for the model `id`, else the id.
    pub(crate) fn model_label(&self, id: Option<&str>) -> Option<String> {
        let id = id?;
        let label = self
            .model_choices
            .iter()
            .find(|item| item.value == id)
            .map_or(id, |item| item.label.as_str());
        Some(label.to_owned())
    }

    /// Keys for the start card's change hints, while it shows.
    pub(crate) fn start_keys(&mut self) -> view::StartKeys {
        view::StartKeys {
            model: self.key_label("OpenModelPicker"),
            thinking: self.key_label("CycleThinkingLevel"),
            sessions: self.key_label("OpenSessionPicker"),
        }
    }
}

/// Separator between the parts of a footer hint.
const HINT_SEP: &str = " \u{B7} ";

/// Columns the input box's upper edge needs beside the run status: its
/// corners and spaces, the vim mode and the gaps between them.
const ACTIVITY_CHROME: usize = 14;

/// Labels from [`App::key_label`], valid for one keymap generation and
/// editing state.
#[derive(Debug, Default)]
pub(crate) struct KeyLabels {
    key: Option<(u64, EditState)>,
    labels: Vec<(&'static str, Option<String>)>,
}

/// The first line of the first prompt in `buffer`, which names a
/// session until its title arrives.
fn first_prompt(buffer: &crate::Buffer) -> Option<String> {
    buffer
        .blocks()
        .iter()
        .find_map(|block| match block.as_ref() {
            crate::Block::User { text } => text
                .lines()
                .map(str::trim)
                .find(|line| !line.is_empty())
                .map(str::to_owned),
            _ => None,
        })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    #[test]
    fn a_linked_worktree_resolves_its_gitdir_from_the_worktree() {
        let root = tempfile::tempdir().unwrap();
        let repo = root.path().join("repo");
        let worktree = repo.join("linked");
        let gitdir = repo.join(".git").join("worktrees").join("linked");
        fs::create_dir_all(&gitdir).unwrap();
        fs::create_dir_all(&worktree).unwrap();
        fs::write(gitdir.join("HEAD"), "ref: refs/heads/feature\n").unwrap();
        fs::write(worktree.join(".git"), "gitdir: ../.git/worktrees/linked\n").unwrap();
        assert_eq!(git_branch(&worktree), Some("feature".to_owned()));
    }

    #[test]
    fn an_absolute_gitdir_names_the_git_directory_directly() {
        let root = tempfile::tempdir().unwrap();
        let worktree = root.path().join("linked");
        let gitdir = root.path().join("gitdir");
        fs::create_dir_all(&worktree).unwrap();
        fs::create_dir_all(&gitdir).unwrap();
        fs::write(gitdir.join("HEAD"), "ref: refs/heads/absolute\n").unwrap();
        fs::write(
            worktree.join(".git"),
            format!("gitdir: {}\n", gitdir.display()),
        )
        .unwrap();
        assert_eq!(git_branch(&worktree), Some("absolute".to_owned()));
    }

    #[test]
    fn a_detached_head_has_no_branch() {
        let root = tempfile::tempdir().unwrap();
        let git = root.path().join(".git");
        fs::create_dir(&git).unwrap();
        fs::write(git.join("HEAD"), "0123456789abcdef\n").unwrap();
        assert_eq!(git_branch(root.path()), None);
    }
}
