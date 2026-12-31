//! The text of tool calls and their output for the terminal.
//!
//! What a call is named comes from [`kage_client::tool_label`]. The rest
//! is a display transform. The text the model receives is never touched:
//! [`shell_output`] and [`agent_output`] strip the model-facing labels
//! and wrapper from a copy for painting only.

use kage_core::agent_report::{AgentLimit, AgentReport, ReportState};
use kage_core::event::AGENT_NO_REPLY_TEXT as NO_REPLY;
use serde_json::Value;

use super::{UnicodeWidthStr, pad_to_width};
pub use kage_client::tool_label::{
    ToolBody, ToolLabel, ToolPhase, args, describe, edit_label, field, plan_title, plural, question,
};

/// How a [`BodyLine`] is painted.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LineKind {
    /// Plain output text.
    Text,
    /// A dim marker such as `stderr`.
    Marker,
}

/// One display line of a tool body.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BodyLine {
    /// How the line is painted.
    pub kind: LineKind,
    /// The line text.
    pub text: String,
}

impl BodyLine {
    fn new(kind: LineKind, text: impl Into<String>) -> Self {
        Self {
            kind,
            text: text.into(),
        }
    }
}

/// How a `shell` command ended, read from its output text.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ShellExit {
    /// The command exited with this code.
    Code(i32),
    /// The command was killed by a signal.
    Signal,
}

/// How an agent's run ended, read from its `agent` call result.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AgentEnd {
    /// The agent completed its task.
    Done,
    /// The agent was stopped before it finished.
    Stopped,
    /// The agent's run failed.
    Failed,
    /// The agent runs in the background; its result comes later.
    Background,
    /// A limit ended the agent's run.
    Limited(AgentLimit),
}

impl AgentEnd {
    /// The state word a finished row paints on the right.
    #[must_use]
    pub fn word(self) -> &'static str {
        match self {
            Self::Done => "done",
            Self::Stopped => "stopped",
            Self::Failed => "failed",
            Self::Background => "background",
            Self::Limited(limit) => limit.label(),
        }
    }

    /// Whether the run was cut short, so it reads like an interrupted
    /// call rather than a finished or failed one.
    #[must_use]
    pub fn interrupted(self) -> bool {
        matches!(
            self,
            Self::Stopped | Self::Limited(AgentLimit::Time | AgentLimit::Budget)
        )
    }
}

/// Split `shell` output text into display lines and the exit status.
///
/// Drops the `stdout:` label and the trailing `exit: N` line, which are
/// meant for the model. A dim `stderr` marker separates the streams
/// only when both have output. `(no output)` gives no lines. Text that
/// does not end in an `exit:` line comes back whole with no status.
#[must_use]
pub fn shell_output(text: &str) -> (Vec<BodyLine>, Option<ShellExit>) {
    let (rest, exit) = match text.rsplit_once("\nexit: ") {
        Some((rest, "signal")) => (rest, Some(ShellExit::Signal)),
        Some((rest, code)) => match code.parse() {
            Ok(code) => (rest, Some(ShellExit::Code(code))),
            Err(_) => (text, None),
        },
        None => (text, None),
    };
    let mut lines = Vec::new();
    if rest == "(no output)" {
        return (lines, exit);
    }
    let mut push = |kind, s: &str| lines.extend(s.lines().map(|l| BodyLine::new(kind, l)));
    if let Some(out) = rest.strip_prefix("stdout:\n") {
        match out.split_once("\nstderr:\n") {
            Some((out, err)) => {
                push(LineKind::Text, out);
                push(LineKind::Marker, "stderr");
                push(LineKind::Text, err);
            }
            None => push(LineKind::Text, out),
        }
    } else {
        push(
            LineKind::Text,
            rest.strip_prefix("stderr:\n").unwrap_or(rest),
        );
    }
    (lines, exit)
}

/// Split an `agent` call result into display lines and how the agent
/// ended.
///
/// Drops the `<agent ...>` wrapper the model reads. A stopped agent's
/// first line says so before its partial reply. Text without the
/// wrapper, such as a refused start, comes back whole with no end.
#[must_use]
pub fn agent_output(text: &str) -> (Vec<BodyLine>, Option<AgentEnd>) {
    let Some(report) = AgentReport::parse(text) else {
        let lines = text.lines().map(|l| BodyLine::new(LineKind::Text, l));
        return (lines.collect(), None);
    };
    let end = match (report.state, report.limit) {
        (ReportState::Started, _) => {
            let line = "Runs in the background. Its result arrives as a message.";
            return (
                vec![BodyLine::new(LineKind::Text, line)],
                Some(AgentEnd::Background),
            );
        }
        (ReportState::Failed, _) => AgentEnd::Failed,
        (_, Some(limit)) => AgentEnd::Limited(limit),
        (ReportState::Completed, None) => AgentEnd::Done,
        (ReportState::Cancelled, None) => AgentEnd::Stopped,
    };
    let body = report.body.as_str();
    let mut lines: Vec<BodyLine> = body
        .lines()
        .map(|l| BodyLine::new(LineKind::Text, l))
        .collect();
    let why = match end {
        AgentEnd::Stopped => Some("Stopped by you"),
        AgentEnd::Limited(AgentLimit::Time) => Some("Stopped at the time limit"),
        AgentEnd::Limited(AgentLimit::Budget) => {
            Some("Stopped when the agents reached the token budget")
        }
        _ => None,
    };
    if let Some(why) = why {
        match lines.first_mut() {
            Some(first) if body != NO_REPLY => {
                first.text = format!("{why}. Partial reply: {}", first.text);
            }
            _ => {
                lines = vec![BodyLine::new(
                    LineKind::Text,
                    format!("{why} before it replied."),
                )];
            }
        }
    }
    (lines, Some(end))
}

/// The stat line of an agent card: the tool count and, once the agent
/// used any, its tokens (`14 tools`, a middle dot, `22k tok`).
#[must_use]
pub fn agent_stats(tool_calls: u32, tokens: u64) -> String {
    let tools = usize::try_from(tool_calls).unwrap_or(usize::MAX);
    let tools = format!("{tools} {}", plural(tools, "tool", "tools"));
    if tokens == 0 {
        return tools;
    }
    format!("{tools} \u{b7} {} tok", crate::usage::format_tokens(tokens))
}

/// The arguments of a call as `(key, value)` rows. Keys are padded to
/// one width so values line up. Values are cut to their first line with
/// a `(+N lines)` note, and non-string values are compact JSON. Null
/// arguments count as absent and get no row.
#[must_use]
pub fn arg_rows(input: &Value) -> Vec<(String, String)> {
    let args = args(input);
    let width = args.iter().map(|(key, _)| key.width()).max().unwrap_or(0);
    args.into_iter()
        .map(|(key, value)| (pad_to_width(key, width), value))
        .collect()
}

/// Format elapsed time in whole seconds (`0s`, `14s`), then minutes and
/// seconds (`1m 05s`). The working row and the thinking block share it,
/// so their clocks read alike.
#[must_use]
pub fn format_seconds(ms: u64) -> String {
    if ms < 60_000 {
        format!("{}s", ms / 1000)
    } else {
        format_elapsed(ms)
    }
}

/// Format a duration for a tool row: tenths below ten seconds (`0.1s`,
/// `4.9s`), whole seconds below a minute (`14s`), then minutes and
/// seconds (`1m 05s`).
#[must_use]
pub fn format_elapsed(ms: u64) -> String {
    let tenths = ms.saturating_add(50) / 100;
    if tenths < 100 {
        return format!("{}.{}s", tenths / 10, tenths % 10);
    }
    let secs = ms.saturating_add(500) / 1000;
    if secs < 60 {
        format!("{secs}s")
    } else {
        format!("{}m {:02}s", secs / 60, secs % 60)
    }
}

/// The plan document of an `exit_plan` call without the `#` heading
/// its row header already shows.
#[must_use]
pub fn plan_document(input: &Value) -> &str {
    let plan = field(input, "plan").trim_start();
    match plan.strip_prefix("# ") {
        Some(rest) => rest
            .split_once('\n')
            .map_or("", |(_, body)| body)
            .trim_start(),
        None => plan,
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    fn texts(lines: &[BodyLine]) -> Vec<(LineKind, &str)> {
        lines.iter().map(|l| (l.kind, l.text.as_str())).collect()
    }

    #[test]
    fn shell_output_stdout_only() {
        let (lines, exit) = shell_output("stdout:\nhello\nworld\n\nexit: 0");
        assert_eq!(
            texts(&lines),
            [(LineKind::Text, "hello"), (LineKind::Text, "world")]
        );
        assert_eq!(exit, Some(ShellExit::Code(0)));
    }

    #[test]
    fn shell_output_stderr_only_has_no_marker() {
        let (lines, exit) = shell_output("stderr:\noops\n\nexit: 0");
        assert_eq!(texts(&lines), [(LineKind::Text, "oops")]);
        assert_eq!(exit, Some(ShellExit::Code(0)));
    }

    #[test]
    fn shell_output_both_streams_get_a_marker() {
        let (lines, _) = shell_output("stdout:\nout\n\nstderr:\nerr\n\nexit: 0");
        assert_eq!(
            texts(&lines),
            [
                (LineKind::Text, "out"),
                (LineKind::Marker, "stderr"),
                (LineKind::Text, "err"),
            ]
        );
    }

    #[test]
    fn shell_output_no_output() {
        let (lines, exit) = shell_output("(no output)\nexit: 0");
        assert!(lines.is_empty());
        assert_eq!(exit, Some(ShellExit::Code(0)));
    }

    #[test]
    fn shell_output_non_zero_exit_and_signal() {
        let (lines, exit) = shell_output("stderr:\nboom\n\nexit: 101");
        assert_eq!(texts(&lines), [(LineKind::Text, "boom")]);
        assert_eq!(exit, Some(ShellExit::Code(101)));

        let (lines, exit) = shell_output("(no output)\nexit: signal");
        assert!(lines.is_empty());
        assert_eq!(exit, Some(ShellExit::Signal));
    }

    #[test]
    fn shell_output_without_exit_line_is_kept_whole() {
        let (lines, exit) = shell_output("bash timed out after 150ms");
        assert_eq!(
            texts(&lines),
            [(LineKind::Text, "bash timed out after 150ms")]
        );
        assert_eq!(exit, None);
    }

    #[test]
    fn agent_output_strips_the_wrapper() {
        let wrap = |state: &str, body: &str| {
            format!(
                "<agent name=\"explore\" session=\"01K62W8Q3T9V5M2C7X4B1N0R6S\" state=\"{state}\">\n{body}\n</agent>"
            )
        };
        let (lines, end) = agent_output(&wrap("completed", "one\ntwo"));
        assert_eq!(
            texts(&lines),
            [(LineKind::Text, "one"), (LineKind::Text, "two")]
        );
        assert_eq!(end, Some(AgentEnd::Done));

        let (lines, end) = agent_output(&wrap("cancelled", "so far"));
        assert_eq!(
            texts(&lines),
            [(LineKind::Text, "Stopped by you. Partial reply: so far")]
        );
        assert_eq!(end, Some(AgentEnd::Stopped));

        let (lines, _) = agent_output(&wrap("cancelled", NO_REPLY));
        assert_eq!(
            texts(&lines),
            [(LineKind::Text, "Stopped by you before it replied.")]
        );

        let (lines, end) = agent_output(&wrap("failed", "rate limited"));
        assert_eq!(texts(&lines), [(LineKind::Text, "rate limited")]);
        assert_eq!(end, Some(AgentEnd::Failed));

        let (lines, end) = agent_output("unknown agent x (valid agents: explore)");
        assert_eq!(lines.len(), 1);
        assert_eq!(end, None);
    }

    #[test]
    fn agent_stats_show_tokens_once_used() {
        assert_eq!(agent_stats(0, 0), "0 tools");
        assert_eq!(agent_stats(1, 0), "1 tool");
        assert_eq!(agent_stats(14, 22_000), "14 tools \u{b7} 22k tok");
    }

    #[test]
    fn arg_rows_align_keys_and_cut_values() {
        let rows = arg_rows(&json!({
            "repo": "qaidvoid/kage",
            "title": "Palette leads with quit",
            "body": "The slash palette lists quit first.\na\nb\nc",
            "n": 2,
        }));
        assert_eq!(
            rows,
            [
                ("repo ".to_owned(), "qaidvoid/kage".to_owned()),
                ("title".to_owned(), "Palette leads with quit".to_owned()),
                (
                    "body ".to_owned(),
                    "The slash palette lists quit first. (+3 lines)".to_owned()
                ),
                ("n    ".to_owned(), "2".to_owned()),
            ]
        );
        assert!(arg_rows(&Value::Null).is_empty());
    }

    #[test]
    fn seconds_floor_then_switch_to_minutes() {
        assert_eq!(format_seconds(900), "0s");
        assert_eq!(format_seconds(1_700), "1s");
        assert_eq!(format_seconds(59_999), "59s");
        assert_eq!(format_seconds(65_000), "1m 05s");
    }

    #[test]
    fn elapsed_formatting() {
        assert_eq!(format_elapsed(50), "0.1s");
        assert_eq!(format_elapsed(4_900), "4.9s");
        assert_eq!(format_elapsed(9_950), "10s");
        assert_eq!(format_elapsed(14_000), "14s");
        assert_eq!(format_elapsed(65_000), "1m 05s");
    }
}
