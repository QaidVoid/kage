//! Inline approval panel.
//!
//! Shown in place of the input box while a tool call waits for the
//! user's decision. The title names the action, the summary shows what
//! the call does (a command, a diff, a file head, or its arguments),
//! and options with a key each answer it. Three of them open a field
//! first: the command to run instead, the command rules to save, and what
//! the model reads with the denial. A request from an agent carries the agent's name and task in the title
//! and its name in the last option, since the text goes to that agent.
//!
//! An `exit_plan` call is plan mode's review instead: approve and
//! build, revise (the same feedback field), or reject and leave plan
//! mode. Esc keeps planning.
//!
//! An `ask_user_question` call asks its questions here one at a time
//! (see [`super::question`]); the feedback field takes an answer in
//! the user's own words. Questions that fail to parse fall back to
//! the plain panel and leave a notice the host can show.
//!
//! Keys typed in the first [`TYPE_AHEAD_GUARD`] after the panel opens
//! are dropped, so type-ahead meant for the prompt cannot answer it.

use std::time::{Duration, Instant};

use kage_core::permissions::RuleSet;
use kage_core::protocol::{
    ASK_USER_QUESTION_TOOL, EXIT_PLAN_TOOL, FileChange, PermissionDecision, PermissionGrant,
};
use ratatui::Frame;
use ratatui::crossterm::event::{KeyCode, KeyEvent, KeyEventKind, KeyModifiers};
use ratatui::layout::Rect;
use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Paragraph, Widget};
use serde_json::Value;
use unicode_width::UnicodeWidthStr;

use super::question::{QuestionFlow, Questions, Step};
use crate::input::{InputAction, InputState};
use crate::theme::Theme;
use crate::view::diff::{DiffLook, SPLIT_WIDTH, edit_rows};
use crate::view::frame::{
    EDGE_CHROME, NO_POINTER, PANEL_EDGES, PANEL_PAD, POINTER, Panel, selected_style,
};
use crate::view::tool_view;
use kage_core::diff::{EditDiff, group_digits};

/// How long keys are dropped after a panel opens.
pub const TYPE_AHEAD_GUARD: Duration = Duration::from_millis(400);

/// The lead of text that lines up with the options.
const INDENT: &str = NO_POINTER;
const INDENT_WIDTH: u16 = 2;
const BASH_LINES: usize = 6;
const DIFF_LINES: usize = 10;
/// Lines the page keys move an opened diff by.
const DIFF_STEP: usize = 10;
/// Rows an open field shows at most.
const FIELD_LINES: usize = 6;
const PLAN_OPTIONS: usize = 3;
const PLAN_REVISE: usize = 1;
const PLAN_REJECT: usize = 2;
const SEP: &str = " \u{B7} ";
/// Fewest cells of an agent's task the title shows before dropping it.
const MIN_TASK_WIDTH: usize = 8;
/// Cells a description needs beside its label.
const MIN_DESCRIPTION: usize = 10;

/// One answer to a request that is not a plan or a question.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Choice {
    Yes,
    Session,
    Always,
    Edit,
    No,
    Tell,
}

impl Choice {
    fn key(self) -> char {
        match self {
            Self::Yes => 'y',
            Self::Session => 's',
            Self::Always => 'a',
            Self::Edit => 'e',
            Self::No => 'n',
            Self::Tell => 't',
        }
    }
}

/// What the text of an open field is for.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Field {
    /// The reason of a denial, a change to the plan, or an own answer.
    Words,
    /// The command to run instead.
    Command,
    /// The rules to save, of this kind.
    Rules(RuleSet),
}

/// What a key did to the panel.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ApprovalOutcome {
    /// The panel stays open.
    Stay,
    /// Answer the request with this decision.
    Decide(PermissionDecision),
    /// Keep planning, and send this text to the model.
    Feedback(String),
    /// Deny the plan under review and turn plan mode off.
    RejectPlan,
    /// Answer the questions under way: per question, the labels picked
    /// or the user's own words. `None` declines.
    Answer(Option<Vec<Vec<String>>>),
}

/// The approval prompt for one gated tool call, painted into the input
/// region.
#[derive(Debug)]
pub struct ApprovalPanel {
    tool: String,
    input: Value,
    question: String,
    /// The asking agent's name and task. `None` when the main session
    /// asks.
    agent: Option<(String, String)>,
    selected: usize,
    field: Option<(Field, InputState)>,
    /// Fields closed with `Esc`, restored when their option opens them
    /// again.
    parked: Vec<(Field, InputState)>,
    /// Why the text of the open field was not taken.
    error: Option<String>,
    opened_at: Instant,
    /// The change an `edit` or a `write` call makes.
    diff: Option<EditDiff>,
    /// The first line the opened diff shows. `None` shows its head only.
    diff_top: Option<usize>,
    /// The questions of an `ask_user_question` call.
    flow: Option<QuestionFlow>,
    /// Why the questions fell back to the plain panel, when they did.
    parse_notice: Option<String>,
    /// What an allow answer covers.
    grant: PermissionGrant,
}

impl ApprovalPanel {
    /// Build the panel for a call to `tool` with `input`, asked by the
    /// agent `agent` (its name and task) or, with `None`, by the main
    /// session. "Yes" starts selected. Questions that fail to parse
    /// fall back to the plain panel and leave [`Self::parse_notice`].
    #[must_use]
    pub fn new(tool: &str, input: &Value, agent: Option<(&str, &str)>, opened_at: Instant) -> Self {
        let mut parse_notice = None;
        let flow = if tool == ASK_USER_QUESTION_TOOL {
            match QuestionFlow::from_input(input) {
                Questions::Flow(flow) => Some(flow),
                Questions::Absent => None,
                Questions::Invalid => {
                    parse_notice = Some(
                        "The questions could not be read, so you can only allow or refuse them."
                            .to_owned(),
                    );
                    None
                }
            }
        } else {
            None
        };
        Self {
            tool: tool.to_owned(),
            input: input.clone(),
            question: tool_view::question(tool, input, false),
            agent: agent.map(|(name, task)| (name.to_owned(), task.to_owned())),
            selected: 0,
            field: None,
            parked: Vec::new(),
            error: None,
            opened_at,
            diff: match tool {
                "edit" => Some(EditDiff::from_input(input)),
                "write" => {
                    let content = input.get("content").and_then(Value::as_str);
                    Some(EditDiff::from_texts("", content.unwrap_or_default()))
                }
                _ => None,
            },
            diff_top: None,
            flow,
            parse_notice,
            grant: PermissionGrant::Tool,
        }
    }

    /// Why the questions of an `ask_user_question` call fell back to
    /// the plain panel, when they did. The host shows it as a
    /// warning.
    #[must_use]
    pub fn parse_notice(&self) -> Option<&str> {
        self.parse_notice.as_deref()
    }

    /// Say what an allow answer covers, as the gate named it.
    #[must_use]
    pub fn with_grant(mut self, grant: &PermissionGrant) -> Self {
        self.grant = grant.clone();
        self
    }

    /// Show `change`, which the host read from the file, instead of what
    /// the input alone describes. `None` changes nothing.
    #[must_use]
    pub fn with_change(mut self, change: Option<&FileChange>) -> Self {
        if let Some(change) = change {
            self.diff = Some(EditDiff::from_change(change));
            self.question = tool_view::question(&self.tool, &self.input, true);
        }
        self
    }

    /// Whether the panel reviews a plan instead of gating a call.
    fn is_plan(&self) -> bool {
        self.tool == EXIT_PLAN_TOOL
    }

    /// Who reads the text of the last option: the asking agent, else `kage`.
    fn asker(&self) -> &str {
        self.agent.as_ref().map_or("kage", |(name, _)| name)
    }

    /// The title in `room` cells: the question, after the asking
    /// agent's name and its task cut to fit. The task is left out when
    /// too little of it would show.
    fn title(&self, room: usize) -> String {
        if let Some(flow) = &self.flow {
            return flow.title();
        }
        let Some((name, task)) = &self.agent else {
            return self.question.clone();
        };
        let short = format!("{name}{SEP}{}", self.question);
        let task_room = room.saturating_sub(short.width() + 2);
        if task.is_empty() || task_room < MIN_TASK_WIDTH.min(task.width()) {
            return short;
        }
        let task = crate::view::truncate_to_width(task, task_room, "...");
        format!("{name}: {task}{SEP}{}", self.question)
    }

    /// Whether a field is open.
    #[must_use]
    pub fn in_field(&self) -> bool {
        self.field.is_some()
    }

    /// The answers on offer, in the order they show.
    fn choices(&self) -> Vec<Choice> {
        let mut choices = vec![Choice::Yes, Choice::Session];
        if self.grant != PermissionGrant::Unsaved {
            choices.push(Choice::Always);
        }
        choices.extend([Choice::No, Choice::Tell]);
        if self.tool == "shell" {
            choices.push(Choice::Edit);
        }
        choices
    }

    /// Open the field for `what`, with the text it was left with, else
    /// `text`.
    fn open_field(&mut self, what: Field, text: &str) -> ApprovalOutcome {
        self.error = None;
        let left = self.parked.iter().position(|(field, _)| *field == what);
        self.field = Some(if let Some(at) = left {
            self.parked.swap_remove(at)
        } else {
            let mut input = InputState::new();
            input.set_modeless(true);
            input.insert_text(text);
            (what, input)
        });
        ApprovalOutcome::Stay
    }

    /// Handle `key` in the open field.
    fn field_key(&mut self, key: KeyEvent) -> ApprovalOutcome {
        let Some((what, input)) = self.field.as_mut() else {
            return ApprovalOutcome::Stay;
        };
        let what = *what;
        self.error = None;
        match key.code {
            KeyCode::Esc => {
                self.parked.extend(self.field.take());
                return ApprovalOutcome::Stay;
            }
            KeyCode::Char(c @ ('!' | '?')) if input.text().is_empty() => {
                input.insert_text(&c.to_string());
                return ApprovalOutcome::Stay;
            }
            _ => {}
        }
        let typed = input.text().to_owned();
        let sent = input
            .handle_key(key)
            .into_iter()
            .find_map(|action| match action {
                InputAction::Submit(text) => Some(text.trim().to_owned()),
                _ => None,
            });
        let Some(text) = sent else {
            return ApprovalOutcome::Stay;
        };
        let outcome = self.field_sent(what, text);
        if outcome == ApprovalOutcome::Stay
            && let Some((_, input)) = self.field.as_mut()
            && input.text().is_empty()
        {
            input.insert_text(&typed);
        }
        outcome
    }

    /// Use the `text` of the field for `what`. The field stays open when
    /// it cannot be used.
    fn field_sent(&mut self, what: Field, text: String) -> ApprovalOutcome {
        if text.is_empty() {
            return ApprovalOutcome::Stay;
        }
        if let Some(flow) = self.flow.as_mut() {
            let step = flow.own_words(&text);
            if step != Step::Stay {
                self.field = None;
            }
            return self.step(step);
        }
        ApprovalOutcome::Decide(match what {
            Field::Words if self.is_plan() => return ApprovalOutcome::Feedback(text),
            Field::Words => PermissionDecision::DenyWith(text),
            Field::Command => {
                let same = self.input["command"].as_str().map(str::trim) == Some(text.as_str());
                if same {
                    PermissionDecision::AllowOnce
                } else {
                    PermissionDecision::AllowEdited(text)
                }
            }
            Field::Rules(set) => match set.parse_allowed(&text) {
                Ok(rules) => PermissionDecision::AllowRules(rules),
                Err(why) => {
                    self.error = Some(why);
                    return ApprovalOutcome::Stay;
                }
            },
        })
    }

    /// The footer hint for the panel's keys.
    #[must_use]
    pub fn hint(&self) -> String {
        let parts: &[&str] = if let Some((what, _)) = &self.field {
            match what {
                Field::Words => &["enter to send", "esc to go back"],
                Field::Command => &["enter to run it", "esc to go back"],
                Field::Rules(_) => &["enter to save and run", "esc to go back"],
            }
        } else if let Some(flow) = &self.flow {
            &[flow.hint()]
        } else if self.is_plan() {
            &["enter to answer", "esc to keep planning"]
        } else if self.diff_top.is_some() {
            &["enter to answer", "pgup/pgdn to scroll", "ctrl+o for less"]
        } else if self.long_diff() {
            &["enter to answer", "ctrl+o for the whole diff", "esc for no"]
        } else {
            &["enter to answer", "esc for no"]
        };
        parts.join(SEP)
    }

    /// Whether the diff has more lines than its head shows.
    fn long_diff(&self) -> bool {
        self.diff
            .as_ref()
            .is_some_and(|diff| diff.len() > DIFF_LINES)
    }

    /// Open, close or scroll the diff. Returns whether `key` did.
    fn diff_key(&mut self, key: KeyEvent) -> bool {
        if !self.long_diff() {
            return false;
        }
        let last = self.diff.as_ref().map_or(0, EditDiff::len) - 1;
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        self.diff_top = match (key.code, self.diff_top) {
            (KeyCode::Char('o'), None) if ctrl => Some(0),
            (KeyCode::Char('o'), Some(_)) if ctrl => None,
            (KeyCode::PageUp, Some(top)) => Some(top.saturating_sub(DIFF_STEP)),
            (KeyCode::PageDown, Some(top)) => Some((top + DIFF_STEP).min(last)),
            (KeyCode::Home, Some(_)) => Some(0),
            (KeyCode::End, Some(_)) => Some(last.saturating_sub(DIFF_STEP - 1)),
            _ => return false,
        };
        true
    }

    /// Handle `key` pressed at `now`. Keys within [`TYPE_AHEAD_GUARD`]
    /// of opening are dropped.
    pub fn handle_key_at(&mut self, key: KeyEvent, now: Instant) -> ApprovalOutcome {
        if key.kind != KeyEventKind::Press
            || now.saturating_duration_since(self.opened_at) < TYPE_AHEAD_GUARD
        {
            return ApprovalOutcome::Stay;
        }
        if self.field.is_some() {
            return self.field_key(key);
        }
        if self.diff_key(key) || key.modifiers.contains(KeyModifiers::CONTROL) {
            return ApprovalOutcome::Stay;
        }
        if let Some(flow) = self.flow.as_mut() {
            let step = flow.handle_key(key.code);
            return self.step(step);
        }
        if self.is_plan() {
            return self.plan_key(key.code);
        }
        let choices = self.choices();
        let last = choices.len() - 1;
        let at = match key.code {
            KeyCode::Esc => return ApprovalOutcome::Decide(PermissionDecision::Deny),
            KeyCode::Up => {
                self.selected = self.selected.checked_sub(1).unwrap_or(last);
                return ApprovalOutcome::Stay;
            }
            KeyCode::Down => {
                self.selected = if self.selected == last {
                    0
                } else {
                    self.selected + 1
                };
                return ApprovalOutcome::Stay;
            }
            KeyCode::Enter => Some(self.selected),
            KeyCode::Char(c) => match c.to_digit(10) {
                Some(digit) => usize::try_from(digit).ok().and_then(|n| n.checked_sub(1)),
                None => choices
                    .iter()
                    .position(|choice| choice.key() == c.to_ascii_lowercase()),
            },
            _ => None,
        };
        let Some((at, choice)) = at.and_then(|at| Some((at, *choices.get(at)?))) else {
            return ApprovalOutcome::Stay;
        };
        self.selected = at;
        match choice {
            Choice::Yes => ApprovalOutcome::Decide(PermissionDecision::AllowOnce),
            Choice::Session => ApprovalOutcome::Decide(PermissionDecision::AllowSession),
            Choice::Always => match &self.grant {
                PermissionGrant::Rules { set, rules } => {
                    let (set, rules) = (*set, RuleSet::joined(rules));
                    self.open_field(Field::Rules(set), &rules)
                }
                _ => ApprovalOutcome::Decide(PermissionDecision::AllowAlways),
            },
            Choice::Edit => {
                let command = self.input["command"].as_str().unwrap_or("").to_owned();
                self.open_field(Field::Command, &command)
            }
            Choice::No => ApprovalOutcome::Decide(PermissionDecision::Deny),
            Choice::Tell => self.open_field(Field::Words, ""),
        }
    }

    /// What a step of the questions does to the panel.
    fn step(&mut self, step: Step) -> ApprovalOutcome {
        match step {
            Step::Stay | Step::NextQuestion => ApprovalOutcome::Stay,
            Step::OwnWords => self.open_field(Field::Words, ""),
            Step::Done(answers) => ApprovalOutcome::Answer(Some(answers)),
            Step::Decline => ApprovalOutcome::Answer(None),
        }
    }

    /// A key on the plan review: 1 approves, 2 opens the feedback
    /// field, 3 rejects and Esc denies while plan mode stays on.
    fn plan_key(&mut self, code: KeyCode) -> ApprovalOutcome {
        let choice = match code {
            KeyCode::Esc => return ApprovalOutcome::Decide(PermissionDecision::Deny),
            KeyCode::Up => {
                self.selected = (self.selected + PLAN_OPTIONS - 1) % PLAN_OPTIONS;
                return ApprovalOutcome::Stay;
            }
            KeyCode::Down => {
                self.selected = (self.selected + 1) % PLAN_OPTIONS;
                return ApprovalOutcome::Stay;
            }
            KeyCode::Enter => self.selected,
            KeyCode::Char(c) => match c.to_ascii_lowercase() {
                '1' | 'y' => 0,
                '2' | 'r' => PLAN_REVISE,
                '3' | 'n' => PLAN_REJECT,
                _ => return ApprovalOutcome::Stay,
            },
            _ => return ApprovalOutcome::Stay,
        };
        self.selected = choice;
        match choice {
            0 => ApprovalOutcome::Decide(PermissionDecision::AllowOnce),
            PLAN_REVISE => self.open_field(Field::Words, ""),
            _ => ApprovalOutcome::RejectPlan,
        }
    }

    /// Insert pasted text into the open field, if any.
    pub fn paste(&mut self, text: &str) {
        if let Some((_, input)) = self.field.as_mut() {
            input.insert_text(&kage_client::paste::clean(text));
        }
    }

    /// Rows the panel wants at terminal `width`: the frame, the summary
    /// and the options or the feedback field.
    ///
    /// It never takes more than its share of the `rows` of the screen,
    /// which is larger while a diff is open.
    #[must_use]
    pub fn height(&self, width: u16, rows: u16) -> u16 {
        let share = if self.diff_top.is_some() {
            rows * 4 / 5
        } else {
            rows * 3 / 5
        };
        let theme = crate::theme::current();
        let width = width.saturating_sub(2 * PANEL_PAD);
        let summary = self.summary(&theme, width, usize::from(share));
        let rows = usize::from(PANEL_EDGES)
            + summary.len()
            + self.body(&theme, width, !summary.is_empty()).len();
        u16::try_from(rows).unwrap_or(u16::MAX).min(share)
    }

    /// Paint the panel into `area`. `waiting` is the number of requests
    /// queued behind this one, which the count adds to this one. When
    /// `area` is short, summary lines are dropped first.
    pub fn render(&self, frame: &mut Frame, area: Rect, waiting: usize) {
        let panel = Panel {
            area,
            joined: false,
        };
        if panel.is_too_small() {
            return;
        }
        let theme = crate::theme::current();
        let color = theme.group_style("KageApproval").fg;
        let inner = panel.inner();
        let mut lines = self.body(&theme, inner.width, true);
        let room = usize::from(inner.height).saturating_sub(lines.len());
        let summary = self.summary(&theme, inner.width, room);
        if summary.is_empty() {
            lines = self.body(&theme, inner.width, false);
        }
        lines.splice(0..0, summary.into_iter().take(room));
        lines.truncate(usize::from(inner.height));
        let end = lines.len();

        let buf = frame.buffer_mut();
        panel.clear(buf);
        Widget::render(Paragraph::new(lines), inner, buf);
        let count = (waiting > 0).then(|| format!("1 of {}", waiting + 1));
        let taken = count.as_ref().map_or(0, |c| c.width() + 2) + EDGE_CHROME;
        let title = self.title(usize::from(area.width).saturating_sub(taken));
        let title = panel.title(&title, color);
        panel.paint_frame(buf, title, count.as_slice(), color);

        if let Some((_, input)) = &self.field {
            let (rows, (row, column)) = field_rows(input, inner.width);
            let y = u16::try_from(end - rows.len().min(end) + row).unwrap_or(u16::MAX);
            let x = inner.x + INDENT_WIDTH + u16::try_from(column).unwrap_or(u16::MAX);
            if x < inner.right() && y < inner.height {
                frame.set_cursor_position((x, inner.y + y));
            }
        }
    }

    /// What the call does, in at most `room` rows for an opened diff.
    fn summary(&self, theme: &Theme, width: u16, room: usize) -> Vec<Line<'static>> {
        if let Some(flow) = &self.flow {
            return flow.summary(theme, width);
        }
        let text = Style::default().fg(theme.assistant_fg);
        let muted = theme.group_style("KageMuted");
        let field = |key| tool_view::field(&self.input, key);
        let plain = |s: String| Line::from(Span::styled(s, text));
        let lines = match self.tool.as_str() {
            EXIT_PLAN_TOOL => vec![Line::from(vec![
                Span::styled(
                    tool_view::plan_title(&self.input),
                    text.add_modifier(Modifier::BOLD),
                ),
                Span::styled("   the whole plan is in the conversation above", muted),
            ])],
            "shell" => {
                let wrap = width.saturating_sub(INDENT_WIDTH + 2);
                let rows = field("command")
                    .trim()
                    .lines()
                    .enumerate()
                    .flat_map(|(i, line)| {
                        crate::view::wrap_input_rows(line, wrap)
                            .into_iter()
                            .enumerate()
                            .map(|(row, (s, e))| {
                                let lead = if i == 0 && row == 0 { "$ " } else { "  " };
                                format!("{lead}{}", &line[s..e])
                            })
                            .collect::<Vec<_>>()
                    })
                    .map(plain)
                    .collect();
                capped(rows, BASH_LINES, muted)
            }
            "edit" | "write" => self.diff_rows(theme, width, room),
            "read" => vec![plain(field("path").to_owned())],
            _ => tool_view::arg_rows(&self.input)
                .into_iter()
                .map(|(key, value)| {
                    Line::from(vec![
                        Span::styled(key, muted),
                        Span::styled(format!("   {value}"), text),
                    ])
                })
                .collect(),
        };
        lines
            .into_iter()
            .map(|mut line| {
                line.spans.insert(0, Span::raw(INDENT));
                line
            })
            .collect()
    }

    /// The head of the change the call makes, or the part of it the opened
    /// diff is scrolled to.
    fn diff_rows(&self, theme: &Theme, width: u16, room: usize) -> Vec<Line<'static>> {
        let Some(diff) = &self.diff else {
            return Vec::new();
        };
        let muted = theme.group_style("KageMuted");
        let path = std::path::Path::new(tool_view::field(&self.input, "path"));
        let extension = path.extension();
        let look = DiffLook {
            theme,
            width: usize::from(width.saturating_sub(INDENT_WIDTH)),
            split: width + 2 * PANEL_PAD >= SPLIT_WIDTH,
            wrap: self.diff_top.is_some(),
            extension: extension.and_then(|extension| extension.to_str()),
        };
        let total = diff.len();
        let Some(top) = self.diff_top else {
            let note = diff.note.iter().cloned();
            let mut rows: Vec<_> = note.map(|note| Line::styled(note, muted)).collect();
            rows.extend(edit_rows(diff, 0..total.min(DIFF_LINES), &look));
            if total > DIFF_LINES {
                rows.push(more_line(total - DIFF_LINES, muted));
            }
            return rows;
        };
        let mut rows = edit_rows(diff, top..(top + room).min(total), &look);
        rows.truncate(room.saturating_sub(1));
        rows.push(Line::styled(
            format!(
                "From line {} of {}",
                group_digits(top + 1),
                group_digits(total)
            ),
            muted,
        ));
        rows
    }

    fn body(&self, theme: &Theme, width: u16, gap: bool) -> Vec<Line<'static>> {
        let text = Style::default().fg(theme.assistant_fg);
        let approval = theme.group_style("KageApproval");
        let mut lines = if gap {
            vec![Line::default()]
        } else {
            Vec::new()
        };
        if let Some((what, input)) = &self.field {
            let (help, style) = match &self.error {
                Some(error) => (error.clone(), Style::default().fg(theme.tool_error_fg)),
                None => (self.field_help(*what), theme.group_style("KageMuted")),
            };
            let wrap = width.saturating_sub(INDENT_WIDTH);
            lines.extend(
                crate::view::wrap_input_rows(&help, wrap)
                    .into_iter()
                    .map(|(s, e)| Line::styled(format!("{INDENT}{}", &help[s..e]), style)),
            );
            let (rows, _) = field_rows(input, width);
            lines.extend(rows.into_iter().enumerate().map(|(i, row)| {
                let lead = if i == 0 { POINTER } else { INDENT };
                Line::from(vec![Span::styled(lead, approval), Span::styled(row, text)])
            }));
            return lines;
        }
        if let Some(flow) = &self.flow {
            lines.extend(flow.rows_lines(width));
            return lines;
        }
        let options: Vec<(char, String)> = if self.is_plan() {
            vec![
                ('y', "Yes, approve and build it".to_owned()),
                ('r', format!("No, tell {} what to change", self.asker())),
                ('n', "No, and leave plan mode".to_owned()),
            ]
        } else {
            self.choices()
                .into_iter()
                .map(|choice| (choice.key(), self.label(choice)))
                .collect()
        };
        lines.extend(options.into_iter().enumerate().map(|(idx, (key, label))| {
            let note = if key == 'a' {
                "saved for later sessions"
            } else {
                ""
            };
            option_line(&key.to_string(), &label, note, idx == self.selected, width)
        }));
        lines
    }

    /// What `choice` does, as its row says it.
    fn label(&self, choice: Choice) -> String {
        let scope = match &self.grant {
            PermissionGrant::Server(server) => format!("all {server} tools"),
            _ => self.tool.clone(),
        };
        match choice {
            Choice::Yes => "Yes".to_owned(),
            Choice::Session => format!("Yes, and allow {scope} for the rest of this session"),
            Choice::Always => match &self.grant {
                PermissionGrant::Rules { set, rules } => {
                    format!("Yes, and always allow {}", set.describe(rules))
                }
                _ => format!("Yes, and always allow {scope}"),
            },
            Choice::Edit => "Edit the command first".to_owned(),
            Choice::No => "No".to_owned(),
            Choice::Tell => format!("No, and tell {} what to do instead", self.asker()),
        }
    }

    /// The line above the open field for `what`.
    fn field_help(&self, what: Field) -> String {
        let call = if self.tool == "shell" {
            "command"
        } else {
            "call"
        };
        match what {
            Field::Words if self.flow.is_some() => {
                "Answer in your own words. Press enter to send it, or esc to go back.".to_owned()
            }
            Field::Words if self.is_plan() => format!(
                "Tell {} what to change in the plan. Press enter to send it, or esc to go back.",
                self.asker()
            ),
            Field::Words => format!(
                "Tell {} what to do instead. Press enter to send it and deny the {call}, or esc to go back.",
                self.asker()
            ),
            Field::Command => {
                "Change the command. Press enter to run it, or esc to go back.".to_owned()
            }
            Field::Rules(set) => format!(
                "{} Press enter to save and run, or esc to go back.",
                set.help()
            ),
        }
    }
}

/// The rows of the field's text at `width`, at most [`FIELD_LINES`] around
/// the cursor, and the row and column of the cursor in them.
fn field_rows(input: &InputState, width: u16) -> (Vec<String>, (usize, usize)) {
    let text = input.text();
    let room = width.saturating_sub(INDENT_WIDTH + 1).max(1);
    let rows = crate::view::wrap_input_rows(text, room);
    let cursor = input.cursor();
    let row = rows
        .iter()
        .rposition(|(start, _)| *start <= cursor)
        .unwrap_or(0);
    let column = text[rows[row].0..cursor].width().min(usize::from(room));
    let top = (row + 1).saturating_sub(FIELD_LINES);
    let shown = rows
        .iter()
        .skip(top)
        .take(FIELD_LINES)
        .map(|(start, end)| text[*start..*end].to_owned())
        .collect();
    (shown, (row - top, column))
}

/// A note for the `more` lines that are not shown.
fn more_line(more: usize, muted: Style) -> Line<'static> {
    let noun = if more == 1 { "line" } else { "lines" };
    Line::styled(format!("... +{more} more {noun}"), muted)
}

/// The first `max` of `lines`, then a muted note for the rest.
fn capped(mut lines: Vec<Line<'static>>, max: usize, muted: Style) -> Vec<Line<'static>> {
    if lines.len() > max {
        let more = lines.len() - max;
        lines.truncate(max);
        lines.push(more_line(more, muted));
    }
    lines
}

/// One answer of the panel, `width` cells wide: the `key` that picks it,
/// its `label` and a `description`, cut to the room that is left. The
/// selected one is a band.
pub(super) fn option_line(
    key: &str,
    label: &str,
    description: &str,
    selected: bool,
    width: u16,
) -> Line<'static> {
    let theme = crate::theme::current();
    let approval = theme.group_style("KageApproval");
    let (lead, key_style, text, muted) = if selected {
        let band = selected_style().patch(approval.add_modifier(Modifier::BOLD));
        let muted = selected_style().remove_modifier(Modifier::BOLD);
        (POINTER, band, band, muted)
    } else {
        let text = Style::default().fg(theme.assistant_fg);
        (NO_POINTER, approval, text, theme.group_style("KageMuted"))
    };
    let mut spans = vec![
        Span::styled(format!("{lead}{key}"), key_style),
        Span::styled(format!("  {label}"), text),
    ];
    let used: usize = spans.iter().map(Span::width).sum();
    let room = usize::from(width).saturating_sub(used);
    let description = if room > MIN_DESCRIPTION {
        crate::view::truncate_to_width(description, room - 2, "\u{2026}")
    } else {
        String::new()
    };
    let rest = crate::view::pad_to_width(&format!("  {description}"), room);
    spans.push(Span::styled(rest, muted));
    Line::from(spans)
}

#[cfg(test)]
mod tests {
    use ratatui::Terminal;
    use ratatui::backend::TestBackend;
    use serde_json::json;

    use super::*;

    fn key(code: KeyCode) -> KeyEvent {
        KeyEvent::new(code, KeyModifiers::NONE)
    }

    fn opened() -> (ApprovalPanel, Instant) {
        let at = Instant::now();
        (
            ApprovalPanel::new("shell", &json!({"command": "ls"}), None, at),
            at + Duration::from_millis(500),
        )
    }

    fn rows(panel: &ApprovalPanel, width: u16, waiting: usize) -> Vec<String> {
        let height = panel.height(width, 60);
        let mut terminal = Terminal::new(TestBackend::new(width, height)).unwrap();
        terminal
            .draw(|frame| panel.render(frame, frame.area(), waiting))
            .unwrap();
        let buf = terminal.backend().buffer();
        (0..height)
            .map(|y| {
                let row: String = (0..width).map(|x| buf[(x, y)].symbol()).collect();
                match row.strip_prefix("\u{2502} ") {
                    Some(inner) => inner.trim_end_matches('\u{2502}').trim_end().to_owned(),
                    None => row,
                }
            })
            .collect()
    }

    #[test]
    fn shell_shows_the_command_and_its_options() {
        let at = Instant::now();
        let panel = ApprovalPanel::new("shell", &json!({"command": "cargo test"}), None, at)
            .with_grant(&PermissionGrant::Rules {
                set: RuleSet::Commands,
                rules: vec!["cargo test".to_owned()],
            });
        let rows = rows(&panel, 80, 0);
        assert!(rows[0].contains("Run this command?"), "{rows:#?}");
        assert_eq!(rows[1], "  $ cargo test");
        assert_eq!(rows[3], "\u{203a} y  Yes");
        assert_eq!(
            rows[4],
            "  s  Yes, and allow shell for the rest of this session"
        );
        assert_eq!(
            rows[5],
            "  a  Yes, and always allow `cargo test`  saved for later sessions"
        );
        assert_eq!(rows[8], "  e  Edit the command first");
        assert_eq!(rows[7], "  t  No, and tell kage what to do instead");
        assert!(rows[9].starts_with('\u{2570}'), "{rows:#?}");
        assert!(rows.iter().all(|r| !r.contains('{')), "{rows:#?}");
    }

    #[test]
    fn mcp_labels_offer_the_whole_server() {
        let at = Instant::now();
        let panel = ApprovalPanel::new("github__create_issue", &json!({"title": "t"}), None, at)
            .with_grant(&PermissionGrant::Server("github".to_owned()));
        let rows = rows(&panel, 100, 0);
        assert_eq!(
            rows[4],
            "  s  Yes, and allow all github tools for the rest of this session"
        );
        assert_eq!(
            rows[5],
            "  a  Yes, and always allow all github tools  saved for later sessions"
        );
    }

    #[test]
    fn a_per_tool_entry_labels_only_the_tool() {
        let at = Instant::now();
        let panel = ApprovalPanel::new("github__create_issue", &json!({"title": "t"}), None, at)
            .with_grant(&PermissionGrant::Tool);
        let rows = rows(&panel, 100, 0);
        assert_eq!(
            rows[4],
            "  s  Yes, and allow github__create_issue for the rest of this session"
        );
        assert_eq!(
            rows[5],
            "  a  Yes, and always allow github__create_issue  saved for later sessions"
        );
    }

    #[test]
    fn the_resource_tool_labels_the_server_it_names() {
        let at = Instant::now();
        let panel = ApprovalPanel::new(
            "mcp_resource",
            &json!({"server": "github", "uri": "test://a"}),
            None,
            at,
        )
        .with_grant(&PermissionGrant::Server("github".to_owned()));
        let rows = rows(&panel, 100, 0);
        let text = rows.join("\n");
        assert!(
            text.contains("s  Yes, and allow all github tools for the rest of this session"),
            "{text}"
        );
        assert!(
            text.contains("a  Yes, and always allow all github tools  saved for later sessions"),
            "{text}"
        );
    }

    #[test]
    fn a_wrapped_command_hangs_under_its_first_word() {
        let at = Instant::now();
        let command = "cargo test --workspace --all-features --no-fail-fast";
        let panel = ApprovalPanel::new("shell", &json!({ "command": command }), None, at);
        let rows = rows(&panel, 30, 0);
        assert_eq!(rows[1], "  $ cargo test");
        assert_eq!(rows[2], "    --workspace");
        assert_eq!(rows[3], "    --all-features");
        assert_eq!(rows[4], "    --no-fail-fast");
    }

    #[test]
    fn a_paste_into_the_command_is_cleaned_like_one_into_the_prompt() {
        let at = Instant::now();
        let input = json!({"command": "ls"});
        let mut panel = ApprovalPanel::new("shell", &input, None, at);
        panel.open_field(Field::Command, "");
        panel.paste("first\r\u{1b}[31msecond");
        let (_, field) = panel.field.as_ref().unwrap();
        assert_eq!(field.text(), "first\nsecond");
    }

    #[test]
    fn long_shell_commands_wrap_to_six_lines() {
        let at = Instant::now();
        let command = (0..10).map(|i| format!("step{i}")).collect::<Vec<_>>();
        let panel = ApprovalPanel::new("shell", &json!({"command": command.join("\n")}), None, at);
        let rows = rows(&panel, 40, 0);
        assert_eq!(rows[1], "  $ step0");
        assert_eq!(rows[6], "    step5");
        assert_eq!(rows[7], "  ... +4 more lines");
    }

    #[test]
    fn an_edit_shows_its_removed_and_added_lines() {
        let at = Instant::now();
        let input = json!({"path": "a.rs", "old_str": "old", "new_str": "new"});
        let panel = ApprovalPanel::new("edit", &input, None, at);
        let rows = rows(&panel, 60, 0);
        assert!(rows[0].contains("Edit a.rs?"));
        assert_eq!(&rows[1..3], ["  - old", "  + new"]);
    }

    #[test]
    fn a_long_edit_shows_ten_lines_until_it_is_opened_and_scrolled() {
        let at = Instant::now();
        let new: Vec<String> = (0..40).map(|i| format!("n{i}")).collect();
        let input = json!({"path": "a", "old_str": "x", "new_str": new.join("\n")});
        let mut panel = ApprovalPanel::new("edit", &input, None, at);
        let folded = rows(&panel, 60, 0);
        assert_eq!(folded[10], "  + n8");
        assert_eq!(folded[11], "  ... +31 more lines");
        assert!(panel.hint().contains("ctrl+o for the whole diff"));

        let later = at + TYPE_AHEAD_GUARD;
        let open = KeyEvent::new(KeyCode::Char('o'), KeyModifiers::CONTROL);
        panel.handle_key_at(open, later);
        let opened = rows(&panel, 60, 0);
        assert!(opened.len() > folded.len());
        assert!(opened.contains(&"  + n30".to_owned()), "{opened:#?}");
        assert!(
            opened.contains(&"  From line 1 of 41".to_owned()),
            "{opened:#?}"
        );

        panel.handle_key_at(KeyEvent::from(KeyCode::PageDown), later);
        let scrolled = rows(&panel, 60, 0);
        assert_eq!(scrolled[1], "  + n9");
        assert!(scrolled.contains(&"  + n39".to_owned()), "{scrolled:#?}");
        panel.handle_key_at(open, later);
        assert_eq!(rows(&panel, 60, 0), folded);
    }

    #[test]
    fn a_write_shows_the_new_file_or_what_it_replaces() {
        let at = Instant::now();
        let input = json!({"path": "b.txt", "content": "one\ntwo", "overwrite": true});
        let new = ApprovalPanel::new("write", &input, None, at);
        let shown = rows(&new, 60, 0);
        assert!(shown[0].contains("Write b.txt?"), "{shown:#?}");
        assert!(shown[1].ends_with("+ one"), "{shown:#?}");
        assert!(shown[2].ends_with("+ two"), "{shown:#?}");

        let change = FileChange {
            diff: Some(EditDiff::from_texts("one\n2\n", "one\ntwo\n").unified("b.txt")),
            ..FileChange::default()
        };
        let shown = rows(&new.with_change(Some(&change)), 60, 0);
        assert!(shown[0].contains("Replace b.txt?"), "{shown:#?}");
        assert!(shown.iter().any(|row| row.ends_with("- 2")), "{shown:#?}");
        assert!(shown.iter().any(|row| row.ends_with("+ two")), "{shown:#?}");
    }

    #[test]
    fn mcp_tools_show_key_value_rows() {
        let at = Instant::now();
        let input = json!({"repo": "qaidvoid/kage", "title": "Palette"});
        let panel = ApprovalPanel::new("github__create_issue", &input, None, at);
        let rows = rows(&panel, 80, 0);
        assert!(rows[0].contains("Allow github.create_issue?"), "{rows:#?}");
        assert_eq!(rows[1], "  repo    qaidvoid/kage");
        assert_eq!(rows[2], "  title   Palette");
    }

    #[test]
    fn keys_inside_the_guard_are_dropped() {
        let at = Instant::now();
        let mut panel = ApprovalPanel::new("shell", &json!({"command": "ls"}), None, at);
        let early = at + Duration::from_millis(100);
        assert_eq!(
            panel.handle_key_at(key(KeyCode::Char('y')), early),
            ApprovalOutcome::Stay
        );
        assert_eq!(
            panel.handle_key_at(key(KeyCode::Enter), early),
            ApprovalOutcome::Stay
        );
        assert_eq!(
            panel.handle_key_at(key(KeyCode::Char('y')), at + Duration::from_millis(500)),
            ApprovalOutcome::Decide(PermissionDecision::AllowOnce)
        );
    }

    #[test]
    fn shortcuts_map_to_decisions() {
        let cases = [
            ('1', PermissionDecision::AllowOnce),
            ('y', PermissionDecision::AllowOnce),
            ('2', PermissionDecision::AllowSession),
            ('s', PermissionDecision::AllowSession),
            ('3', PermissionDecision::AllowAlways),
            ('a', PermissionDecision::AllowAlways),
            ('4', PermissionDecision::Deny),
            ('n', PermissionDecision::Deny),
        ];
        for (c, decision) in cases {
            let (mut panel, now) = opened();
            assert_eq!(
                panel.handle_key_at(key(KeyCode::Char(c)), now),
                ApprovalOutcome::Decide(decision),
                "{c}"
            );
        }
        let (mut panel, now) = opened();
        assert_eq!(
            panel.handle_key_at(key(KeyCode::Esc), now),
            ApprovalOutcome::Decide(PermissionDecision::Deny)
        );
    }

    #[test]
    fn yes_is_preselected_and_arrows_move() {
        let (mut panel, now) = opened();
        panel.handle_key_at(key(KeyCode::Up), now);
        assert!(!panel.in_field());
        assert_eq!(
            panel.handle_key_at(key(KeyCode::Enter), now),
            ApprovalOutcome::Stay
        );
        assert!(panel.in_field());

        let (mut panel, now) = opened();
        panel.handle_key_at(key(KeyCode::Down), now);
        assert_eq!(
            panel.handle_key_at(key(KeyCode::Enter), now),
            ApprovalOutcome::Decide(PermissionDecision::AllowSession)
        );

        let (mut panel, now) = opened();
        assert_eq!(
            panel.handle_key_at(key(KeyCode::Enter), now),
            ApprovalOutcome::Decide(PermissionDecision::AllowOnce)
        );
    }

    #[test]
    fn feedback_field_sends_its_text() {
        let (mut panel, now) = opened();
        panel.handle_key_at(key(KeyCode::Char('t')), now);
        assert!(panel.in_field());
        assert_eq!(
            panel.handle_key_at(key(KeyCode::Enter), now),
            ApprovalOutcome::Stay
        );
        for c in "use ls -a".chars() {
            panel.handle_key_at(key(KeyCode::Char(c)), now);
        }
        let rows = rows(&panel, 100, 0);
        assert_eq!(
            rows[3],
            "  Tell kage what to do instead. Press enter to send it and deny the command, or esc to go back."
        );
        assert_eq!(rows[4], "\u{203a} use ls -a");
        assert_eq!(
            panel.handle_key_at(key(KeyCode::Enter), now),
            ApprovalOutcome::Decide(PermissionDecision::DenyWith("use ls -a".to_owned()))
        );
    }

    fn type_text(panel: &mut ApprovalPanel, text: &str, now: Instant) {
        for c in text.chars() {
            panel.handle_key_at(key(KeyCode::Char(c)), now);
        }
    }

    #[test]
    fn an_edited_command_runs_and_an_unchanged_one_is_a_plain_yes() {
        let (mut panel, now) = opened();
        panel.handle_key_at(key(KeyCode::Char('e')), now);
        assert_eq!(rows(&panel, 80, 0)[4], "\u{203a} ls");
        assert_eq!(
            panel.handle_key_at(key(KeyCode::Enter), now),
            ApprovalOutcome::Decide(PermissionDecision::AllowOnce)
        );

        let (mut panel, now) = opened();
        panel.handle_key_at(key(KeyCode::Char('e')), now);
        type_text(&mut panel, " -a", now);
        panel.handle_key_at(KeyEvent::new(KeyCode::Enter, KeyModifiers::ALT), now);
        type_text(&mut panel, "pwd", now);
        let shown = rows(&panel, 80, 0);
        assert_eq!(&shown[4..6], ["\u{203a} ls -a", "  pwd"]);
        assert_eq!(
            panel.handle_key_at(key(KeyCode::Enter), now),
            ApprovalOutcome::Decide(PermissionDecision::AllowEdited("ls -a\npwd".to_owned()))
        );
    }

    #[test]
    fn always_shows_the_rules_to_save_and_refuses_one_for_an_interpreter() {
        let (panel, now) = opened();
        let rules = vec!["cargo test".to_owned(), "tail -5".to_owned()];
        let mut panel = panel.with_grant(&PermissionGrant::Rules {
            set: RuleSet::Commands,
            rules,
        });
        panel.handle_key_at(key(KeyCode::Char('a')), now);
        let text = rows(&panel, 100, 0).join("\n");
        assert!(
            text.contains("always run, whatever follows them."),
            "{text}"
        );
        assert!(text.contains("\u{203a} cargo test; tail -5"), "{text}");

        type_text(&mut panel, "; sh -c", now);
        assert_eq!(
            panel.handle_key_at(key(KeyCode::Enter), now),
            ApprovalOutcome::Stay
        );
        let text = rows(&panel, 100, 0).join("\n");
        assert!(text.contains("`sh` runs whatever it is given"), "{text}");
        assert!(text.contains("cargo test; tail -5; sh -c"), "{text}");

        for _ in 0.."; tail -5; sh -c".len() {
            panel.handle_key_at(key(KeyCode::Backspace), now);
        }
        assert_eq!(
            panel.handle_key_at(key(KeyCode::Enter), now),
            ApprovalOutcome::Decide(PermissionDecision::AllowRules(vec![
                "cargo test".to_owned()
            ]))
        );
    }

    #[test]
    fn a_call_no_rule_can_cover_is_not_offered_one() {
        let (panel, now) = opened();
        let mut panel = panel.with_grant(&PermissionGrant::Unsaved);
        let text = rows(&panel, 100, 0).join("\n");
        assert!(!text.contains("always allow"), "{text}");
        assert_eq!(
            panel.handle_key_at(key(KeyCode::Char('a')), now),
            ApprovalOutcome::Stay
        );
    }

    #[test]
    fn an_own_words_answer_closes_the_field_before_the_next_question() {
        let at = Instant::now();
        let input = json!({"questions": [
            {"header": "Auth", "question": "Which auth?",
             "options": [{"label": "OAuth"}, {"label": "Keys"}]},
            {"header": "Store", "question": "Where?",
             "options": [{"label": "Disk"}, {"label": "Memory"}]}
        ]});
        let mut panel = ApprovalPanel::new(ASK_USER_QUESTION_TOOL, &input, None, at);
        let now = at + Duration::from_millis(500);
        assert_eq!(
            panel.handle_key_at(key(KeyCode::Char('3')), now),
            ApprovalOutcome::Stay
        );
        assert!(panel.in_field());
        for c in "in redis".chars() {
            panel.handle_key_at(key(KeyCode::Char(c)), now);
        }
        assert_eq!(
            panel.handle_key_at(key(KeyCode::Enter), now),
            ApprovalOutcome::Stay
        );
        assert!(!panel.in_field(), "the answer field closes on advance");
        assert!(rows(&panel, 80, 0)[0].contains("Store (2 of 2)"));
        assert_eq!(
            panel.handle_key_at(key(KeyCode::Char('2')), now),
            ApprovalOutcome::Answer(Some(vec![
                vec!["in redis".to_owned()],
                vec!["Memory".to_owned()]
            ]))
        );
    }

    #[test]
    fn esc_in_feedback_returns_to_the_options() {
        let (mut panel, now) = opened();
        panel.handle_key_at(key(KeyCode::Char('5')), now);
        panel.handle_key_at(key(KeyCode::Char('x')), now);
        assert_eq!(
            panel.handle_key_at(key(KeyCode::Esc), now),
            ApprovalOutcome::Stay
        );
        assert!(!panel.in_field());
        assert!(
            rows(&panel, 80, 0)
                .iter()
                .any(|r| r.contains("t  No, and tell"))
        );
        panel.handle_key_at(key(KeyCode::Char('5')), now);
        panel.handle_key_at(key(KeyCode::Char('y')), now);
        assert_eq!(
            panel.handle_key_at(key(KeyCode::Enter), now),
            ApprovalOutcome::Decide(PermissionDecision::DenyWith("xy".to_owned()))
        );
    }

    #[test]
    fn the_count_shows_the_pending_requests_only_with_a_queue() {
        let at = Instant::now();
        let panel = ApprovalPanel::new("shell", &json!({"command": "ls"}), None, at);
        assert!(rows(&panel, 80, 1)[0].ends_with(" 1 of 2 \u{2500}\u{256e}"));
        assert!(!rows(&panel, 80, 0)[0].contains(" of "));
    }

    #[test]
    fn an_agent_request_names_the_agent() {
        let at = Instant::now();
        let input = json!({"command": "cargo test"});
        let mut panel = ApprovalPanel::new("shell", &input, Some(("explore", "map src")), at);
        let options = rows(&panel, 80, 0);
        assert!(
            options[0].contains("\u{2500} explore: map src \u{B7} Run this command? \u{2500}"),
            "{options:#?}"
        );
        assert_eq!(options[7], "  t  No, and tell explore what to do instead");
        panel.handle_key_at(key(KeyCode::Char('t')), at + Duration::from_millis(500));
        let field = rows(&panel, 100, 0);
        assert!(
            field[3].starts_with("  Tell explore what to do instead."),
            "{field:#?}"
        );
    }

    #[test]
    fn a_long_task_is_cut_to_fit_and_dropped_when_too_narrow() {
        let at = Instant::now();
        let input = json!({"path": "src/components/Button.tsx"});
        let task = "map the named exports of every file under src/components";
        let panel = ApprovalPanel::new("read", &input, Some(("explore", task)), at);
        let wide = rows(&panel, 80, 1);
        assert!(
            wide[0].contains("explore: map the named expo..."),
            "{wide:#?}"
        );
        assert!(wide[0].contains("... \u{B7} Read"), "{wide:#?}");
        assert!(wide[0].ends_with(" 1 of 2 \u{2500}\u{256e}"), "{wide:#?}");
        assert!(wide[0].width() <= 80, "{wide:#?}");
        let narrow = rows(&panel, 44, 0);
        assert!(narrow[0].contains("explore \u{B7} Read"), "{narrow:#?}");
    }

    #[test]
    fn a_short_area_drops_summary_lines_first() {
        let at = Instant::now();
        let command = (0..6).map(|i| format!("s{i}")).collect::<Vec<_>>();
        let panel = ApprovalPanel::new("shell", &json!({"command": command.join("\n")}), None, at);
        let mut terminal = Terminal::new(TestBackend::new(40, 11)).unwrap();
        terminal
            .draw(|frame| panel.render(frame, frame.area(), 0))
            .unwrap();
        let buf = terminal.backend().buffer();
        let row = |y: u16| -> String { (0..40).map(|x| buf[(x, y)].symbol()).collect() };
        assert!(row(1).contains("  $ s0"));
        assert!(row(2).contains("    s1"));
        assert!(row(4).contains("\u{203a} y  Yes"));
        assert!(row(8).contains("  t  No"));
    }

    fn plan_panel() -> (ApprovalPanel, Instant) {
        let at = Instant::now();
        let input = json!({"plan": "# Remote rollout\n\n1. Add the transport"});
        (
            ApprovalPanel::new(EXIT_PLAN_TOOL, &input, None, at),
            at + Duration::from_millis(500),
        )
    }

    #[test]
    fn a_plan_review_offers_three_answers() {
        let (panel, _) = plan_panel();
        let rows = rows(&panel, 80, 0);
        assert!(
            rows[0].contains("Ready to build with this plan?"),
            "{rows:#?}"
        );
        assert!(rows[1].starts_with("  Remote rollout"), "{rows:#?}");
        assert_eq!(rows[3], "\u{203a} y  Yes, approve and build it");
        assert_eq!(rows[4], "  r  No, tell kage what to change");
        assert_eq!(rows[5], "  n  No, and leave plan mode");
        assert!(rows[6].starts_with('\u{2570}'), "{rows:#?}");
        assert_eq!(panel.hint(), "enter to answer \u{B7} esc to keep planning");
    }

    #[test]
    fn plan_review_keys_map_to_outcomes() {
        let (mut panel, now) = plan_panel();
        assert_eq!(
            panel.handle_key_at(key(KeyCode::Char('y')), now),
            ApprovalOutcome::Decide(PermissionDecision::AllowOnce)
        );
        let (mut panel, now) = plan_panel();
        assert_eq!(
            panel.handle_key_at(key(KeyCode::Char('3')), now),
            ApprovalOutcome::RejectPlan
        );
        let (mut panel, now) = plan_panel();
        assert_eq!(
            panel.handle_key_at(key(KeyCode::Esc), now),
            ApprovalOutcome::Decide(PermissionDecision::Deny),
            "esc keeps planning"
        );
        let (mut panel, now) = plan_panel();
        panel.handle_key_at(key(KeyCode::Down), now);
        panel.handle_key_at(key(KeyCode::Enter), now);
        assert!(panel.in_field());
        let rows = rows(&panel, 100, 0);
        assert!(
            rows[3].starts_with("  Tell kage what to change in the plan."),
            "{rows:#?}"
        );
        for c in "split step 1".chars() {
            panel.handle_key_at(key(KeyCode::Char(c)), now);
        }
        assert_eq!(
            panel.handle_key_at(key(KeyCode::Enter), now),
            ApprovalOutcome::Feedback("split step 1".to_owned())
        );
    }

    #[test]
    fn hint_follows_the_mode() {
        let (mut panel, now) = opened();
        assert_eq!(panel.hint(), "enter to answer \u{B7} esc for no");
        panel.handle_key_at(key(KeyCode::Char('t')), now);
        assert!(panel.hint().contains("esc to go back"));
    }

    #[test]
    fn an_unparseable_question_payload_falls_back_with_a_notice() {
        let at = Instant::now();
        let panel = ApprovalPanel::new(
            ASK_USER_QUESTION_TOOL,
            &json!({"questions": [{"header": 1}]}),
            None,
            at,
        );
        assert!(panel.parse_notice().is_some());
        assert!(panel.flow.is_none());
        let rows = rows(&panel, 80, 0);
        assert!(rows.iter().any(|r| r == "\u{203a} y  Yes"), "{rows:#?}");
        assert!(panel.hint().starts_with("enter to answer"), "plain panel");
    }

    #[test]
    fn an_input_without_questions_keeps_the_plain_panel_without_a_notice() {
        let at = Instant::now();
        let mut panel = ApprovalPanel::new(ASK_USER_QUESTION_TOOL, &json!({}), None, at);
        assert!(panel.parse_notice().is_none());
        assert!(panel.flow.is_none());
        assert_eq!(
            panel.handle_key_at(key(KeyCode::Enter), at + Duration::from_millis(500)),
            ApprovalOutcome::Decide(PermissionDecision::AllowOnce)
        );
    }
}
