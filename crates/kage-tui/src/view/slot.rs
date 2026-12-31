//! Slot painting: the header, the edges of the input box, the footer
//! and the start card, composed from their [`SlotSpec`]s.
//!
//! Built-in components render here from frame state and carry their own
//! spacing. Span items paint as they are. A spec's `sep` goes
//! between two adjacent items that both produced output, except after
//! `working`, which is a lead-in indicator followed by one space.

use super::*;
use kage_core::permissions::PermissionMode;

use kage_plugin::{SlotItem, SlotName, SlotSpec};

use super::modeline::spinner_frame;
use crate::usage::format_tokens;

/// Styles one slot paints with.
pub(super) struct Styles {
    /// Base under span items.
    pub base: Style,
    /// Built-in component text.
    pub text: Style,
    /// Emphasized built-in component text.
    pub strong: Style,
    /// Padding and the row background.
    pub pad: Style,
    /// The separator.
    pub sep: Style,
    /// The `hint` component.
    pub hint: Style,
}

impl Styles {
    fn uniform(style: Style) -> Self {
        Self {
            base: style,
            text: style,
            strong: style.add_modifier(Modifier::BOLD),
            pad: Style::default(),
            sep: style,
            hint: style,
        }
    }
}

/// Frame state the built-in components read.
pub(super) struct Sources<'a> {
    pub status: &'a StatusCtx<'a>,
    /// Session usage, only when it has anything to show.
    pub usage: Option<&'a SessionUsage>,
    pub mode: Mode,
    /// Whether the editor is modeless, which hides the `mode` pill.
    pub modeless: bool,
    /// Whether `!` shell mode is armed.
    pub shell: bool,
    /// Width of the frame, which the `breadcrumb` fits its task into.
    pub width: u16,
}

impl<'a> Sources<'a> {
    pub(super) fn new(
        status: &'a StatusCtx<'a>,
        usage: Option<&'a SessionUsage>,
        input: &InputState,
        width: u16,
    ) -> Self {
        let usage = usage.filter(|u| {
            !u.model.is_empty()
                || u.total_tokens() > 0
                || u.current_context > 0
                || u.working
                || u.total_cost > 0.0
                || !u.cost_status.is_recorded()
        });
        Self {
            status,
            usage,
            mode: input.mode(),
            modeless: input.is_modeless(),
            shell: input.shell_armed(),
            width,
        }
    }
}

/// Whether `slot`'s row paints anything this frame. Runs the same item
/// painters as the row itself, without a frame.
pub(super) fn row_has_content(slot: SlotName, src: &Sources<'_>) -> bool {
    spec_has_content(&src.status.slots.get(slot), src)
}

/// Whether the `activity` slot paints anything for `status`.
pub(super) fn activity_has_content(status: &StatusCtx<'_>) -> bool {
    let input = InputState::default();
    row_has_content(SlotName::Activity, &Sources::new(status, None, &input, 0))
}

/// Whether `spec`'s row items paint anything this frame.
fn spec_has_content(spec: &SlotSpec, src: &Sources<'_>) -> bool {
    let styles = Styles::uniform(Style::default());
    let mut piece = Vec::new();
    spec.left.iter().chain(&spec.right).any(|item| {
        piece.clear();
        push_item(item, src, &styles, &mut piece);
        piece.iter().any(|span| !span.content.is_empty())
    })
}

/// How many rows the footer paints: its spec's rows that paint
/// something, at least one (the blank strip also carries the open `:`
/// line), at most four so a wide spec cannot eat the conversation. A
/// spec without `rows` is the single row it always was.
pub(super) fn footer_height(src: &Sources<'_>) -> u16 {
    let spec = src.status.slots.get(SlotName::Footer);
    if spec.rows.is_empty() {
        return 1;
    }
    let rows = spec
        .rows
        .iter()
        .filter(|row| spec_has_content(row, src))
        .count();
    u16::try_from(rows.clamp(1, 4)).unwrap_or(1)
}

/// Paint the header slot into `area`.
pub(super) fn render_header(frame: &mut Frame, area: Rect, src: &Sources<'_>) {
    let theme = crate::theme::current();
    let text = Style::default().fg(theme.muted_fg).bg(theme.status_bg);
    let styles = Styles {
        base: Style::default().fg(theme.status_dim_fg).bg(theme.status_bg),
        text,
        strong: text.add_modifier(Modifier::BOLD),
        pad: Style::default().bg(theme.status_bg),
        sep: text,
        hint: text,
    };
    let spec = src.status.slots.get(SlotName::Header);
    paint_row(frame, area, &spec, src, &styles, None);
}

/// Paint the activity slot into `area`, for a screen without an input
/// box.
pub(super) fn render_activity(frame: &mut Frame, area: Rect, src: &Sources<'_>) {
    let spec = src.status.slots.get(SlotName::Activity);
    paint_row(frame, area, &spec, src, &activity_styles(), None);
}

fn activity_styles() -> Styles {
    let theme = crate::theme::current();
    let text = Style::default()
        .fg(theme.muted_fg)
        .patch(theme.group_style("KageWorking"));
    Styles {
        hint: Style::default().fg(theme.input_hint_fg),
        ..Styles::uniform(text)
    }
}

/// Paint the footer slot into `area`, its spec's rows top to bottom.
pub(super) fn render_footer(frame: &mut Frame, area: Rect, src: &Sources<'_>) {
    render_footer_below(frame, area, src, 0);
}

/// Paint the footer slot's rows below `skip` of them, so the open `:`
/// or `/` line can hold the top row and the status rows stay visible
/// under it. A spec without `rows` paints the one row it always did.
pub(super) fn render_footer_below(frame: &mut Frame, area: Rect, src: &Sources<'_>, skip: usize) {
    let theme = crate::theme::current();
    let text = Style::default().fg(theme.muted_fg);
    let styles = Styles {
        base: text,
        text,
        strong: text.add_modifier(Modifier::BOLD),
        pad: Style::default(),
        sep: text,
        hint: Style::default().fg(theme.input_hint_fg),
    };
    let spec = src.status.slots.get(SlotName::Footer);
    let mut badge = footer_badge(src.status);
    if spec.rows.is_empty() {
        if skip == 0 {
            paint_row(frame, area, &spec, src, &styles, badge);
        }
        return;
    }
    let room = usize::from(
        area.height
            .saturating_sub(u16::try_from(skip).unwrap_or(u16::MAX)),
    );
    let end = spec.rows.len().min(skip.saturating_add(room));
    for (i, row) in spec.rows.iter().enumerate().skip(skip).take(room) {
        paint_row(
            frame,
            Rect {
                y: area.y + u16::try_from(i).unwrap_or(u16::MAX),
                height: 1,
                ..area
            },
            row,
            src,
            &styles,
            if i + 1 == end { badge.take() } else { None },
        );
    }
}

fn footer_badge(status: &StatusCtx<'_>) -> Option<Span<'static>> {
    let count = status.unread_notifications;
    if count == 0 {
        return None;
    }
    let theme = crate::theme::current();
    let color = if status.unread_errors {
        theme.tool_error_fg
    } else {
        theme.warning_fg
    };
    let label = if count == 1 { "alert" } else { "alerts" };
    Some(Span::styled(
        format!("{count} {label}"),
        Style::default().fg(color),
    ))
}

/// Cells of an edge of the input box that hold no title: a corner and
/// one rule cell at each end, and a space around each title.
const EDGE_CHROME: usize = 8;
/// Fewest cells worth keeping of a title that yields to another one.
const EDGE_TITLE_MIN: usize = 16;

/// The titles of the input box's upper edge: the `input_pill` slot, then
/// the `activity` slot. `flash` takes the right side while it is up.
/// `rule` styles plain text and `strong` the emphasized parts.
pub(super) fn upper_edge(
    src: &Sources<'_>,
    flash: Option<Vec<Span<'static>>>,
    rule: Style,
    strong: Style,
) -> (Vec<Span<'static>>, Vec<Span<'static>>) {
    let styles = Styles {
        strong,
        ..Styles::uniform(rule)
    };
    let pill = src.status.slots.get(SlotName::InputPill);
    let activity = src.status.slots.get(SlotName::Activity);
    let doing = activity_styles();
    let join = |a: Vec<Span<'static>>, b: Vec<Span<'static>>| {
        let gap = (!a.is_empty() && !b.is_empty()).then(|| Span::raw("  "));
        a.into_iter().chain(gap).chain(b).collect::<Vec<_>>()
    };
    let left = join(
        trimmed(row_spans(&pill.left, &pill.sep, src, &styles)),
        trimmed(row_spans(&activity.left, &activity.sep, src, &doing)),
    );
    let right = flash.unwrap_or_else(|| {
        join(
            trimmed(row_spans(&pill.right, &pill.sep, src, &styles)),
            trimmed(row_spans(&activity.right, &activity.sep, src, &doing)),
        )
    });
    let room = usize::from(src.width).saturating_sub(super::frame::UPPER_CHROME);
    let right = clip_spans(right, room);
    (clip_title(left, room - spans_width(&right)), right)
}

/// The titles of the input box's lower edge, the `input_status` slot. A
/// tight edge drops items from the front of the right side. `hidden`,
/// the count of draft rows out of view, takes the right side, so the
/// permission mode stays on screen.
pub(super) fn lower_edge(
    src: &Sources<'_>,
    hidden: Option<Vec<Span<'static>>>,
) -> (Vec<Span<'static>>, Vec<Span<'static>>) {
    let styles = Styles::uniform(Style::default().fg(crate::theme::current().muted_fg));
    let spec = src.status.slots.get(SlotName::InputStatus);
    let room = usize::from(src.width).saturating_sub(EDGE_CHROME);
    let left = trimmed(row_spans(&spec.left, &spec.sep, src, &styles));
    let budget = room - spans_width(&left).min(room * 2 / 3);
    let right = match hidden {
        Some(label) => clip_spans(label, room),
        None => trimmed(fit_right(&spec.right, &spec.sep, src, &styles, budget)),
    };
    (clip_title(left, room - spans_width(&right)), right)
}

/// The share of the context window in use, from 0 to 1, when known.
pub(super) fn context_share(src: &Sources<'_>) -> Option<f64> {
    let usage = src.usage.filter(|u| u.context_window > 0)?;
    #[expect(clippy::cast_precision_loss, reason = "a rounded share")]
    let share = usage.current_context as f64 / usage.context_window as f64;
    Some(share.clamp(0.0, 1.0))
}

fn spans_width(spans: &[Span<'static>]) -> usize {
    spans.iter().map(Span::width).sum()
}

/// `spans` cut to `max` columns, or nothing when only a stub would stay.
fn clip_title(spans: Vec<Span<'static>>, max: usize) -> Vec<Span<'static>> {
    if spans_width(&spans) > max && max < EDGE_TITLE_MIN {
        return Vec::new();
    }
    clip_spans(spans, max)
}

/// `spans` without the space at either end, which the edge adds itself.
fn trimmed(mut spans: Vec<Span<'static>>) -> Vec<Span<'static>> {
    if let Some(first) = spans.first_mut() {
        first.content = first.content.trim_start().to_owned().into();
    }
    if let Some(last) = spans.last_mut() {
        last.content = last.content.trim_end().to_owned().into();
    }
    spans.retain(|span| !span.content.is_empty());
    spans
}

/// Columns before the start card's text, and after its hints.
const START_INDENT: usize = 3;
/// Width of the label column of the start card's labeled rows.
const START_LABEL_WIDTH: usize = 14;
/// Recent sessions the start card lists.
pub(crate) const START_SESSIONS: usize = 3;
/// Notices the start card keeps when it runs out of rows.
const START_NOTICES_KEPT: usize = 2;

/// Which start card lines go when the card does not fit, in drop
/// order. `Always` lines stay.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Keep {
    Tip,
    Sessions,
    ExtraNotices,
    Always,
}

/// Columns the text of the start card needs to stand beside the cat.
const START_TEXT_MIN: u16 = 56;
/// Free columns on either side of the cat.
const START_CAT_GAP: u16 = 3;

/// The rows of `area` for the text of the start card and for the cat,
/// both down to the input box. A wide window puts the cat beside the
/// text. A narrow one puts it below the text, in the rows the `text`
/// rows of the card leave. The cat sits on the box where it has the
/// room, looks over it where it has less, and stays away otherwise.
fn start_split(area: Rect, text: u16) -> (Rect, Option<Rect>) {
    use super::mark::{PEEKING, SITTING, WIDTH};
    let taken = WIDTH + START_CAT_GAP * 2;
    let beside = area.width >= START_TEXT_MIN + taken;
    let free = if beside {
        area.height
    } else {
        area.height.saturating_sub(text + 1)
    };
    let Some(rows) = [SITTING, PEEKING].into_iter().find(|rows| *rows <= free) else {
        return (area, None);
    };
    if area.width < taken {
        return (area, None);
    }
    let cat = Rect::new(
        area.right() - START_CAT_GAP - WIDTH,
        area.bottom() - rows,
        WIDTH,
        rows,
    );
    let text = if beside {
        Rect {
            width: area.width - taken,
            ..area
        }
    } else {
        Rect {
            height: area.height - rows,
            ..area
        }
    };
    (text, Some(cat))
}

/// Paint the start slot bottom-aligned in `area`, the rows between the
/// last notice block and the input, with the cat where the slot has its
/// `mark`. Span lines, such as the tip, wrap at the card width. Lines
/// drop when they do not fit: the tip first, then the sessions, then
/// notices past the first two.
pub(super) fn render_start(frame: &mut Frame, area: Rect, src: &Sources<'_>) {
    let spec = src.status.slots.get(SlotName::Start);
    if spec.lines.is_empty() || area.height == 0 || area.width == 0 {
        return;
    }
    let rows_at = |width: u16| start_lines(&spec, src, usize::from(width));
    let mut area = area;
    if spec.lines.contains(&SlotItem::Builtin("mark")) {
        let text = u16::try_from(rows_at(area.width).len()).unwrap_or(u16::MAX);
        let (rest, cat) = start_split(area, text);
        area = rest;
        if let Some(cat) = cat {
            let theme = crate::theme::current();
            let lines = super::mark::lines(&theme, cat, src.status.greeting);
            frame.render_widget(Paragraph::new(lines), cat);
        }
    }
    let height = usize::from(area.height);
    let mut lines = rows_at(area.width);
    let trim = |lines: &mut Vec<(Keep, Line<'static>)>| {
        while lines.last().is_some_and(|(_, line)| line.width() == 0) {
            lines.pop();
        }
    };
    trim(&mut lines);
    for drop in [Keep::Tip, Keep::Sessions, Keep::ExtraNotices] {
        if lines.len() <= height {
            break;
        }
        lines.retain(|(keep, _)| *keep != drop);
        trim(&mut lines);
    }
    lines.truncate(height);
    let rows = u16::try_from(lines.len()).unwrap_or(area.height);
    let rect = Rect::new(area.x, area.y + area.height - rows, area.width, rows);
    let lines: Vec<Line<'static>> = lines.into_iter().map(|(_, line)| line).collect();
    frame.render_widget(Paragraph::new(lines), rect);
}

fn start_lines(spec: &SlotSpec, src: &Sources<'_>, width: usize) -> Vec<(Keep, Line<'static>)> {
    let theme = crate::theme::current();
    let value = Style::default().fg(theme.assistant_fg);
    let styles = Styles {
        base: Style::default().fg(theme.muted_fg),
        text: value,
        strong: value.add_modifier(Modifier::BOLD),
        pad: Style::default(),
        sep: Style::default().fg(theme.muted_fg),
        hint: Style::default().fg(theme.input_hint_fg),
    };
    let indent = || Span::raw(" ".repeat(START_INDENT));
    let mut out = Vec::new();
    for item in &spec.lines {
        match item {
            SlotItem::Builtin("brand") => out.push((
                Keep::Always,
                Line::from(vec![
                    indent(),
                    Span::styled("kage", styles.strong),
                    Span::styled(format!(" {}", kage_core::build::version()), styles.base),
                ]),
            )),
            SlotItem::Builtin("mark") => {}
            SlotItem::Builtin(name @ ("model" | "cwd" | "permission" | "thinking")) => {
                let (label, text, hint) = labeled(name, src);
                out.push((
                    Keep::Always,
                    labeled_row(label, &text, hint.as_deref(), width, &styles),
                ));
            }
            SlotItem::Builtin("sessions") => push_sessions(src, width, &styles, &mut out),
            SlotItem::Builtin("notices") => push_notices(src, width, &styles, &mut out),
            SlotItem::Builtin(name) => {
                let mut spans = vec![indent()];
                push_builtin(name, src, &styles, &mut spans);
                if spans.len() > 1 {
                    out.push((Keep::Always, Line::from(spans)));
                }
            }
            SlotItem::Text(span) if span.text.is_empty() => {
                out.push((Keep::Always, Line::default()));
            }
            SlotItem::Text(_) => {
                let mut spans = Vec::new();
                push_item(item, src, &styles, &mut spans);
                let style = spans.first().map_or(styles.base, |span| span.style);
                let text: String = spans.iter().map(|span| span.content.as_ref()).collect();
                let body = width.saturating_sub(START_INDENT * 2);
                let body = u16::try_from(body).unwrap_or(u16::MAX);
                for (from, to) in wrap_input_rows(&text, body) {
                    let row = text[from..to].trim_end().to_owned();
                    out.push((
                        Keep::Tip,
                        Line::from(vec![indent(), Span::styled(row, style)]),
                    ));
                }
            }
        }
    }
    out
}

/// Label, value and change hint of a labeled start card row.
fn labeled(name: &str, src: &Sources<'_>) -> (&'static str, String, Option<String>) {
    let status = src.status;
    let keys = &status.start_keys;
    let change = |key: &Option<String>| key.as_ref().map(|k| format!("{k} to change"));
    match name {
        "model" => {
            let label = status
                .model
                .or_else(|| src.usage.map(|u| u.model.as_str()))
                .filter(|m| !m.is_empty());
            let text = match (label, status.model_id) {
                (Some(label), Some(id)) if label != id => format!("{label} ({id})"),
                (Some(label), _) => label.to_owned(),
                (None, id) => id.unwrap_or("none").to_owned(),
            };
            ("model", text, change(&keys.model))
        }
        "cwd" => (
            "directory",
            status.cwd.map(home_relative).unwrap_or_default(),
            None,
        ),
        "permission" => {
            let mode = src.usage.and_then(permission_label);
            let text = mode.map_or_else(String::new, |(label, _)| label.to_owned());
            (
                "permissions",
                text,
                Some("/permission to change".to_owned()),
            )
        }
        _ => {
            let usage = src.usage;
            let text = usage.map_or_else(|| "model default".to_owned(), thinking_text);
            let fixed = usage.is_some_and(|u| u.thinking_levels.is_empty());
            let hint = if fixed { None } else { change(&keys.thinking) };
            ("thinking", text, hint)
        }
    }
}

/// The thinking level the next run sends, marked `(auto)` when the
/// user did not choose it, or `model default` when the run sends none.
fn thinking_text(usage: &SessionUsage) -> String {
    match usage.thinking_level {
        Some(level) if usage.thinking_auto => format!("{} (auto)", level.label()),
        Some(level) => level.label().to_owned(),
        None => "model default".to_owned(),
    }
}

/// `path` with the home directory written as `~`.
fn home_relative(path: &str) -> String {
    let home = std::env::var("HOME").unwrap_or_default();
    match path.strip_prefix(home.as_str()) {
        Some(rest) if !home.is_empty() && (rest.is_empty() || rest.starts_with('/')) => {
            format!("~{rest}")
        }
        _ => path.to_owned(),
    }
}

/// One labeled start card row: the label column, the value, and the
/// hint against the right edge while it fits.
fn labeled_row(
    label: &str,
    value: &str,
    hint: Option<&str>,
    width: usize,
    styles: &Styles,
) -> Line<'static> {
    let lead = format!("{:START_INDENT$}{label:<START_LABEL_WIDTH$}", "");
    let room = width.saturating_sub(lead.width() + START_INDENT);
    let value = truncate_to_width(value, room, "...");
    let mut spans = vec![
        Span::styled(lead, styles.base),
        Span::styled(value.clone(), styles.text),
    ];
    if let Some(hint) = hint.filter(|h| value.width() + 2 + h.width() <= room) {
        let pad = room - value.width() - hint.width();
        spans.push(Span::raw(" ".repeat(pad)));
        spans.push(Span::styled(hint.to_owned(), styles.hint));
    }
    Line::from(spans)
}

/// The `sessions` rows: title and time per recent session, the resume
/// hint on the first row, then a blank line. Nothing without sessions.
fn push_sessions(
    src: &Sources<'_>,
    width: usize,
    styles: &Styles,
    out: &mut Vec<(Keep, Line<'static>)>,
) {
    let Some(start) = src.status.start.filter(|s| !s.sessions.is_empty()) else {
        return;
    };
    let sessions = &start.sessions[..start.sessions.len().min(START_SESSIONS)];
    let times: Vec<String> = sessions
        .iter()
        .map(|s| {
            [s.group.as_deref(), s.right.as_deref()]
                .into_iter()
                .flatten()
                .collect::<Vec<_>>()
                .join(" ")
        })
        .collect();
    let time_w = times.iter().map(|t| t.width()).max().unwrap_or(0);
    let title_w = sessions.iter().map(|s| s.label.width()).max().unwrap_or(0);
    let room = width.saturating_sub(START_INDENT * 2 + START_LABEL_WIDTH + time_w + 2);
    let hint = src
        .status
        .start_keys
        .sessions
        .as_ref()
        .map(|k| format!("{k} to resume"))
        .filter(|h| room >= title_w.min(24) + 2 + h.width());
    let title_room = room.saturating_sub(hint.as_ref().map_or(0, |h| h.width() + 2));
    let title_w = title_w.min(title_room);
    for (i, (session, time)) in sessions.iter().zip(&times).enumerate() {
        let label = if i == 0 { "recent" } else { "" };
        let lead = format!("{:START_INDENT$}{label:<START_LABEL_WIDTH$}", "");
        let title = pad_to_width(&truncate_to_width(&session.label, title_w, "..."), title_w);
        let mut spans = vec![
            Span::styled(lead, styles.base),
            Span::styled(title, styles.text),
            Span::styled(format!("  {}", pad_to_width(time, time_w)), styles.base),
        ];
        if let Some(hint) = hint.as_ref().filter(|_| i == 0) {
            let pad = title_room.saturating_sub(title_w) + 2;
            spans.push(Span::raw(" ".repeat(pad)));
            spans.push(Span::styled(hint.clone(), styles.hint));
        }
        out.push((Keep::Sessions, Line::from(spans)));
    }
    out.push((Keep::Sessions, Line::default()));
}

/// The `notices` rows, wrapped with a hanging indent: warnings and
/// errors behind a `!` in their style, info in the muted style, then a
/// blank line. Nothing without notices.
fn push_notices(
    src: &Sources<'_>,
    width: usize,
    styles: &Styles,
    out: &mut Vec<(Keep, Line<'static>)>,
) {
    use kage_core::protocol::NoticeLevel;
    let Some(start) = src.status.start.filter(|s| !s.notices.is_empty()) else {
        return;
    };
    let theme = crate::theme::current();
    let body = width.saturating_sub(START_INDENT * 2 + 2);
    let body = u16::try_from(body).unwrap_or(u16::MAX);
    for (i, (level, text)) in start.notices.iter().enumerate() {
        let (glyph, style) = match level {
            NoticeLevel::Warning => ("! ", Style::default().fg(theme.warning_fg)),
            NoticeLevel::Error => ("! ", Style::default().fg(theme.tool_error_fg)),
            NoticeLevel::Success => ("+ ", Style::default().fg(theme.success_fg)),
            NoticeLevel::Info => ("  ", styles.base),
        };
        let keep = if i < START_NOTICES_KEPT {
            Keep::Always
        } else {
            Keep::ExtraNotices
        };
        for (row, (from, to)) in wrap_input_rows(text, body).into_iter().enumerate() {
            let lead = if row == 0 { glyph } else { "  " };
            out.push((
                keep,
                Line::from(vec![
                    Span::raw(" ".repeat(START_INDENT)),
                    Span::styled(format!("{lead}{}", text[from..to].trim_end()), style),
                ]),
            ));
        }
    }
    out.push((Keep::Always, Line::default()));
}

fn paint_row(
    frame: &mut Frame,
    area: Rect,
    spec: &SlotSpec,
    src: &Sources<'_>,
    styles: &Styles,
    badge: Option<Span<'static>>,
) {
    if area.height == 0 || area.width == 0 {
        return;
    }
    let width = usize::from(area.width);
    let left = row_spans(&spec.left, &spec.sep, src, styles);
    let left_width: usize = left.iter().map(Span::width).sum();
    let right_budget = width.saturating_sub(left_width.min(width * 2 / 3) + 2);
    let right = fit_right(&spec.right, &spec.sep, src, styles, right_budget);
    let right_width: usize = right.iter().map(Span::width).sum();
    let left_budget = match right_width {
        0 => width,
        w => width.saturating_sub(w + 2),
    };
    let mut spans = match badge.filter(|badge| badge.width() <= left_budget) {
        Some(badge) => {
            let sep = if spec.sep.is_empty() {
                " \u{b7} "
            } else {
                &spec.sep
            };
            let mut spans = clip_spans(
                left,
                left_budget.saturating_sub(badge.width() + sep.width()),
            );
            if spans.iter().any(|span| span.width() > 0) {
                let at = spec
                    .left
                    .iter()
                    .position(|item| matches!(item, SlotItem::Builtin("permission")))
                    .map_or(spans.len(), |i| {
                        row_spans(&spec.left[..=i], &spec.sep, src, styles).len()
                    })
                    .min(spans.len());
                let separator = Span::styled(sep.to_owned(), styles.sep);
                let inserted = if at == 0 {
                    [badge, separator]
                } else {
                    [separator, badge]
                };
                spans.splice(at..at, inserted);
            } else {
                spans.push(badge);
            }
            spans
        }
        None => clip_spans(left, left_budget),
    };
    let used: usize = spans.iter().map(Span::width).sum::<usize>() + right_width;
    let pad = usize::from(area.width).saturating_sub(used);
    if pad > 0 {
        spans.push(Span::styled(" ".repeat(pad), styles.pad));
    }
    spans.extend(right);
    let paragraph = Paragraph::new(Line::from(spans))
        .alignment(Alignment::Left)
        .style(styles.pad);
    frame.render_widget(paragraph, area);
}

/// The right side of a row in `max` columns. The left side keeps up
/// to two thirds of the row, so items drop from the front of the
/// right side while it does not fit, and the last one is cut.
fn fit_right(
    items: &[SlotItem],
    sep: &str,
    src: &Sources<'_>,
    styles: &Styles,
    max: usize,
) -> Vec<Span<'static>> {
    for start in 0..items.len() {
        let spans = row_spans(&items[start..], sep, src, styles);
        if spans.iter().map(Span::width).sum::<usize>() <= max {
            return spans;
        }
        if start + 1 == items.len() {
            return clip_spans(spans, max);
        }
    }
    Vec::new()
}

/// Drop what does not fit in `max` columns, ending on `...` when
/// anything was cut.
fn clip_spans(spans: Vec<Span<'static>>, max: usize) -> Vec<Span<'static>> {
    if spans.iter().map(Span::width).sum::<usize>() <= max {
        return spans;
    }
    let mut out = Vec::new();
    let mut left = max;
    for span in spans {
        let width = span.width();
        if width + 3 <= left {
            left -= width;
            out.push(span);
            continue;
        }
        if left >= 3 {
            let kept = truncate_to_width(&span.content, left - 3, "");
            out.push(Span::styled(format!("{kept}..."), span.style));
        }
        break;
    }
    out
}

fn row_spans(
    items: &[SlotItem],
    sep: &str,
    src: &Sources<'_>,
    styles: &Styles,
) -> Vec<Span<'static>> {
    let mut out = Vec::new();
    let mut previous: Option<&SlotItem> = None;
    let mut piece = Vec::new();
    for item in items {
        piece.clear();
        push_item(item, src, styles, &mut piece);
        if piece.iter().all(|span| span.content.is_empty()) {
            continue;
        }
        match previous {
            Some(SlotItem::Builtin("working")) => {
                out.push(Span::styled(" ".to_owned(), styles.pad));
            }
            Some(_) if !sep.is_empty() => out.push(Span::styled(sep.to_owned(), styles.sep)),
            _ => {}
        }
        previous = Some(item);
        out.append(&mut piece);
    }
    out
}

fn push_item(item: &SlotItem, src: &Sources<'_>, styles: &Styles, out: &mut Vec<Span<'static>>) {
    match item {
        SlotItem::Builtin(name) => push_builtin(name, src, styles, out),
        SlotItem::Text(span) => {
            out.push(Span::styled(
                span.text.clone(),
                super::modeline::chrome_style(span, styles.base),
            ));
        }
    }
}

/// Paint the built-in component `name`. Pushing nothing means it has
/// no output this frame.
pub(super) fn push_builtin(
    name: &str,
    src: &Sources<'_>,
    styles: &Styles,
    out: &mut Vec<Span<'static>>,
) {
    let status = src.status;
    match name {
        "brand" => out.push(Span::styled(" kage".to_owned(), styles.text)),
        "breadcrumb" => {
            if let Some(crumb) = status.breadcrumb {
                push_breadcrumb(crumb, usize::from(src.width), styles, out);
            }
        }
        "title" if status.breadcrumb.is_none() => {
            if let Some(title) = status.title.filter(|t| !t.is_empty()) {
                out.push(Span::styled(format!(" {title}"), styles.text));
            }
        }
        "model" => {
            let model = status
                .model
                .or_else(|| src.usage.map(|u| u.model.as_str()))
                .filter(|m| !m.is_empty());
            if let Some(model) = model {
                out.push(Span::styled(model.to_owned(), styles.text));
            }
        }
        "widgets" => {
            let texts = status.plugin_status.iter().map(|(_, text)| text);
            for text in texts.filter(|t| !t.is_empty()) {
                out.push(Span::styled(format!("{text}  "), styles.text));
            }
        }
        "search" => {
            if let Some(count) = status.search_match_count {
                let theme = crate::theme::current();
                let style = styles
                    .pad
                    .fg(theme.match_color)
                    .add_modifier(Modifier::BOLD);
                out.push(Span::styled(
                    format!("{}  ", search_count_label(count)),
                    style,
                ));
            }
        }
        "session" => {
            if let Some(sid) = status.session_id.filter(|s| !s.is_empty()) {
                out.push(Span::styled(format!("#{sid} "), styles.text));
            }
        }
        "activity" => {
            if let Some(text) = status.activity.filter(|t| !t.is_empty()) {
                out.push(Span::styled(format!("  {text}"), styles.text));
            }
        }
        "working" | "context" | "tokens" | "thinking" | "permission" | "plan" | "swarm"
        | "tasks" => {
            if let Some(u) = src.usage {
                push_usage(name, u, styles, out);
            }
        }
        "mode" => {
            let label = if src.shell {
                "shell"
            } else if src.modeless {
                return;
            } else {
                match src.mode {
                    Mode::Normal => "NORMAL",
                    Mode::Insert => "INSERT",
                    Mode::Visual => "VISUAL",
                }
            };
            out.push(Span::styled(label.to_owned(), styles.strong));
        }
        "eyes" => {
            let theme = crate::theme::current();
            let (eyes, color) = if status.activity.is_some() {
                (super::modeline::eyes_working(), theme.input_glyph_fg)
            } else {
                (super::modeline::EYES_RESTING, theme.muted_fg)
            };
            out.push(Span::styled(eyes, Style::default().fg(color)));
        }
        "hint" => {
            if let Some(hint) = status.hint.filter(|h| !h.is_empty()) {
                out.push(Span::styled(format!("  {hint}"), styles.hint));
            }
        }
        "cwd" => out.extend(cwd_text(status).map(|text| Span::styled(text, styles.text))),
        "agents" => {
            out.extend(agents_text(status.agents).map(|text| Span::styled(text, styles.text)));
        }
        "version" => out.push(Span::styled(
            if kage_core::build::is_nightly(kage_core::build::version()) {
                kage_core::build::version().to_owned()
            } else {
                format!("v{}", kage_core::build::version())
            },
            styles.text,
        )),
        _ => {}
    }
}

/// The `cwd` component: the working directory with `~` for home, and
/// the git branch after it.
fn cwd_text(status: &StatusCtx<'_>) -> Option<String> {
    let cwd = home_relative(status.cwd.filter(|c| !c.is_empty())?);
    Some(match status.branch {
        Some(branch) => format!("{cwd} ({branch})"),
        None => cwd,
    })
}

/// The `agents` component: how many agents are live and how many of
/// them run in the background, or nothing while none is.
fn agents_text(agents: &[AgentRow]) -> Option<String> {
    let live = agents.len();
    let noun = if live == 1 { "agent" } else { "agents" };
    let background = agents.iter().filter(|a| a.background).count();
    match (live, background) {
        (0, _) => None,
        (_, 0) => Some(format!("{live} {noun}")),
        _ => Some(format!("{live} {noun} ({background} bg)")),
    }
}

/// Paint the `breadcrumb`: `kage > explore: <task>`, then the agent's
/// state, time, tokens and tool count. The task is cut so the row fits
/// in `width` columns.
fn push_breadcrumb(
    crumb: &Breadcrumb,
    width: usize,
    styles: &Styles,
    out: &mut Vec<Span<'static>>,
) {
    let dot = " \u{b7} ";
    let mut stats = vec![crumb.state.to_owned()];
    stats.extend(crumb.elapsed_ms.map(super::tool_view::format_seconds));
    if crumb.tokens > 0 {
        stats.push(format!("{} tok", format_tokens(crumb.tokens)));
    }
    let tools = usize::try_from(crumb.tool_calls).unwrap_or(usize::MAX);
    stats.push(format!(
        "{tools} {}",
        if tools == 1 { "tool" } else { "tools" }
    ));
    let stats = format!("  {}", stats.join(dot));
    let lead = format!(" kage > {}", crumb.trail.join(" > "));
    let room = width.saturating_sub(lead.width() + 2 + stats.width() + 1);
    out.push(Span::styled(lead, styles.strong));
    if !crumb.description.is_empty() && room > 3 {
        let task = truncate_to_width(&crumb.description, room, "...");
        out.push(Span::styled(format!(": {task}"), styles.text));
    }
    out.push(Span::styled(stats, styles.text));
}

/// `match 2/5`, `match -/5` off the matches, or `no match`.
pub(super) fn search_count_label((current, total): (usize, usize)) -> String {
    if total == 0 {
        "no match".to_owned()
    } else if current == 0 {
        format!("match -/{total}")
    } else {
        format!("match {current}/{total}")
    }
}

/// The cached share the footer shows: the part of every prompt token
/// sent so far that was read from the cache. The usage fields do not
/// overlap for any provider, so the prompt is their sum. `None` while
/// nothing was cached.
#[expect(
    clippy::cast_precision_loss,
    reason = "token counts exceed float precision harmlessly"
)]
fn cached_hit(u: &SessionUsage) -> Option<f64> {
    if u.cache_read_tokens + u.cache_write_tokens == 0 {
        return None;
    }
    let prompt = u.input_tokens + u.cache_read_tokens + u.cache_write_tokens;
    Some(u.cache_read_tokens as f64 / prompt as f64 * 100.0)
}

/// Paint a built-in component that reads the session usage.
fn push_usage(name: &str, u: &SessionUsage, styles: &Styles, out: &mut Vec<Span<'static>>) {
    match name {
        "working" if u.working => {
            out.push(Span::styled(spinner_frame().to_owned(), styles.strong));
        }
        "context" => {
            let about = if u.context_estimated { "~" } else { "" };
            if u.context_window > 0 {
                #[expect(clippy::cast_precision_loss, reason = "a rounded percentage")]
                let pct =
                    (u.current_context as f64 / u.context_window as f64 * 100.0).clamp(0.0, 999.9);
                out.push(Span::styled(
                    format!("{about}{pct:.0}% of {}", format_tokens(u.context_window)),
                    styles.text,
                ));
            } else if u.current_context > 0 {
                out.push(Span::styled(
                    format!("{about}{} ctx", format_tokens(u.current_context)),
                    styles.text,
                ));
            }
        }
        "tokens" => {
            let cached = u.cache_read_tokens + u.cache_write_tokens;
            let shown = u.total_tokens() > 0 || cached > 0;
            if shown {
                out.push(Span::styled(
                    crate::usage::tokens_label(u.input_tokens, u.output_tokens),
                    styles.text,
                ));
                if cached > 0 {
                    let hit = cached_hit(u).unwrap_or_default();
                    out.push(Span::styled(
                        format!(" cached {} ({hit:.2}%)", format_tokens(u.cache_read_tokens)),
                        styles.text,
                    ));
                }
            }
            if let Some(cost) = crate::usage::cost_label(u.total_cost, u.cost_status) {
                let lead = if shown { " " } else { "" };
                out.push(Span::styled(format!("{lead}{cost}"), styles.text));
            }
        }
        "thinking" if u.thinking_level.is_some_and(|l| !l.is_off()) => {
            out.push(Span::styled(
                format!("thinking {}", u.thinking_level.map_or("", |l| l.label())),
                styles.text,
            ));
        }
        "permission" => {
            if let Some((label, style)) = permission_label(u) {
                out.push(Span::styled(
                    format!(" {label}"),
                    style.add_modifier(Modifier::BOLD),
                ));
            }
        }
        "plan" | "swarm" => push_session_mode(name, u, out),
        "tasks" if u.shells > 0 => {
            out.push(Span::styled(
                format!(
                    "{} {}",
                    u.shells,
                    if u.shells == 1 { "shell" } else { "shells" }
                ),
                Style::default()
                    .fg(crate::theme::current().muted_fg)
                    .add_modifier(Modifier::BOLD),
            ));
        }
        _ => {}
    }
}

/// The name of the session's permission mode and how it is drawn, so that
/// Bypass stands out. An external agent's session shows the name the
/// agent gives its mode.
fn permission_label(u: &SessionUsage) -> Option<(&str, Style)> {
    let theme = crate::theme::current();
    let Some(mode) = u.permission_mode else {
        let current = u.mode_value.as_ref()?;
        let mode = u.modes.iter().find(|mode| mode.value == *current)?;
        return Some((&mode.name, Style::default().fg(theme.muted_fg)));
    };
    let style = match mode {
        PermissionMode::Ask => Style::default().fg(theme.muted_fg),
        PermissionMode::AcceptEdits => Style::default().fg(theme.success_fg),
        PermissionMode::Plan => theme.group_style("KagePlan"),
        PermissionMode::DontAsk => Style::default().fg(theme.warning_fg),
        PermissionMode::Bypass => Style::default().fg(theme.tool_error_fg),
    };
    Some((mode.label(), style))
}

/// The chip of a session mode that is on: `plan` in the plan group,
/// `swarm` in the success color.
fn push_session_mode(name: &str, u: &SessionUsage, out: &mut Vec<Span<'static>>) {
    let theme = crate::theme::current();
    let style = match name {
        "plan" if u.plan => theme.group_style("KagePlan"),
        "swarm" if u.swarm => Style::default().fg(theme.success_fg),
        _ => return,
    };
    out.push(Span::styled(
        name.to_owned(),
        style.add_modifier(Modifier::BOLD),
    ));
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_builtin_component_has_an_implementation() {
        let usage = SessionUsage {
            model: "m".into(),
            working: true,
            input_tokens: 10,
            context_window: 10,
            thinking_level: Some(kage_core::ThinkingLevel::High),
            permission_mode: Some(PermissionMode::Ask),
            swarm: true,
            plan: true,
            shells: 1,
            ..SessionUsage::default()
        };
        let labels = [("k".to_owned(), "w".to_owned())];
        let agents = [crate::view::AgentRow {
            session: kage_core::SessionId::new(),
            depth: 1,
            agent: "general".into(),
            description: String::new(),
            item: String::new(),
            state: crate::view::AgentRowState::Running,
            activity: String::new(),
            elapsed_ms: None,
            background: true,
        }];
        let status = StatusCtx {
            agents: &agents,
            model: Some("m"),
            session_id: Some("s"),
            title: Some("t"),
            search_match_count: Some((1, 2)),
            plugin_status: &labels,
            hint: Some("g"),
            activity: Some("Working"),
            cwd: Some("/w"),
            ..StatusCtx::default()
        };
        let crumb = Breadcrumb {
            trail: vec!["explore".to_owned()],
            state: "running",
            ..Breadcrumb::default()
        };
        let focused = StatusCtx {
            breadcrumb: Some(&crumb),
            ..StatusCtx::default()
        };
        let src = Sources::new(&status, Some(&usage), &InputState::new(), 80);
        let agent_src = Sources::new(&focused, Some(&usage), &InputState::new(), 80);
        let styles = Styles::uniform(Style::default());
        let row_components = kage_plugin::slots::BUILTIN_COMPONENTS
            .iter()
            .filter(|name| !matches!(**name, "mark" | "sessions" | "notices"));
        for name in row_components {
            let mut out = Vec::new();
            let src = if *name == "breadcrumb" {
                &agent_src
            } else {
                &src
            };
            push_builtin(name, src, &styles, &mut out);
            assert!(!out.is_empty(), "{name} painted nothing");
        }
    }

    fn painted(name: &str, usage: &SessionUsage, input: &InputState) -> String {
        let status = StatusCtx::default();
        let src = Sources::new(&status, Some(usage), input, 80);
        let mut out = Vec::new();
        push_builtin(name, &src, &Styles::uniform(Style::default()), &mut out);
        out.iter().map(|span| span.content.as_ref()).collect()
    }

    #[test]
    fn the_plan_chip_shows_only_in_plan_mode() {
        let input = InputState::new();
        let off = SessionUsage {
            model: "m".into(),
            ..SessionUsage::default()
        };
        assert_eq!(painted("plan", &off, &input), "");
        let planning = SessionUsage { plan: true, ..off };
        assert_eq!(painted("plan", &planning, &input), "plan");
    }

    #[test]
    fn footer_cost_labels_mark_estimates_and_partial_costs_and_hide_none() {
        use kage_core::CostStatus;
        let input = InputState::new();
        for (total_cost, cost_status, expected) in [
            (1.25, CostStatus::Recorded, "$1.25"),
            (1.25, CostStatus::Estimated, "~$1.25"),
            (1.25, CostStatus::Incomplete, "$1.25 (partial)"),
            (0.0, CostStatus::Incomplete, ""),
            (0.0, CostStatus::Estimated, ""),
            (0.0, CostStatus::Recorded, ""),
        ] {
            let usage = SessionUsage {
                total_cost,
                cost_status,
                ..SessionUsage::default()
            };
            assert_eq!(painted("tokens", &usage, &input), expected);
        }
    }

    #[test]
    fn footer_components_read_as_plain_words() {
        let usage = SessionUsage {
            model: "fake:m".into(),
            input_tokens: 12_000,
            output_tokens: 2_000,
            current_context: 24_000,
            context_window: 200_000,
            total_cost: 0.02,
            thinking_level: Some(kage_core::ThinkingLevel::High),
            permission_mode: Some(PermissionMode::Ask),
            ..SessionUsage::default()
        };
        let input = InputState::new();
        assert_eq!(painted("context", &usage, &input), "12% of 200k");
        let estimated = SessionUsage {
            context_estimated: true,
            ..usage.clone()
        };
        assert_eq!(painted("context", &estimated, &input), "~12% of 200k");
        assert_eq!(painted("tokens", &usage, &input), "in 12k out 2k $0.02");
        assert_eq!(painted("thinking", &usage, &input), "thinking high");
        assert_eq!(painted("permission", &usage, &input), " Ask First");
        assert_eq!(painted("model", &usage, &input), "fake:m");
        let quiet = SessionUsage {
            model: "fake:m".into(),
            thinking_level: Some(kage_core::ThinkingLevel::Off),
            ..SessionUsage::default()
        };
        assert_eq!(painted("thinking", &quiet, &input), "");
        assert_eq!(painted("tokens", &quiet, &input), "");
        assert_eq!(painted("permission", &quiet, &input), "");
    }

    #[test]
    fn tokens_break_out_cache_hits_and_context_shows_the_window() {
        let usage = SessionUsage {
            model: "fake:m".into(),
            input_tokens: 10_000,
            output_tokens: 2_000,
            cache_read_tokens: 80_000,
            cache_write_tokens: 8_000,
            current_context: 24_000,
            context_window: 1_000_000,
            ..SessionUsage::default()
        };
        let input = InputState::new();
        assert_eq!(
            painted("tokens", &usage, &input),
            "in 10k out 2k cached 80k (81.63%)"
        );
        assert_eq!(painted("context", &usage, &input), "2% of 1M");
    }

    #[test]
    fn cached_share_stays_under_the_prompt_without_cache_writes() {
        // Anthropic-compatible endpoints often report cache reads but
        // never writes. The share must still be of the whole prompt,
        // not of the uncached input alone, which read past 100%.
        let usage = SessionUsage {
            model: "fake:m".into(),
            input_tokens: 20_000,
            output_tokens: 2_000,
            cache_read_tokens: 180_000,
            cache_write_tokens: 0,
            ..SessionUsage::default()
        };
        let input = InputState::new();
        assert_eq!(
            painted("tokens", &usage, &input),
            "in 20k out 2k cached 180k (90.00%)"
        );
    }

    #[test]
    fn the_start_card_marks_automatic_thinking() {
        use kage_core::ThinkingLevel::{High, Low, Off};
        let input = InputState::new();
        let row = |usage: &SessionUsage| {
            let status = StatusCtx::default();
            let src = Sources::new(&status, Some(usage), &input, 80);
            let (_, text, _) = labeled("thinking", &src);
            text
        };
        let auto = SessionUsage {
            model: "fake:m".into(),
            thinking_level: Some(High),
            thinking_auto: true,
            thinking_levels: vec![Low, High],
            ..SessionUsage::default()
        };
        assert_eq!(row(&auto), "high (auto)");
        assert_eq!(painted("thinking", &auto, &input), "thinking high");
        let chosen = SessionUsage {
            model: "fake:m".into(),
            thinking_level: Some(Off),
            thinking_levels: vec![Off, High],
            ..SessionUsage::default()
        };
        assert_eq!(row(&chosen), "off");
        let plain = SessionUsage {
            model: "fake:m".into(),
            thinking_auto: true,
            ..SessionUsage::default()
        };
        assert_eq!(row(&plain), "model default");
    }

    #[test]
    fn the_breadcrumb_replaces_the_title_and_cuts_its_task_to_fit() {
        let crumb = Breadcrumb {
            trail: vec!["explore".to_owned()],
            description: "map exports under src/components".to_owned(),
            state: "running",
            elapsed_ms: Some(41_000),
            tokens: 22_000,
            tool_calls: 14,
        };
        let status = StatusCtx {
            title: Some("fix the router"),
            breadcrumb: Some(&crumb),
            ..StatusCtx::default()
        };
        let paint = |name: &str, width: u16| {
            let src = Sources::new(&status, None, &InputState::new(), width);
            let mut out = Vec::new();
            push_builtin(name, &src, &Styles::uniform(Style::default()), &mut out);
            out.iter()
                .map(|span| span.content.as_ref())
                .collect::<String>()
        };
        assert_eq!(paint("title", 100), "");
        assert_eq!(
            paint("breadcrumb", 100),
            " kage > explore: map exports under src/components  \
             running \u{b7} 41s \u{b7} 22k tok \u{b7} 14 tools"
        );
        let narrow = paint("breadcrumb", 70);
        assert_eq!(
            narrow,
            " kage > explore: map exports u...  \
             running \u{b7} 41s \u{b7} 22k tok \u{b7} 14 tools"
        );
        assert!(narrow.width() < 70);
    }

    #[test]
    fn mode_is_empty_in_modeless_and_a_word_in_vim() {
        let usage = SessionUsage::default();
        let mut input = InputState::new();
        assert_eq!(painted("mode", &usage, &input), "INSERT");
        input.handle_key(ratatui::crossterm::event::KeyEvent::from(
            ratatui::crossterm::event::KeyCode::Esc,
        ));
        assert_eq!(painted("mode", &usage, &input), "NORMAL");
        input.set_modeless(true);
        assert_eq!(painted("mode", &usage, &input), "");
    }
}
