//! The `/usage` band: what the main session and its agents spent and
//! did. One row per fact (context, cost, time, tools, edits) and one
//! per model, each with its details in the preview.

use std::collections::BTreeMap;
use std::fmt::Write as _;

use chrono::{DateTime, Local, Utc};
use kage_core::protocol::UsageReport;
use kage_core::{CostStatus, TokenUsage};
use unicode_width::UnicodeWidthStr;

use crate::overlay::ivy::{Candidate, CandidateId, CandidateKind, CandidatePayload, PreviewSpec};
use crate::usage::{SessionUsage, cost_label, format_tokens, tokens_label};

/// Space between a row's columns and between a preview key and value.
const GAP: &str = "  ";

/// Cells of the context bar.
const BAR_WIDTH: usize = 16;

/// The group of the rows about the whole session.
const SESSION_GROUP: &str = "Session";

/// The group of the per-model rows.
const MODELS_GROUP: &str = "Models";

/// One agent's part of the usage, as the agent tree holds it.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct AgentUsage {
    /// The agent's name.
    pub name: String,
    /// The model it ran.
    pub model: String,
    /// The tokens it used.
    pub tokens: TokenUsage,
    /// Its spend in USD.
    pub cost: f64,
    /// Pricing quality of `cost`.
    pub cost_status: CostStatus,
    /// The tool calls it made.
    pub tool_calls: u32,
    /// How long it ran, when known.
    pub run_ms: Option<u64>,
}

/// What the usage band shows.
#[derive(Debug)]
pub struct UsageView<'a> {
    /// The main session's own live numbers, its agents aside.
    pub session: &'a SessionUsage,
    /// The agents under the main session.
    pub agents: &'a [AgentUsage],
    /// What the host rebuilt from the session's record, once it
    /// answered. Without it the band shows only the context, the cost
    /// and the models.
    pub report: Option<&'a UsageReport>,
    /// When the band is drawn, to say how long ago the session started.
    pub now: DateTime<Utc>,
}

/// One model's tokens and cost, the main session's and its agents'
/// together.
#[derive(Debug, Default)]
struct ModelRow {
    tokens: TokenUsage,
    cost: f64,
    cost_status: CostStatus,
    agents: Vec<String>,
}

impl UsageView<'_> {
    /// The tokens and cost of the main session and every agent, as the
    /// footer counts them.
    fn totals(&self) -> (TokenUsage, f64, CostStatus) {
        let session = self.session;
        let mut tokens = TokenUsage {
            input: session.input_tokens,
            output: session.output_tokens,
            cache_read: session.cache_read_tokens,
            cache_write: session.cache_write_tokens,
        };
        let (mut cost, mut status) = (session.total_cost, session.cost_status);
        for agent in self.agents {
            add_tokens(&mut tokens, agent.tokens);
            cost += agent.cost;
            status = status.merge(agent.cost_status);
        }
        (tokens, cost, status)
    }

    /// One row per model, the costliest first: the report's split of
    /// the main session, or without it the session's totals under its
    /// model, with each agent added under the model it ran.
    fn models(&self) -> Vec<(String, ModelRow)> {
        let mut rows: BTreeMap<String, ModelRow> = BTreeMap::new();
        match self.report {
            Some(report) => {
                for model in &report.models {
                    add_model(
                        &mut rows,
                        &model.model,
                        model.tokens,
                        model.cost,
                        model.cost_status,
                    );
                }
            }
            None if !self.session.model.is_empty() => {
                let session = self.session;
                add_model(
                    &mut rows,
                    &session.model,
                    TokenUsage {
                        input: session.input_tokens,
                        output: session.output_tokens,
                        cache_read: session.cache_read_tokens,
                        cache_write: session.cache_write_tokens,
                    },
                    session.total_cost,
                    session.cost_status,
                );
            }
            None => {}
        }
        for agent in self.agents.iter().filter(|agent| !agent.model.is_empty()) {
            add_model(
                &mut rows,
                &agent.model,
                agent.tokens,
                agent.cost,
                agent.cost_status,
            )
            .agents
            .push(agent.name.clone());
        }
        let mut rows: Vec<(String, ModelRow)> = rows.into_iter().collect();
        rows.sort_by(|(_, a), (_, b)| {
            b.cost
                .total_cmp(&a.cost)
                .then_with(|| total_tokens(b.tokens).cmp(&total_tokens(a.tokens)))
        });
        rows
    }
}

/// The band's rows: the session facts, then one per model.
#[must_use]
pub fn candidates(view: &UsageView<'_>) -> Vec<Candidate> {
    let mut facts = vec![context_row(view.session), cost_row(view)];
    if let Some(report) = view.report {
        facts.push(time_row(view, report));
        facts.push(tools_row(view, report));
        facts.push(edits_row(report));
    }
    let fact_width = facts.iter().map(|fact| fact.0.len()).max().unwrap_or(0);
    let mut rows: Vec<Candidate> = facts
        .into_iter()
        .map(|(name, value, preview)| Row {
            key: name.to_owned(),
            label: format!("{name:<fact_width$}{GAP}{value}"),
            right: None,
            group: SESSION_GROUP,
            preview,
        })
        .map(Row::candidate)
        .collect();
    let models = view.models();
    let models_cost = models_cost(&models);
    let name_width = models
        .iter()
        .map(|(model, _)| model.width())
        .max()
        .unwrap_or(0);
    let stats = model_stats(&models);
    rows.extend(models.iter().zip(stats).map(|((model, row), stats)| {
        Row {
            key: format!("model:{model}"),
            label: format!("{}{GAP}{stats}", pad(model, name_width)),
            right: cost_label(row.cost, row.cost_status),
            group: MODELS_GROUP,
            preview: model_details(model, row, models_cost),
        }
        .candidate()
    }));
    for (index, row) in rows.iter_mut().enumerate() {
        row.id = CandidateId(u64::try_from(index).unwrap_or(u64::MAX));
    }
    rows
}

/// The band's status: the tokens and cost of the session and its
/// agents, as the footer shows them.
#[must_use]
pub fn summary(view: &UsageView<'_>) -> String {
    let (tokens, cost, status) = view.totals();
    let mut parts = vec![
        "Usage".to_owned(),
        tokens_label(tokens.input, tokens.output),
    ];
    parts.extend(cost_label(cost, status));
    parts.join(" \u{b7} ")
}

/// One band row before it becomes a candidate.
struct Row {
    key: String,
    label: String,
    right: Option<String>,
    group: &'static str,
    preview: String,
}

impl Row {
    fn candidate(self) -> Candidate {
        Candidate {
            id: CandidateId(0),
            kind: CandidateKind::Usage,
            label: self.label,
            detail: None,
            right: self.right,
            group: Some(self.group.to_owned()),
            badge: None,
            preview: Some(PreviewSpec::Text(self.preview)),
            actions: Vec::new(),
            disabled: None,
            payload: CandidatePayload::Text(self.key),
            range: None,
        }
    }
}

/// A fact row: its name, its value and its preview.
type Fact = (&'static str, String, String);

fn context_row(session: &SessionUsage) -> Fact {
    let about = if session.context_estimated { "~" } else { "" };
    let used = format_tokens(session.current_context);
    let mut facts = Vec::new();
    if !session.model.is_empty() {
        facts.push(("model", kage_core::canonical_model(&session.model)));
    }
    let value = if session.context_window == 0 {
        facts.push(("used", format!("{about}{used}")));
        facts.push(("window", "unknown".to_owned()));
        format!("{about}{used} used, window unknown")
    } else {
        let percent = percent(session.current_context, session.context_window);
        facts.push(("used", format!("{about}{used} ({about}{percent}%)")));
        facts.push((
            "free",
            format_tokens(
                session
                    .context_window
                    .saturating_sub(session.current_context),
            ),
        ));
        facts.push(("window", format_tokens(session.context_window)));
        format!(
            "{}  {about}{percent}%  {about}{used} of {}",
            bar(session.current_context, session.context_window),
            format_tokens(session.context_window)
        )
    };
    let mut preview = details("Context window", &facts);
    if session.context_estimated {
        preview.push_str("\n\n~ marks an estimate after a compaction, until the next reply.");
    }
    ("context", value, preview)
}

fn cost_row(view: &UsageView<'_>) -> Fact {
    let (_, total, status) = view.totals();
    let agents_cost: f64 = view.agents.iter().map(|agent| agent.cost).sum();
    let agents_status = view
        .agents
        .iter()
        .fold(CostStatus::Recorded, |status, agent| {
            status.merge(agent.cost_status)
        });
    let mut value = cost_label(total, status).unwrap_or_else(|| "nothing spent".to_owned());
    if let Some(agents) = cost_label(agents_cost, agents_status) {
        let _ = write!(
            value,
            ", {agents} of it by {}",
            count(view.agents.len(), "agent", "agents")
        );
    }
    let models = view.models();
    let models_cost = models_cost(&models);
    let width = models
        .iter()
        .map(|(model, _)| model.width())
        .max()
        .unwrap_or(0);
    let mut lines = vec!["Cost".to_owned(), String::new()];
    lines.extend(models.iter().filter_map(|(model, row)| {
        let cost = cost_label(row.cost, row.cost_status)?;
        Some(format!(
            "{}{GAP}{cost}{}",
            pad(model, width),
            share(row.cost, models_cost)
        ))
    }));
    if lines.len() == 2 {
        lines.push("Nothing with a known price has been used yet.".to_owned());
    }
    match status {
        CostStatus::Recorded => {}
        CostStatus::Estimated => {
            lines.extend([
                String::new(),
                "~ marks an estimate at today's prices.".to_owned(),
            ]);
        }
        CostStatus::Incomplete => lines.extend([
            String::new(),
            "This is only a part. Some usage has no known price.".to_owned(),
        ]),
    }
    ("cost", value, lines.join("\n"))
}

fn time_row(view: &UsageView<'_>, report: &UsageReport) -> Fact {
    let tools_ms = report.busy_ms.saturating_sub(report.model_ms);
    let value = format!(
        "{} busy, {} on models",
        duration(report.busy_ms),
        duration(report.model_ms)
    );
    let mut facts = vec![
        ("busy", duration(report.busy_ms)),
        ("on models", duration(report.model_ms)),
        ("in tools", duration(tools_ms)),
    ];
    if report.prompts > 0 {
        facts.push((
            "per prompt",
            duration(report.busy_ms / u64::from(report.prompts)),
        ));
    }
    let run_ms: u64 = view.agents.iter().filter_map(|agent| agent.run_ms).sum();
    if run_ms > 0 {
        facts.push((
            "agents",
            format!(
                "{} over {}",
                duration(run_ms),
                count(view.agents.len(), "agent", "agents")
            ),
        ));
    }
    if let Some(started) = report.started {
        facts.push((
            "started",
            format!(
                "{}, {} ago",
                started.with_timezone(&Local).format("%Y-%m-%d %H:%M"),
                duration(
                    u64::try_from((view.now - started).num_milliseconds()).unwrap_or_default()
                )
            ),
        ));
    }
    let mut preview = details("Time", &facts);
    preview.push_str(
        "\n\nbusy is the time on models and in tools, without the pauses before your prompts.",
    );
    ("time", value, preview)
}

fn tools_row(view: &UsageView<'_>, report: &UsageReport) -> Fact {
    let calls: u32 = report.tools.iter().map(|(_, calls)| calls).sum();
    let agent_calls: u32 = view.agents.iter().map(|agent| agent.tool_calls).sum();
    let mut value = format!(
        "{} over {}",
        count(calls as usize, "call", "calls"),
        count(report.prompts as usize, "prompt", "prompts")
    );
    if agent_calls > 0 {
        let _ = write!(value, ", {agent_calls} more by agents");
    }
    let width = report
        .tools
        .iter()
        .map(|(tool, _)| tool.width())
        .max()
        .unwrap_or(0)
        .max("agents".len());
    let number_width = report
        .tools
        .iter()
        .map(|(_, calls)| calls.to_string().len())
        .chain([agent_calls.to_string().len()])
        .max()
        .unwrap_or(1);
    let mut lines = vec!["Tool calls".to_owned(), String::new()];
    lines.extend(
        report
            .tools
            .iter()
            .map(|(tool, calls)| format!("{}{GAP}{calls:>number_width$}", pad(tool, width))),
    );
    if agent_calls > 0 {
        lines.push(format!(
            "{}{GAP}{agent_calls:>number_width$}",
            pad("agents", width)
        ));
    }
    if lines.len() == 2 {
        lines.push("No tools have been called yet.".to_owned());
    }
    if report.compactions > 0 {
        lines.extend([
            String::new(),
            format!(
                "compacted {}",
                count(report.compactions as usize, "time", "times")
            ),
        ]);
    }
    ("tools", value, lines.join("\n"))
}

fn edits_row(report: &UsageReport) -> Fact {
    let added: u64 = report.edits.iter().map(|edit| edit.added).sum();
    let removed: u64 = report.edits.iter().map(|edit| edit.removed).sum();
    let value = if report.edits.is_empty() {
        "no files edited".to_owned()
    } else {
        format!(
            "+{added} -{removed} across {}",
            count(report.edits.len(), "file", "files")
        )
    };
    let added_width = report
        .edits
        .iter()
        .map(|edit| edit.added.to_string().len())
        .max()
        .unwrap_or(0)
        + 1;
    let removed_width = report
        .edits
        .iter()
        .map(|edit| edit.removed.to_string().len())
        .max()
        .unwrap_or(0)
        + 1;
    let mut lines = vec!["Edits".to_owned(), String::new()];
    lines.extend(report.edits.iter().map(|edit| {
        format!(
            "{:>added_width$}{GAP}{:>removed_width$}{GAP}{}",
            format!("+{}", edit.added),
            format!("-{}", edit.removed),
            edit.path
        )
    }));
    if report.edits.is_empty() {
        lines.push("No file has been changed yet.".to_owned());
    }
    lines.extend([
        String::new(),
        "Counted from edit and write calls. A write counts its lines as added.".to_owned(),
    ]);
    ("edits", value, lines.join("\n"))
}

/// Each model row's tokens in columns, each fact right-aligned as wide
/// as its widest value, so they line up down the list.
fn model_stats(models: &[(String, ModelRow)]) -> Vec<String> {
    let stats: Vec<[(&str, String); 3]> = models
        .iter()
        .map(|(_, row)| {
            [
                ("in ", format_tokens(row.tokens.input)),
                ("out ", format_tokens(row.tokens.output)),
                (
                    "cache ",
                    format_tokens(row.tokens.cache_read.saturating_add(row.tokens.cache_write)),
                ),
            ]
        })
        .collect();
    let widths: [usize; 3] = std::array::from_fn(|column| {
        stats
            .iter()
            .map(|facts| facts[column].1.len())
            .max()
            .unwrap_or(0)
    });
    stats
        .iter()
        .map(|facts| {
            facts
                .iter()
                .zip(widths)
                .map(|((label, value), width)| format!("{label}{value:>width$}"))
                .collect::<Vec<_>>()
                .join(GAP)
        })
        .collect()
}

/// What the model rows cost together, the whole each row's share is of.
fn models_cost(models: &[(String, ModelRow)]) -> f64 {
    models.iter().map(|(_, row)| row.cost).sum()
}

fn model_details(model: &str, row: &ModelRow, total_cost: f64) -> String {
    let tokens = row.tokens;
    let mut facts = vec![
        ("input", format_tokens(tokens.input)),
        ("output", format_tokens(tokens.output)),
        ("cache read", format_tokens(tokens.cache_read)),
        ("cache write", format_tokens(tokens.cache_write)),
    ];
    let prompt = tokens
        .input
        .saturating_add(tokens.cache_read)
        .saturating_add(tokens.cache_write);
    if prompt > 0 {
        facts.push((
            "cache hits",
            format!("{}% of the prompt", percent(tokens.cache_read, prompt)),
        ));
    }
    if let Some(cost) = cost_label(row.cost, row.cost_status) {
        facts.push(("cost", format!("{cost}{}", share(row.cost, total_cost))));
    }
    if !row.agents.is_empty() {
        facts.push(("agents", agent_names(&row.agents)));
    }
    details(model, &facts)
}

/// `names` with each repeated name counted once: `explore x2, general`.
fn agent_names(names: &[String]) -> String {
    let mut counted: Vec<(&str, usize)> = Vec::new();
    for name in names {
        match counted.iter_mut().find(|(seen, _)| seen == name) {
            Some((_, times)) => *times += 1,
            None => counted.push((name, 1)),
        }
    }
    counted
        .into_iter()
        .map(|(name, times)| match times {
            1 => name.to_owned(),
            _ => format!("{name} x{times}"),
        })
        .collect::<Vec<_>>()
        .join(", ")
}

/// A preview: `title`, then each fact with its key padded so the
/// values line up.
fn details(title: &str, facts: &[(&str, String)]) -> String {
    let key_width = facts.iter().map(|(key, _)| key.len()).max().unwrap_or(0);
    let mut lines = vec![title.to_owned(), String::new()];
    lines.extend(
        facts
            .iter()
            .map(|(key, value)| format!("{key:<key_width$}{GAP}{value}")),
    );
    lines.join("\n")
}

/// `used` of `total` as a bar of full and light cells, rounded to the
/// nearest cell.
fn bar(used: u64, total: u64) -> String {
    let cells = BAR_WIDTH as u64;
    let filled = used
        .saturating_mul(cells)
        .saturating_add(total / 2)
        .checked_div(total)
        .unwrap_or(0)
        .min(cells);
    let filled = usize::try_from(filled).unwrap_or(BAR_WIDTH);
    format!(
        "{}{}",
        "\u{2588}".repeat(filled),
        "\u{2591}".repeat(BAR_WIDTH - filled)
    )
}

/// `part` of `whole` in whole percent, rounded.
fn percent(part: u64, whole: u64) -> u64 {
    part.saturating_mul(100)
        .saturating_add(whole / 2)
        .checked_div(whole)
        .unwrap_or(0)
}

/// `, N% of the total` for `part` of a positive `total` cost.
fn share(part: f64, total: f64) -> String {
    if total > 0.0 && part > 0.0 {
        format!(", {:.0}% of the total", part / total * 100.0)
    } else {
        String::new()
    }
}

/// A duration in its two largest units: `45s`, `12m 04s`, `3h 05m`,
/// `2d 04h`.
fn duration(ms: u64) -> String {
    let seconds = ms / 1000;
    match seconds {
        0..60 => format!("{seconds}s"),
        60..3_600 => format!("{}m {:02}s", seconds / 60, seconds % 60),
        3_600..86_400 => format!("{}h {:02}m", seconds / 3_600, seconds % 3_600 / 60),
        _ => format!("{}d {:02}h", seconds / 86_400, seconds % 86_400 / 3_600),
    }
}

/// `n` and the noun for it: `1 file`, `3 files`.
fn count(n: usize, one: &str, many: &str) -> String {
    format!("{n} {}", if n == 1 { one } else { many })
}

/// Adds `tokens` and `cost` to `model`'s row, made on first use, and
/// returns the row.
fn add_model<'a>(
    rows: &'a mut BTreeMap<String, ModelRow>,
    model: &str,
    tokens: TokenUsage,
    cost: f64,
    status: CostStatus,
) -> &'a mut ModelRow {
    let row = rows.entry(kage_core::canonical_model(model)).or_default();
    add_tokens(&mut row.tokens, tokens);
    row.cost += cost;
    row.cost_status = row.cost_status.merge(status);
    row
}

fn total_tokens(tokens: TokenUsage) -> u64 {
    tokens
        .input
        .saturating_add(tokens.output)
        .saturating_add(tokens.cache_read)
        .saturating_add(tokens.cache_write)
}

fn add_tokens(total: &mut TokenUsage, tokens: TokenUsage) {
    total.input = total.input.saturating_add(tokens.input);
    total.output = total.output.saturating_add(tokens.output);
    total.cache_read = total.cache_read.saturating_add(tokens.cache_read);
    total.cache_write = total.cache_write.saturating_add(tokens.cache_write);
}

/// `text` padded with spaces to `width` columns.
fn pad(text: &str, width: usize) -> String {
    format!("{text}{}", " ".repeat(width.saturating_sub(text.width())))
}

#[cfg(test)]
mod tests {
    use kage_core::protocol::ModelUsage;

    use super::*;

    fn tokens(input: u64) -> TokenUsage {
        TokenUsage {
            input,
            ..TokenUsage::default()
        }
    }

    fn agent(name: &str, model: &str, cost: f64) -> AgentUsage {
        AgentUsage {
            name: name.into(),
            model: model.into(),
            tokens: tokens(10),
            cost,
            tool_calls: 2,
            run_ms: Some(90_000),
            ..AgentUsage::default()
        }
    }

    fn preview(rows: &[Candidate], key: &str) -> String {
        let row = rows
            .iter()
            .find(|row| row.payload == CandidatePayload::Text(key.into()))
            .unwrap_or_else(|| panic!("no {key} row"));
        match &row.preview {
            Some(PreviewSpec::Text(text)) => text.clone(),
            other => panic!("no text preview: {other:?}"),
        }
    }

    #[test]
    fn agents_add_to_the_model_they_ran_and_models_sort_by_cost() {
        let session = SessionUsage::default();
        let report = UsageReport {
            models: vec![ModelUsage {
                model: "p/main".into(),
                tokens: tokens(100),
                cost: 0.5,
                ..ModelUsage::default()
            }],
            ..UsageReport::default()
        };
        let agents = [
            agent("explore", "p:cheap", 0.25),
            agent("explore", "p:cheap", 0.25),
            agent("general", "p/main", 0.5),
        ];
        let view = UsageView {
            session: &session,
            agents: &agents,
            report: Some(&report),
            now: Utc::now(),
        };
        let rows = candidates(&view);
        let models: Vec<&str> = rows
            .iter()
            .filter(|row| row.group.as_deref() == Some(MODELS_GROUP))
            .map(|row| row.label.split_whitespace().next().unwrap())
            .collect();
        assert_eq!(models, ["p/main", "p/cheap"]);
        let cheap = preview(&rows, "model:p/cheap");
        assert!(cheap.contains("agents       explore x2"), "{cheap}");
        assert!(cheap.contains("$0.50, 33% of the total"), "{cheap}");
        let main = preview(&rows, "model:p/main");
        assert!(main.contains("input        110"), "{main}");
        assert!(main.contains("agents       general"), "{main}");
        let time = preview(&rows, "time");
        assert!(time.contains("4m 30s over 3 agents"), "{time}");
        assert!(rows.iter().any(|row| {
            row.label
                .contains("0 calls over 0 prompts, 6 more by agents")
        }));
    }

    #[test]
    fn without_a_report_the_session_counts_under_its_model() {
        let session = SessionUsage {
            model: "p:m".into(),
            input_tokens: 40,
            total_cost: 0.1,
            ..SessionUsage::default()
        };
        let view = UsageView {
            session: &session,
            agents: &[],
            report: None,
            now: Utc::now(),
        };
        let rows = candidates(&view);
        let keys: Vec<&CandidatePayload> = rows.iter().map(|row| &row.payload).collect();
        assert_eq!(
            keys,
            [
                &CandidatePayload::Text("context".into()),
                &CandidatePayload::Text("cost".into()),
                &CandidatePayload::Text("model:p/m".into()),
            ]
        );
        assert!(preview(&rows, "model:p/m").contains("input        40"));
    }

    #[test]
    fn durations_keep_their_two_largest_units() {
        assert_eq!(duration(45_900), "45s");
        assert_eq!(duration(724_000), "12m 04s");
        assert_eq!(duration(11_100_000), "3h 05m");
        assert_eq!(duration(187_200_000), "2d 04h");
    }
}
