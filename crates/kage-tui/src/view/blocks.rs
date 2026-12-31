//! Tool row and block line builders and styles.

use super::*;

use serde_json::Value;

use super::diff::{DiffLook, SPLIT_WIDTH, edit_rows};
use super::modeline::spinner_frame;
use super::tool_view::{
    AgentEnd, BodyLine, LineKind, ShellExit, ToolBody, ToolLabel, ToolPhase, agent_output,
    arg_rows, describe, edit_label, format_elapsed, format_seconds, plan_document, shell_output,
};
use super::widget::CardSize;
use kage_core::diff::{EditDiff, group_digits};
use kage_core::event::{denial_message, split_edited};

/// Output lines a folded row shows for shell, errors and unknown tools.
const FOLDED_BODY_LINES: usize = 5;
/// Diff lines a folded edit row shows.
const FOLDED_DIFF_LINES: usize = 10;
/// Reply lines a folded finished agent row shows, so a finished card
/// stays as tall as the live one.
const FOLDED_AGENT_LINES: usize = 1;
/// Max body lines shown for an unfolded tool row. Bounds the
/// worst-case line construction cost without affecting typical
/// outputs.
const UNFOLDED_MAX_LINES: usize = 500;
/// Byte cap that complements [`UNFOLDED_MAX_LINES`].
const UNFOLDED_MAX_BYTES: usize = 256 * 1024;

/// One tool call as the row renderer sees it.
#[derive(Clone, Copy)]
pub(crate) struct ToolRow<'a> {
    /// Tool name as the model invoked it.
    pub(crate) name: &'a str,
    /// Parsed input.
    pub(crate) input: &'a Value,
    /// Where the call is in its lifecycle.
    pub(crate) phase: ToolPhase,
    /// Whether the body is collapsed.
    pub(crate) folded: bool,
    /// Elapsed time while running, or the recorded duration once
    /// finished.
    pub(crate) elapsed_ms: Option<u64>,
    /// The result text once finished, otherwise the latest progress.
    pub(crate) output: &'a str,
    /// An edit's change as whole lines of its file, when known.
    pub(crate) diff: Option<&'a EditDiff>,
    /// The page of the diff an unfolded row shows.
    pub(crate) diff_page: usize,
    /// How much of the body a folded row shows.
    pub(crate) cards: CardSize,
}

/// Render one tool call as a verb-first row behind the mark of its state:
///
/// ```text
/// * Ran cargo build -p kage-cli                              4.9s
///   ... 9 earlier lines
///      Finished `dev` profile target(s) in 4.8s
/// ```
///
/// The header carries the verb, the target, any stats
/// and a right-aligned duration, exit code or state word. Folded rows
/// show a short body by kind: nothing for read-only tools, the output
/// tail for shell, the diff for edits, and the first lines for errors
/// and other tools. A running call shows its latest progress line.
/// Unfolded rows show the full body up to
/// [`UNFOLDED_MAX_LINES`]. A call the user changed before it ran shows
/// what ran, and what it was below that.
pub(crate) fn tool_row_lines(
    row: &ToolRow<'_>,
    width: u16,
    emphasis: Emphasis,
) -> Vec<Line<'static>> {
    let Some((before, after, output)) = split_edited(row.output) else {
        return row_lines(row, None, width, emphasis);
    };
    let row = ToolRow {
        input: &after,
        output,
        ..*row
    };
    let was = describe(row.name, &before).full_target;
    row_lines(&row, Some(&was), width, emphasis)
}

/// [`tool_row_lines`], with what the call `was` before the user changed it.
fn row_lines(
    row: &ToolRow<'_>,
    was: Option<&str>,
    width: u16,
    emphasis: Emphasis,
) -> Vec<Line<'static>> {
    let theme = crate::theme::current();
    let parsed;
    let diff = match row.diff {
        Some(diff) => Some(diff),
        None if row.name == "edit" => {
            parsed = EditDiff::from_input(row.input);
            Some(&parsed)
        }
        None => None,
    };
    let label = diff.map_or_else(
        || describe(row.name, row.input),
        |diff| edit_label(row.input, diff),
    );
    let max = text_width(width);
    let (output, exit, end) = match row.name {
        "shell" => {
            let (output, exit) = shell_output(row.output);
            (output, exit, None)
        }
        "agent" => {
            let (output, end) = agent_output(row.output);
            (output, None, end)
        }
        _ => (text_lines(row.output), None, None),
    };
    // A stopped agent reads like an interrupted call, not a failure.
    let look = if end.is_some_and(AgentEnd::interrupted) {
        ToolPhase::Interrupted
    } else {
        row.phase
    };
    let verb = label.verb_for(row.phase, exit.is_some());
    let right = right_text(row, exit, end);
    let right_style = if look == ToolPhase::Failed {
        tool_error_style()
    } else {
        Style::default().fg(theme.muted_fg)
    };
    let right = (right.as_str(), right_style);
    let stats = label.stats_for(row.phase);
    let mut content = if row.folded {
        vec![header_row(verb, &label.target, stats, right, max)]
    } else {
        wrapped_header(verb, &label.full_target, stats, right, max)
    };
    if let Some(was) = was {
        let muted = Style::default().fg(theme.muted_fg);
        let was = was.split_whitespace().collect::<Vec<_>>().join(" ");
        let line = Line::styled(format!("You changed it from: {was}"), muted);
        if row.folded {
            content.push(clip_line(line, max));
        } else {
            content.extend(
                split_line_hanging(line, max, 0, 0)
                    .into_iter()
                    .map(Line::from),
            );
        }
    }
    let plan = label.body == ToolBody::Plan;
    let mut body = if plan {
        plan_body(row.input)
    } else if row.folded && row.name == "agent" {
        folded_agent_body(row.phase, end, output)
    } else if let Some(diff) = diff.filter(|_| match row.phase {
        ToolPhase::Done => true,
        ToolPhase::Failed => false,
        _ => !row.folded,
    }) {
        diff_rows(row, diff, width)
    } else if row.folded {
        folded_body(row, &label, output)
    } else {
        unfolded_body(row, &label, output)
    };
    // The plan is read in full, so it wraps instead of being cut.
    if row.folded && !plan {
        match row.cards {
            CardSize::Full => {}
            CardSize::TwoRows if label.body == ToolBody::Tail => {
                body.drain(..body.len().saturating_sub(1));
            }
            CardSize::TwoRows => body.truncate(1),
            CardSize::OneRow => body.clear(),
        }
        content.extend(body.into_iter().map(|line| clip_line(line, max)));
    } else {
        content.extend(body);
    }
    marked_rows(Some(phase_mark(look, &theme)), content, width, emphasis)
}

/// Render a run of finished read-only calls as one `Explored` row,
/// listing the targets below it with consecutive calls of one verb
/// joined on a line.
pub(crate) fn tool_group_lines(
    calls: &[&Block],
    width: u16,
    emphasis: Emphasis,
    cards: CardSize,
) -> Vec<Line<'static>> {
    let theme = crate::theme::current();
    let max = text_width(width);
    let labels: Vec<ToolLabel> = calls
        .iter()
        .filter_map(|b| match b {
            Block::ToolCall { name, input, .. } => Some(describe(name, input)),
            _ => None,
        })
        .collect();
    let names = calls.iter().filter_map(|block| match block {
        Block::ToolCall { name, .. } => Some(name.as_str()),
        _ => None,
    });
    let mut content = vec![header_row(
        "Explored",
        &kage_client::explore::summary(names),
        "",
        ("", Style::default()),
        max,
    )];
    let mut lines: Vec<(&str, Vec<&str>)> = Vec::new();
    for label in &labels {
        match lines.last_mut() {
            Some((verb, targets)) if *verb == label.verb_done => targets.push(&label.target),
            _ => lines.push((label.verb_done, vec![&label.target])),
        }
    }
    let style = tool_result_style();
    for (verb, targets) in lines {
        let line = Line::from(Span::styled(
            format!("{verb} {}", targets.join(", ")),
            style,
        ));
        content.push(clip_line(line, max));
    }
    match cards {
        CardSize::Full => {}
        CardSize::TwoRows => content.truncate(2),
        CardSize::OneRow => content.truncate(1),
    }
    let mark = phase_mark(ToolPhase::Done, &theme);
    marked_rows(Some(mark), content, width, emphasis)
}

/// The mark of a tool row in the state `phase`.
fn phase_mark(phase: ToolPhase, theme: &crate::theme::Theme) -> Mark {
    let fg = |c| Style::default().fg(c);
    match phase {
        ToolPhase::Streaming | ToolPhase::Queued | ToolPhase::Approved => {
            ("\u{25cb}", fg(theme.tool_pending_rule))
        }
        ToolPhase::Running => (spinner_frame(), fg(theme.tool_pending_rule)),
        ToolPhase::Waiting => ("?", theme.group_style("KageApproval")),
        ToolPhase::Done => (DONE, fg(theme.success_fg)),
        ToolPhase::Failed => ("\u{2717}", fg(theme.tool_error_rule)),
        ToolPhase::Denied | ToolPhase::Interrupted => ("\u{2298}", fg(theme.muted_fg)),
    }
}

/// The right-aligned part of a tool header: the duration, a failed
/// command's exit status, or the state word. A finished agent shows
/// how it ended before its duration. Agents count whole seconds, like
/// the other views of an agent, and a queued agent's card says so in
/// its body.
fn right_text(row: &ToolRow<'_>, exit: Option<ShellExit>, end: Option<AgentEnd>) -> String {
    if row.name == kage_core::protocol::EXIT_PLAN_TOOL {
        return match row.phase {
            ToolPhase::Waiting => "awaiting review",
            ToolPhase::Approved | ToolPhase::Running | ToolPhase::Done => "approved",
            ToolPhase::Denied | ToolPhase::Failed => "not approved",
            ToolPhase::Streaming | ToolPhase::Queued | ToolPhase::Interrupted => "",
        }
        .to_owned();
    }
    let agent = row.name == "agent";
    let format = if agent {
        format_seconds
    } else {
        format_elapsed
    };
    let elapsed = row.elapsed_ms.map(format);
    if let Some(end) = end
        && matches!(row.phase, ToolPhase::Done | ToolPhase::Failed)
    {
        return [Some(end.word().to_owned()), elapsed]
            .into_iter()
            .flatten()
            .collect::<Vec<_>>()
            .join(" \u{b7} ");
    }
    match row.phase {
        ToolPhase::Streaming => String::new(),
        ToolPhase::Queued if agent => String::new(),
        ToolPhase::Queued => "queued".to_owned(),
        ToolPhase::Waiting => "waiting".to_owned(),
        ToolPhase::Approved => "approved".to_owned(),
        ToolPhase::Denied => "denied".to_owned(),
        ToolPhase::Interrupted => "interrupted".to_owned(),
        ToolPhase::Running | ToolPhase::Done => elapsed.unwrap_or_default(),
        ToolPhase::Failed => {
            let status = match exit {
                Some(ShellExit::Code(code)) => Some(format!("exit {code}")),
                Some(ShellExit::Signal) => Some("signal".to_owned()),
                None => None,
            };
            [status, elapsed]
                .into_iter()
                .flatten()
                .collect::<Vec<_>>()
                .join(" \u{b7} ")
        }
    }
}

/// One header row: `verb target stats`, then `right` pushed to
/// the right edge of `max` cells. The target is cut to fit, and the
/// stats are dropped when too little room is left for the target.
fn header_row(
    verb: &str,
    target: &str,
    stats: &str,
    (right, right_style): (&str, Style),
    max: usize,
) -> Line<'static> {
    let theme = crate::theme::current();
    let text = Style::default().fg(theme.tool_result_fg);
    let dim = Style::default().fg(theme.muted_fg);
    let reserve = if right.is_empty() {
        0
    } else {
        right.width() + 2
    };
    let avail = max.saturating_sub(verb.width() + reserve);
    let stats_w = if stats.is_empty() {
        0
    } else {
        stats.width() + 1
    };
    let (target_room, stats) = if avail >= target.width() + 1 + stats_w || avail >= stats_w + 12 {
        (avail - stats_w, stats)
    } else {
        (avail, "")
    };
    let mut spans = vec![Span::styled(
        verb.to_owned(),
        text.add_modifier(Modifier::BOLD),
    )];
    if !target.is_empty() && target_room > 1 {
        let cut = truncate_to_width(target, target_room - 1, "...");
        spans.push(Span::styled(format!(" {cut}"), text));
    }
    if !stats.is_empty() {
        spans.push(Span::styled(format!(" {stats}"), dim));
    }
    if !right.is_empty() {
        let used: usize = spans.iter().map(|s| s.content.width()).sum();
        let gap = max.saturating_sub(used + right.width()).max(2);
        spans.push(Span::raw(" ".repeat(gap)));
        spans.push(Span::styled(right.to_owned(), right_style));
    }
    Line::from(spans)
}

/// An unfolded row's header: [`header_row`] when everything fits on
/// one row, else the whole target wrapped onto rows that hang under
/// its first cell, with the stats after its last word.
fn wrapped_header(
    verb: &str,
    target: &str,
    stats: &str,
    (right, right_style): (&str, Style),
    max: usize,
) -> Vec<Line<'static>> {
    let reserve = if right.is_empty() {
        0
    } else {
        right.width() + 2
    };
    let room = max.saturating_sub(reserve);
    let hang = verb.width() + 1;
    let stats_w = if stats.is_empty() {
        0
    } else {
        stats.width() + 1
    };
    if !target.contains('\n') && hang + target.width() + stats_w <= room {
        return vec![header_row(verb, target, stats, (right, right_style), max)];
    }
    let theme = crate::theme::current();
    let text = Style::default().fg(theme.tool_result_fg);
    let mut lines: Vec<Line<'static>> = target
        .lines()
        .map(|l| Line::from(Span::styled(l.to_owned(), text)))
        .collect();
    if let Some(last) = lines.last_mut().filter(|_| !stats.is_empty()) {
        let dim = Style::default().fg(theme.muted_fg);
        last.spans.push(Span::styled(format!(" {stats}"), dim));
    }
    let mut lines = lines.into_iter();
    let mut first = vec![Span::styled(
        format!("{verb} "),
        text.add_modifier(Modifier::BOLD),
    )];
    first.extend(lines.next().map(|l| l.spans).unwrap_or_default());
    let mut rows = split_line_hanging(Line::from(first), room, 0, hang);
    let pad = Span::styled(
        " ".repeat(hang),
        Style::default().add_modifier(DECORATION_MARKER),
    );
    for line in lines {
        for row in split_line_hanging(line, room.saturating_sub(hang), 0, 0) {
            rows.push(std::iter::once(pad.clone()).chain(row).collect());
        }
    }
    if let Some(first) = rows.first_mut().filter(|_| !right.is_empty()) {
        let used: usize = first.iter().map(|s| s.content.width()).sum();
        let gap = max.saturating_sub(used + right.width()).max(2);
        first.push(Span::raw(" ".repeat(gap)));
        first.push(Span::styled(right.to_owned(), right_style));
    }
    rows.into_iter().map(Line::from).collect()
}

/// The body of a folded row. A running call shows its latest progress
/// line whatever its kind.
fn folded_body(row: &ToolRow<'_>, label: &ToolLabel, output: Vec<BodyLine>) -> Vec<Line<'static>> {
    match (row.phase, label.body) {
        (ToolPhase::Denied, _) => denial_message(row.output)
            .map(|said| Line::styled(format!("You said: {said}"), tool_result_style()))
            .into_iter()
            .collect(),
        (_, ToolBody::Tail) => tail(output, FOLDED_BODY_LINES),
        (ToolPhase::Running, _) => output
            .into_iter()
            .rfind(|l| !l.text.trim().is_empty())
            .map(|l| body_line(l, tool_result_style()))
            .into_iter()
            .collect(),
        (ToolPhase::Failed, _) => head(output, FOLDED_BODY_LINES, tool_error_style()),
        (ToolPhase::Done, ToolBody::Head) => head(output, FOLDED_BODY_LINES, tool_result_style()),
        _ => Vec::new(),
    }
}

/// The body of an `exit_plan` row: its plan as Markdown, shown folded
/// or not, and while the model still writes it.
fn plan_body(input: &Value) -> Vec<Line<'static>> {
    let style = Style::default().fg(crate::theme::current().assistant_fg);
    crate::markdown::render_streaming(plan_document(input), style)
}

/// The body of a folded `agent` row: the live card the App writes as
/// progress while the agent works, else the head of its reply. An
/// interrupted card keeps only its stat line, since the activity above
/// it is stale.
fn folded_agent_body(
    phase: ToolPhase,
    end: Option<AgentEnd>,
    output: Vec<BodyLine>,
) -> Vec<Line<'static>> {
    match (phase, end) {
        (ToolPhase::Streaming | ToolPhase::Denied, _) => Vec::new(),
        (ToolPhase::Queued | ToolPhase::Waiting | ToolPhase::Approved | ToolPhase::Running, _) => {
            head(output, FOLDED_BODY_LINES, tool_result_style())
        }
        (ToolPhase::Interrupted, _) => head(
            output.into_iter().skip(1).collect(),
            FOLDED_BODY_LINES,
            tool_result_style(),
        ),
        (ToolPhase::Failed, Some(AgentEnd::Failed) | None) => {
            head(output, FOLDED_AGENT_LINES, tool_error_style())
        }
        (ToolPhase::Done | ToolPhase::Failed, _) => {
            head(output, FOLDED_AGENT_LINES, tool_result_style())
        }
    }
}

/// The body of an unfolded row: the diff for edits, or the arguments
/// for tools without a tailored summary or without output yet, then
/// the output.
fn unfolded_body(
    row: &ToolRow<'_>,
    label: &ToolLabel,
    output: Vec<BodyLine>,
) -> Vec<Line<'static>> {
    let mut out = Vec::new();
    if label.verb_done == "Called" || output.is_empty() {
        let key = Style::default().fg(crate::theme::current().muted_fg);
        out.extend(arg_rows(row.input).into_iter().map(|(k, v)| {
            Line::from(vec![
                Span::styled(format!("{k}  "), key),
                Span::styled(v, tool_result_style()),
            ])
        }));
    }
    let output = capped(output);
    match (row.phase, label.body) {
        (_, ToolBody::Tail) => out.extend(tail(output, UNFOLDED_MAX_LINES)),
        (ToolPhase::Failed, _) => out.extend(head(output, UNFOLDED_MAX_LINES, tool_error_style())),
        (phase, _) => match read_extension(row).filter(|_| phase == ToolPhase::Done) {
            Some(ext) => out.extend(highlighted_head(output, ext)),
            None => out.extend(head(output, UNFOLDED_MAX_LINES, tool_result_style())),
        },
    }
    out
}

/// The change of an edit: its first lines when folded, else the page the
/// row is on, with the way to the lines around it.
fn diff_rows(row: &ToolRow<'_>, diff: &EditDiff, width: u16) -> Vec<Line<'static>> {
    let theme = crate::theme::current();
    let look = DiffLook {
        theme: &theme,
        width: text_width(width),
        split: width >= SPLIT_WIDTH,
        wrap: !row.folded,
        extension: extension_of(row),
    };
    let total = diff.len();
    let shown = if row.folded && row.cards != CardSize::Full {
        let change = diff.first_change();
        change..total.min(change + 1)
    } else if row.folded {
        0..total.min(FOLDED_DIFF_LINES)
    } else {
        diff.page(row.diff_page)
    };
    let mut out: Vec<Line<'static>> = diff.note.iter().cloned().map(elision).collect();
    if shown.start > 0 && !row.folded {
        let earlier = group_digits(shown.start);
        out.push(elision(format!("... {earlier} earlier lines, alt+pgup")));
    }
    let more = total - shown.end;
    out.extend(edit_rows(diff, shown, &look));
    if more > 0 {
        let key = if row.folded { "" } else { ", alt+pgdn" };
        out.push(elision(format!("{}{key}", more_lines(more))));
    }
    out
}

/// The file extension of a successful `read`, whose output is syntax
/// highlighted when unfolded.
fn read_extension<'a>(row: &ToolRow<'a>) -> Option<&'a str> {
    matches!(row.name, "read" | "view")
        .then(|| extension_of(row))
        .flatten()
}

/// The file extension of the path a call names.
fn extension_of<'a>(row: &ToolRow<'a>) -> Option<&'a str> {
    let path = row.input.get("path").and_then(Value::as_str)?;
    std::path::Path::new(path)
        .extension()
        .and_then(|e| e.to_str())
}

/// The first [`UNFOLDED_MAX_LINES`] lines of a read, syntax
/// highlighted in full so the cached render is independent of the
/// scroll position.
fn highlighted_head(mut output: Vec<BodyLine>, ext: &str) -> Vec<Line<'static>> {
    let more = output.len().saturating_sub(UNFOLDED_MAX_LINES);
    output.truncate(UNFOLDED_MAX_LINES);
    let code = output
        .iter()
        .map(|l| l.text.as_str())
        .collect::<Vec<_>>()
        .join("\n");
    let mut out: Vec<Line<'static>> = if output.is_empty() {
        Vec::new()
    } else {
        std::sync::Arc::unwrap_or_clone(crate::syntax::highlight_extension(
            &code,
            ext,
            tool_result_style(),
        ))
    };
    if more > 0 {
        out.push(elision(more_lines(more)));
    }
    out
}

/// `text` split into plain body lines.
fn text_lines(text: &str) -> Vec<BodyLine> {
    text.lines()
        .map(|l| BodyLine {
            kind: LineKind::Text,
            text: l.to_owned(),
        })
        .collect()
}

/// The longest prefix of `lines` within [`UNFOLDED_MAX_BYTES`].
fn capped(mut lines: Vec<BodyLine>) -> Vec<BodyLine> {
    let mut bytes = 0usize;
    if let Some(end) = lines.iter().position(|l| {
        bytes += l.text.len() + 1;
        bytes > UNFOLDED_MAX_BYTES
    }) {
        lines.truncate(end);
    }
    lines
}

/// The first `n` lines, with a marker for the rest.
fn head(lines: Vec<BodyLine>, n: usize, text: Style) -> Vec<Line<'static>> {
    let more = lines.len().saturating_sub(n);
    let mut out: Vec<Line<'static>> = lines
        .into_iter()
        .take(n)
        .map(|l| body_line(l, text))
        .collect();
    if more > 0 {
        out.push(elision(more_lines(more)));
    }
    out
}

/// The last `n` lines, after a marker for the earlier ones.
fn tail(lines: Vec<BodyLine>, n: usize) -> Vec<Line<'static>> {
    let skip = lines.len().saturating_sub(n);
    let mut out = Vec::with_capacity(n + 1);
    if skip > 0 {
        out.push(elision(if skip == 1 {
            "... 1 earlier line".to_owned()
        } else {
            format!("... {skip} earlier lines")
        }));
    }
    let text = tool_result_style();
    out.extend(lines.into_iter().skip(skip).map(|l| body_line(l, text)));
    out
}

fn body_line(line: BodyLine, text: Style) -> Line<'static> {
    let group = |name| crate::theme::current().group_style(name);
    let span = match line.kind {
        LineKind::Text => Span::styled(line.text, text),
        LineKind::Marker => Span::styled(line.text, group("KageMuted")),
    };
    Line::from(span)
}

fn elision(text: String) -> Line<'static> {
    Line::from(Span::styled(
        text,
        Style::default().fg(crate::theme::current().muted_fg),
    ))
}

/// `line` cut to `room` cells, so a folded row stays one screen row per
/// line.
fn clip_line(line: Line<'static>, mut room: usize) -> Line<'static> {
    let mut spans = Vec::with_capacity(line.spans.len());
    for span in line.spans {
        if room == 0 {
            break;
        }
        let w = span.content.width();
        if w <= room {
            room -= w;
            spans.push(span);
        } else {
            let cut = truncate_to_width(&span.content, room, "...");
            spans.push(Span::styled(cut, span.style));
            room = 0;
        }
    }
    Line::from(spans)
}

pub(crate) fn assistant_style() -> Style {
    Style::default().fg(crate::theme::current().assistant_fg)
}

pub(crate) fn thinking_style() -> Style {
    Style::default()
        .fg(crate::theme::current().thinking_fg)
        .add_modifier(Modifier::DIM | Modifier::ITALIC)
}

pub(crate) fn tool_call_style() -> Style {
    Style::default().fg(crate::theme::current().tool_rule)
}

pub(crate) fn tool_result_style() -> Style {
    Style::default().fg(crate::theme::current().tool_result_fg)
}

pub(crate) fn tool_error_style() -> Style {
    Style::default()
        .fg(crate::theme::current().tool_error_fg)
        .add_modifier(Modifier::BOLD)
}

pub(crate) fn custom_style() -> Style {
    Style::default().fg(crate::theme::current().custom_fg)
}

fn more_lines(more: usize) -> String {
    if more == 1 {
        "... 1 more line".to_owned()
    } else {
        format!("... {} more lines", group_digits(more))
    }
}
