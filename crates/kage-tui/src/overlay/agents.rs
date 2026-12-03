//! The agents list (`Ctrl+T`, `/agents`) in the inline band.
//!
//! The main session and every agent under it, live or finished, in tree
//! order. Each row names the agent and its task, with its state, model,
//! run time, tokens and cost; the preview shows the rest. Enter opens
//! the agent, or the main view from the main session's row, and the
//! action menu stops an agent or copies its id. The App rebuilds the
//! rows as the agents move, so states and times stay live.

use kage_core::{CostStatus, SessionId, ThinkingLevel, TokenUsage};
use unicode_width::UnicodeWidthStr;

use crate::overlay::ivy::{
    Action, Candidate, CandidateId, CandidateKind, CandidatePayload, PreviewSpec, actions_for,
};
use crate::usage::{cost_label, format_tokens, tokens_label};

/// Extra indent per level below the main session's own agents.
const INDENT: &str = "  ";

/// Spaces between the columns of a row's name and task, its stats, and
/// the preview's keys and values.
const GAP: &str = "  ";

/// Where a row's session is.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AgentsRowState {
    /// The main session with no run in flight.
    Idle,
    /// Announced, but held back by the running limit.
    Queued,
    /// Running a turn or a tool.
    Running,
    /// Running, and waiting for an approval.
    Waiting,
    /// The last run completed.
    Done,
    /// The last run stopped on an error.
    Failed,
    /// The last run was cancelled.
    Stopped,
}

impl AgentsRowState {
    /// Whether the session is queued or running.
    #[must_use]
    pub fn is_live(self) -> bool {
        matches!(self, Self::Queued | Self::Running | Self::Waiting)
    }

    /// The glyph the row's badge shows.
    fn badge(self) -> char {
        match self {
            Self::Idle => ' ',
            Self::Queued => '\u{2022}',
            Self::Running => crate::view::spinner_frame().chars().next().unwrap_or('*'),
            Self::Waiting => '!',
            Self::Done => '*',
            Self::Failed => '\u{2717}',
            Self::Stopped => '\u{2298}',
        }
    }
}

/// One row of the agents list.
#[derive(Clone, Debug, PartialEq)]
pub struct AgentsRow {
    /// The agent's session. `None` for the main session.
    pub session: Option<SessionId>,
    /// Nesting: 0 for the main session, 1 for its own agents.
    pub depth: usize,
    /// Name of the agent definition, or `kage` for the main session.
    pub name: String,
    /// The task description, or the main session's title.
    pub title: String,
    /// The item a `swarm` call gave this agent. Empty otherwise.
    pub item: String,
    /// Where the session is.
    pub state: AgentsRowState,
    /// What a running agent does now, described like a tool row.
    pub activity: String,
    /// Why the last run failed, while the row reads as failed.
    pub error: Option<String>,
    /// The model the session runs, as `provider:model`. Empty while
    /// unknown.
    pub model: String,
    /// The thinking level its runs send. `None` while unknown or when
    /// the model has no thinking setting.
    pub thinking: Option<ThinkingLevel>,
    /// How long the session has run, its finished runs and the one in
    /// flight together.
    pub elapsed_ms: Option<u64>,
    /// The tokens the session used. Input counts what the cache did not
    /// serve.
    pub usage: TokenUsage,
    /// Known dollars the session cost.
    pub cost: f64,
    /// Whether the cost is recorded, estimated, or missing some usage.
    pub cost_status: CostStatus,
    /// Tool calls the session started. `None` for the main session.
    pub tool_calls: Option<u32>,
}

impl AgentsRow {
    /// What the session does: its activity while running, else its
    /// state.
    fn doing(&self) -> &str {
        match self.state {
            AgentsRowState::Idle => "idle",
            AgentsRowState::Queued => "queued",
            AgentsRowState::Running if self.activity.is_empty() => "running",
            AgentsRowState::Running => &self.activity,
            AgentsRowState::Waiting => "waiting for approval",
            AgentsRowState::Done => "done",
            AgentsRowState::Failed => "failed",
            AgentsRowState::Stopped => "stopped",
        }
    }

    /// The model and the thinking level the row names, `None` while
    /// neither is known. Thinking that is off is left out.
    fn model_label(&self) -> Option<String> {
        let thinking = self.thinking.filter(|level| !level.is_off());
        match (self.model.as_str(), thinking) {
            ("", None) => None,
            ("", Some(level)) => Some(level.label().to_owned()),
            (model, None) => Some(model.to_owned()),
            (model, Some(level)) => Some(format!("{model} \u{b7} {}", level.label())),
        }
    }

    /// The task the row names: a swarm child's item, else its task.
    fn task(&self) -> &str {
        if self.item.is_empty() {
            &self.title
        } else {
            &self.item
        }
    }

    /// The run time, input and output tokens and cost the row shows on
    /// its right, each a label and a value. A fact the row lacks is
    /// `None`.
    fn stats(&self) -> [(&'static str, Option<String>); 4] {
        let used = self.usage.input + self.usage.output > 0;
        [
            (
                "",
                self.elapsed_ms.map(crate::view::tool_view::format_seconds),
            ),
            ("in ", used.then(|| format_tokens(self.usage.input))),
            ("out ", used.then(|| format_tokens(self.usage.output))),
            ("", cost_label(self.cost, self.cost_status)),
        ]
    }

    /// The preview's text: the task in full, then one line per fact
    /// with the values in one column.
    fn details(&self) -> String {
        let state = match (&self.error, self.state) {
            (Some(error), AgentsRowState::Failed) => format!("failed: {error}"),
            _ => self.doing().to_owned(),
        };
        let mut facts = Vec::new();
        if !self.item.is_empty() {
            facts.push(("item", self.item.clone()));
        }
        facts.push(("state", state));
        if !self.model.is_empty() {
            facts.push(("model", self.model.clone()));
        }
        if let Some(thinking) = self.thinking {
            facts.push(("thinking", thinking.label().to_owned()));
        }
        if let Some(ms) = self.elapsed_ms {
            facts.push(("run time", crate::view::tool_view::format_seconds(ms)));
        }
        facts.push(("tokens", tokens_label(self.usage.input, self.usage.output)));
        if self.usage.cache_read + self.usage.cache_write > 0 {
            facts.push((
                "cache",
                format!(
                    "read {} write {}",
                    format_tokens(self.usage.cache_read),
                    format_tokens(self.usage.cache_write)
                ),
            ));
        }
        facts.extend(cost_label(self.cost, self.cost_status).map(|cost| ("cost", cost)));
        if let Some(calls) = self.tool_calls {
            facts.push(("tool calls", calls.to_string()));
        }
        facts.extend(self.session.map(|session| ("session", session.to_string())));
        let key_width = facts.iter().map(|(key, _)| key.len()).max().unwrap_or(0);
        let mut lines = vec![self.title.clone(), String::new()];
        lines.extend(
            facts
                .iter()
                .map(|(key, value)| format!("{key:<key_width$}{GAP}{value}")),
        );
        lines.join("\n")
    }
}

/// `text` padded with spaces to `width` columns.
fn pad(text: &str, width: usize) -> String {
    format!("{text}{}", " ".repeat(width.saturating_sub(text.width())))
}

/// Every row's stats as one right-hand text, each fact right-aligned in
/// a column as wide as its widest value and a fact no row has left
/// out, so the facts line up down the list.
fn stats_columns(rows: &[AgentsRow]) -> Vec<String> {
    let stats: Vec<_> = rows.iter().map(AgentsRow::stats).collect();
    let widths: [usize; 4] = std::array::from_fn(|column| {
        stats
            .iter()
            .filter_map(|facts| facts[column].1.as_deref().map(str::len))
            .max()
            .unwrap_or(0)
    });
    stats
        .iter()
        .map(|facts| {
            facts
                .iter()
                .zip(widths)
                .filter(|(_, width)| *width > 0)
                .map(|((label, value), width)| match value {
                    Some(value) => format!("{label}{value:>width$}"),
                    None => " ".repeat(label.len() + width),
                })
                .collect::<Vec<_>>()
                .join(GAP)
        })
        .collect()
}

/// The band's candidates for `rows`, the first being the main session
/// `main`. Each row's payload is its session id, so the selection stays
/// on its agent while rows move. Stop is offered only while the row's
/// session is live, and stopping every agent only while one is.
#[must_use]
pub fn candidates(rows: &[AgentsRow], main: SessionId) -> Vec<Candidate> {
    let any_live = rows
        .iter()
        .any(|row| row.session.is_some() && row.state.is_live());
    let names: Vec<String> = rows
        .iter()
        .map(|row| format!("{}{}", INDENT.repeat(row.depth.saturating_sub(1)), row.name))
        .collect();
    let name_width = names.iter().map(|name| name.width()).max().unwrap_or(0);
    rows.iter()
        .zip(names)
        .zip(stats_columns(rows))
        .enumerate()
        .map(|(index, ((row, name), stats))| {
            let mut actions = actions_for(CandidateKind::Agent);
            for action in &mut actions {
                if action.id == Action::StopAgent.id() {
                    action.enabled = row.state.is_live();
                } else if action.id == Action::StopAllAgents.id() {
                    action.enabled = any_live;
                }
            }
            Candidate {
                id: CandidateId(u64::try_from(index).unwrap_or(u64::MAX)),
                kind: CandidateKind::Agent,
                label: format!("{}{GAP}{}", pad(&name, name_width), row.task()),
                detail: row.model_label(),
                right: Some(stats),
                group: None,
                badge: Some(row.state.badge()),
                preview: Some(PreviewSpec::Text(row.details())),
                actions,
                disabled: None,
                payload: CandidatePayload::Text(row.session.unwrap_or(main).to_string()),
                range: None,
            }
        })
        .collect()
}

/// The band's status: agents per state, then the tokens and cost of
/// every listed session together, as the footer shows them in the main
/// view.
#[must_use]
pub fn summary(rows: &[AgentsRow]) -> String {
    let agents = || rows.iter().filter(|r| r.session.is_some());
    let mut parts: Vec<String> = vec!["agents".to_owned()];
    parts.extend(
        [
            (AgentsRowState::Running, "running"),
            (AgentsRowState::Waiting, "waiting"),
            (AgentsRowState::Queued, "queued"),
            (AgentsRowState::Done, "done"),
            (AgentsRowState::Failed, "failed"),
            (AgentsRowState::Stopped, "stopped"),
        ]
        .into_iter()
        .filter_map(|(state, word)| {
            let n = agents().filter(|r| r.state == state).count();
            (n > 0).then(|| format!("{n} {word}"))
        }),
    );
    let input: u64 = rows.iter().map(|r| r.usage.input).sum();
    let output: u64 = rows.iter().map(|r| r.usage.output).sum();
    if input + output > 0 {
        parts.push(tokens_label(input, output));
    }
    let cost: f64 = rows.iter().map(|r| r.cost).sum();
    let status = rows.iter().fold(CostStatus::Recorded, |status, row| {
        status.merge(row.cost_status)
    });
    parts.extend(cost_label(cost, status));
    parts.join(" \u{b7} ")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn row(
        session: Option<SessionId>,
        depth: usize,
        name: &str,
        state: AgentsRowState,
    ) -> AgentsRow {
        AgentsRow {
            session,
            depth,
            name: name.to_owned(),
            title: format!("{name} task"),
            item: String::new(),
            state,
            activity: String::new(),
            error: None,
            model: "anthropic:claude".to_owned(),
            thinking: None,
            elapsed_ms: Some(4_000),
            usage: TokenUsage {
                input: 1_000,
                output: 200,
                cache_read: 5_000,
                cache_write: 0,
            },
            cost: 0.1,
            cost_status: CostStatus::Recorded,
            tool_calls: session.map(|_| 3),
        }
    }

    #[test]
    fn rows_show_their_model_time_tokens_and_cost_as_a_tree() {
        let main = SessionId::new();
        let (child, grandchild) = (SessionId::new(), SessionId::new());
        let mut rows = [
            row(None, 0, "kage", AgentsRowState::Idle),
            row(Some(child), 1, "explore", AgentsRowState::Running),
            row(Some(grandchild), 2, "review", AgentsRowState::Done),
        ];
        rows[1].thinking = Some(ThinkingLevel::High);
        rows[2].thinking = Some(ThinkingLevel::Off);
        let listed = candidates(&rows, main);
        let shown: Vec<_> = listed
            .iter()
            .map(|c| (c.label.as_str(), c.detail.as_deref(), c.right.as_deref()))
            .collect();
        assert_eq!(
            shown,
            [
                (
                    "kage      kage task",
                    Some("anthropic:claude"),
                    Some("4s  in 1k  out 200  $0.10")
                ),
                (
                    "explore   explore task",
                    Some("anthropic:claude \u{b7} high"),
                    Some("4s  in 1k  out 200  $0.10")
                ),
                (
                    "  review  review task",
                    Some("anthropic:claude"),
                    Some("4s  in 1k  out 200  $0.10")
                ),
            ]
        );
        assert_eq!(listed[0].payload, CandidatePayload::Text(main.to_string()));
        assert_eq!(
            listed[2].payload,
            CandidatePayload::Text(grandchild.to_string())
        );
    }

    #[test]
    fn stats_line_up_in_columns_and_leave_a_missing_fact_blank() {
        let mut rows = [
            row(None, 0, "kage", AgentsRowState::Idle),
            row(Some(SessionId::new()), 1, "a", AgentsRowState::Done),
            row(Some(SessionId::new()), 1, "b", AgentsRowState::Queued),
        ];
        rows[0].elapsed_ms = Some(242_000);
        rows[0].usage.input = 14_000;
        rows[1].cost = 0.0;
        rows[2].elapsed_ms = None;
        rows[2].usage = TokenUsage::default();
        rows[2].cost = 0.0;
        let right: Vec<_> = candidates(&rows, SessionId::new())
            .into_iter()
            .map(|candidate| candidate.right.unwrap_or_default())
            .collect();
        assert_eq!(
            right,
            [
                "4m 02s  in 14k  out 200  $0.10",
                "    4s  in  1k  out 200       ",
                "                              ",
            ]
        );
    }

    #[test]
    fn only_a_live_agent_offers_stop() {
        let rows = [
            row(Some(SessionId::new()), 1, "a", AgentsRowState::Running),
            row(Some(SessionId::new()), 1, "b", AgentsRowState::Done),
        ];
        let stop = |candidate: &Candidate| {
            candidate
                .actions
                .iter()
                .find(|action| action.id == Action::StopAgent.id())
                .is_some_and(|action| action.enabled)
        };
        let listed = candidates(&rows, SessionId::new());
        assert!(stop(&listed[0]));
        assert!(!stop(&listed[1]));
    }

    #[test]
    fn the_preview_names_why_an_agent_failed() {
        let mut failed = row(Some(SessionId::new()), 1, "a", AgentsRowState::Failed);
        failed.error = Some("the key was refused".to_owned());
        failed.thinking = Some(ThinkingLevel::Medium);
        let listed = candidates(&[failed], SessionId::new());
        let Some(PreviewSpec::Text(text)) = &listed[0].preview else {
            panic!("an agent row previews its details");
        };
        let facts: Vec<_> = text.lines().skip(2).collect();
        assert_eq!(
            facts[..4],
            [
                "state       failed: the key was refused",
                "model       anthropic:claude",
                "thinking    medium",
                "run time    4s",
            ],
            "{text}"
        );
        assert!(facts.contains(&"cache       read 5k write 0"), "{text}");
        assert!(facts.contains(&"tool calls  3"), "{text}");
    }

    #[test]
    fn the_summary_totals_every_row_and_leaves_out_a_cost_of_nothing() {
        let mut rows = vec![
            row(None, 0, "kage", AgentsRowState::Idle),
            row(Some(SessionId::new()), 1, "a", AgentsRowState::Running),
            row(Some(SessionId::new()), 1, "b", AgentsRowState::Failed),
        ];
        rows[2].cost_status = CostStatus::Incomplete;
        assert_eq!(
            summary(&rows),
            "agents \u{b7} 1 running \u{b7} 1 failed \u{b7} in 3k out 600 \u{b7} $0.30 (partial)"
        );
        for row in &mut rows {
            row.cost = 0.0;
        }
        assert!(!summary(&rows).contains('$'), "{}", summary(&rows));
    }
}
