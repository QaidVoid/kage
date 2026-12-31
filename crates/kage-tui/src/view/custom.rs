//! Widget for [`Block::Custom`] - plugin / host-injected blocks
//! whose `kind` the core does not interpret.
//!
//! Internal `kage:*` kinds get purpose-built chrome instead of a
//! raw `[kage:...]` label: informational kinds (help, notify, retry,
//! theme, image, plugin, mcp, log) render as quiet muted lines, usage
//! as a styled panel, errors as a U+2717 line in the error color, shell output under its
//! `$ command` header, a warning behind a `!` in the warning color, and
//! a truncated reply as a warning line.
//! Unknown kinds - plugin blocks without a registered renderer - keep
//! the `[kind]` header, which is the useful debugging view for plugin
//! authors.

use chrono::{DateTime, Local, NaiveDate};
use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span};

use super::widget::{BlockWidget, RenderCtx};
use super::{Emphasis, Mark, custom_style, marked_rows, plain_lines, tool_call_style};
use crate::buffer::Block;
use crate::theme::current;

/// The chrome a custom block gets, derived from its kind.
enum Chrome {
    /// Muted lines behind a dot: pure informational text.
    Quiet,
    /// The message after a U+2717 glyph, in the error color.
    Error,
    /// The message after a `!`, in the warning color.
    Alert,
    /// A `$ command` header in the tool style above the output.
    Shell,
    /// An agent's report: a header with its end word and run time
    /// above the reply.
    Report,
    /// How long a turn took and what it changed.
    Turn,
    /// The plugin-debug view: `[kind]` header, custom accent body.
    Raw,
}

/// The kind of the line that closes a turn.
pub(crate) const TURN_KIND: &str = "kage:turn";

/// The text of the line that closes a turn: how long kage worked, when it
/// was done, then the files it changed with the added and removed lines.
pub(crate) fn turn_text(
    took_ms: u64,
    done: &str,
    files: usize,
    (added, removed): (usize, usize),
) -> String {
    let took = super::tool_view::format_seconds(took_ms);
    let text = format!("Worked for {took} \u{b7} done {done}");
    if files == 0 {
        return text;
    }
    let noun = if files == 1 { "file" } else { "files" };
    let lines = if added + removed == 0 {
        String::new()
    } else {
        format!(" +{added} -{removed}")
    };
    format!("{text} \u{b7} {files} {noun}{lines}")
}

/// The time of day of `at`, with its date when that is not today.
pub(crate) fn done_at(at: DateTime<Local>, today: NaiveDate) -> String {
    let format = if at.date_naive() == today {
        "%H:%M"
    } else {
        "%Y-%m-%d %H:%M"
    };
    at.format(format).to_string()
}

/// A turn's closing line, with its line counts in the diff colors.
fn turn_line(text: &str) -> Line<'static> {
    let theme = current();
    let spans = text.split_inclusive(' ').map(|word| {
        let style = match word.as_bytes()[0] {
            b'+' => Style::default().fg(theme.success_fg),
            b'-' => Style::default().fg(theme.tool_error_fg),
            _ => Style::default().fg(theme.muted_fg),
        };
        Span::styled(word.to_owned(), style)
    });
    Line::from(spans.collect::<Vec<_>>())
}

fn chrome_for(kind: &str) -> Chrome {
    match kind {
        "kage:help" | "kage:notify" | "kage:retry" | "kage:theme" | "kage:image"
        | "kage:plugin" | "kage:mcp" | "kage:log" | "kage:mail" | "kage:mode" => Chrome::Quiet,
        "kage:agent" => Chrome::Report,
        "kage:error" => Chrome::Error,
        "kage:warning" | "kage:truncated" => Chrome::Alert,
        "kage:shell" => Chrome::Shell,
        TURN_KIND => Chrome::Turn,
        _ => Chrome::Raw,
    }
}

/// Renders a [`Block::Custom`] using the default header+body layout.
/// Plugins that want a different look register their own
/// [`super::BlockFactory`] under the same `kind` via
/// [`super::BlockRenderer::set_custom`].
#[derive(Clone, Debug)]
pub struct CustomBlockWidget {
    kind: String,
    text: String,
    folded: bool,
}

impl CustomBlockWidget {
    /// Construct a widget from a [`Block::Custom`].
    #[must_use]
    pub fn from_block(block: &Block) -> Option<Self> {
        match block {
            Block::Custom { kind, text, folded } => Some(Self {
                kind: kind.clone(),
                text: text.clone(),
                folded: *folded,
            }),
            _ => None,
        }
    }

    /// The lines of the body, or only the first one when folded, so a
    /// folded notice stays findable.
    fn body(&self) -> &str {
        if self.folded {
            self.text.lines().next().unwrap_or_default()
        } else {
            &self.text
        }
    }

    fn lines_for(&self, width: u16, emphasis: Emphasis) -> Vec<Line<'static>> {
        let fg = |c| Style::default().fg(c);
        let theme = current();
        let line = |glyph, color| {
            (
                Some((glyph, fg(color))),
                plain_lines(self.body(), fg(color)),
            )
        };
        let (mark, out) = match chrome_for(&self.kind) {
            Chrome::Quiet => line("\u{2022}", theme.muted_fg),
            Chrome::Alert => line("!", theme.warning_fg),
            Chrome::Error => line("\u{2717}", theme.tool_error_fg),
            Chrome::Turn => (None, vec![turn_line(&self.text)]),
            Chrome::Report => report(&self.text, self.folded),
            Chrome::Shell => {
                let mut lines = self.text.lines();
                let header = lines.next().unwrap_or_default();
                let command = header.strip_prefix("$ ").unwrap_or(header).to_owned();
                let bold = fg(theme.tool_result_fg).add_modifier(Modifier::BOLD);
                let mut out = vec![Line::from(Span::styled(command, bold))];
                if !self.folded {
                    let body: Vec<&str> = lines.collect();
                    let body = match body.split_last() {
                        Some((&"(exit code 0)", rest)) => rest,
                        _ => &body[..],
                    };
                    out.extend(plain_lines(&body.join("\n"), fg(theme.assistant_fg)));
                }
                (Some(("$", fg(theme.warning_fg))), out)
            }
            Chrome::Raw => {
                let bold = custom_style().add_modifier(Modifier::BOLD);
                let mut out = vec![Line::from(Span::styled(format!("[{}]", self.kind), bold))];
                if !self.folded {
                    out.extend(plain_lines(&self.text, custom_style()));
                }
                let glyph = if self.folded { ">" } else { "v" };
                (Some((glyph, custom_style())), out)
            }
        };
        marked_rows(mark, out, width, emphasis)
    }
}

/// An agent report block: `Agent <name> finished`, its end word and run
/// time, then the reply, of which a folded block shows the first line
/// and how many more there are.
fn report(text: &str, folded: bool) -> (Option<Mark>, Vec<Line<'static>>) {
    use super::tool_view::{AgentEnd, agent_output, format_elapsed};
    let theme = current();
    let Some(report) = kage_core::agent_report::AgentReport::parse(text) else {
        return (None, plain_lines(text, custom_style()));
    };
    let (body, end) = agent_output(text);
    let mut header = format!("Agent {} finished", report.name);
    if let Some(end) = end {
        header.push_str(" \u{b7} ");
        header.push_str(end.word());
    }
    if let Some(ms) = report.stats.as_ref().and_then(|stats| stats.run_ms) {
        header.push_str(" \u{b7} ");
        header.push_str(&format_elapsed(ms));
    }
    let mut out = vec![Line::from(Span::styled(
        header,
        tool_call_style().add_modifier(Modifier::BOLD),
    ))];
    let reply = Style::default().fg(current().assistant_fg);
    let shown = if folded { 1 } else { body.len() };
    for line in body.iter().take(shown) {
        out.push(Line::from(Span::styled(line.text.clone(), reply)));
    }
    if body.len() > shown {
        let more = body.len() - shown;
        out.push(Line::from(Span::styled(
            format!(
                "... {more} more {}",
                if more == 1 { "line" } else { "lines" }
            ),
            Style::default().fg(current().muted_fg),
        )));
    }
    let mark = match end {
        Some(AgentEnd::Failed) => ("\u{2717}", Style::default().fg(theme.tool_error_rule)),
        Some(end) if end.interrupted() => ("\u{2298}", Style::default().fg(theme.muted_fg)),
        _ => (super::bubble::DONE, Style::default().fg(theme.success_fg)),
    };
    (Some(mark), out)
}

impl BlockWidget for CustomBlockWidget {
    fn lines(&self, width: u16, ctx: &RenderCtx<'_>) -> Vec<Line<'static>> {
        self.lines_for(width, ctx.emphasis)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::theme::Theme;
    use crate::view::testutil;

    fn painted(lines: &[Line<'_>]) -> String {
        lines
            .iter()
            .map(|l| {
                l.spans
                    .iter()
                    .map(|s| s.content.as_ref())
                    .collect::<String>()
            })
            .collect::<Vec<_>>()
            .join("\n")
    }

    fn custom_block() -> Block {
        // An unknown (plugin) kind: raw blocks keep the `[kind]`
        // header as the plugin-debug view.
        Block::Custom {
            kind: "myplugin:cards".into(),
            text: "log payload".into(),
            folded: false,
        }
    }

    #[test]
    fn from_block_rejects_non_custom_variants() {
        let user = Block::User { text: "hi".into() };
        assert!(CustomBlockWidget::from_block(&user).is_none());
    }

    #[test]
    fn lines_paint_kind_and_body() {
        let w = CustomBlockWidget::from_block(&custom_block()).unwrap();
        let theme = Theme::default();
        let text = painted(&w.lines(60, &testutil::ctx(&theme)));
        assert!(text.contains("myplugin:cards"), "got {text:?}");
        assert!(text.contains("log payload"), "got {text:?}");
    }

    #[test]
    fn informational_kinds_render_quiet_without_a_kind_label() {
        for kind in [
            "kage:help",
            "kage:notify",
            "kage:theme",
            "kage:image",
            "kage:plugin",
        ] {
            let block = Block::Custom {
                kind: kind.into(),
                text: "welcome to kage".into(),
                folded: false,
            };
            let w = CustomBlockWidget::from_block(&block).unwrap();
            let text = painted(&w.lines(60, &testutil::ctx(&Theme::default())));
            assert!(!text.contains(kind), "{kind} must not leak: {text:?}");
            assert!(text.contains("welcome to kage"), "{text:?}");
        }
    }

    fn rows(kind: &str, text: &str) -> Vec<String> {
        let block = Block::Custom {
            kind: kind.into(),
            text: text.into(),
            folded: false,
        };
        let w = CustomBlockWidget::from_block(&block).unwrap();
        testutil::rows(&w.lines(60, &testutil::ctx(&Theme::default())))
    }

    #[test]
    fn notices_carry_no_bracket_tags() {
        for kind in [
            "kage:error",
            "kage:shell",
            "kage:mcp",
            "kage:log",
            "kage:truncated",
            "kage:retry",
        ] {
            let text = rows(kind, "$ ls\nbody").join("\n");
            assert!(!text.contains('['), "{kind}: {text:?}");
            assert!(!text.contains(kind), "{kind}: {text:?}");
        }
    }

    #[test]
    fn errors_lead_with_a_cross() {
        assert_eq!(
            rows("kage:error", "model unavailable"),
            ["\u{2717} model unavailable"]
        );
    }

    #[test]
    fn shell_blocks_drop_a_zero_exit_code() {
        assert_eq!(
            rows("kage:shell", "$ ls\na.rs\n(exit code 0)"),
            ["$ ls", "a.rs"]
        );
        assert_eq!(
            rows("kage:shell", "$ false\n\n(exit code 1)"),
            ["$ false", "", "(exit code 1)"]
        );
    }

    #[test]
    fn folded_quiet_block_stays_visible() {
        let block = Block::Custom {
            kind: "kage:help".into(),
            text: "first line\nsecond line".into(),
            folded: true,
        };
        let w = CustomBlockWidget::from_block(&block).unwrap();
        let text = painted(&w.lines(60, &testutil::ctx(&Theme::default())));
        assert!(text.contains("first line"), "{text:?}");
        assert!(!text.contains("second line"), "{text:?}");
    }

    #[test]
    fn quiet_blocks_carry_a_dot_in_the_mark_column() {
        let block = Block::Custom {
            kind: "kage:help".into(),
            text: "welcome to kage".into(),
            folded: false,
        };
        let w = CustomBlockWidget::from_block(&block).unwrap();
        let lines = w.lines(60, &testutil::ctx(&Theme::default()));
        let text = lines[0]
            .spans
            .iter()
            .map(|s| s.content.as_ref())
            .collect::<String>();
        assert_eq!(text, "  \u{2022} welcome to kage");
    }
}
