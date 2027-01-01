//! The transcript minimap: a miniature of the conversation beside the
//! transcript's scrollbar, with the moments worth finding marked on it and
//! the part on screen framed.
//!
//! A press or a drag on it centers the transcript on that point, so a press
//! on a mark brings its row to the middle of the view. It shows only while
//! the transcript overflows its view and the gutter beside the centered
//! column has room for it, so it never covers a row.

use std::collections::{HashMap, HashSet};
use std::rc::Rc;

use kage_client::TranscriptItem;
use kage_client::wire::{NoticeTone, ToolCallStatus};
use kage_core::user_text::Injected;
use smudge::core::input::{ButtonEvent, Handled};
use smudge::core::style::Edges;
use smudge::core::widget::Widget;
use smudge::prelude::*;
use smudge::widgets::{ListScroll, Painter, canvas};

use super::StoreCell;
use super::kage_palette::{
    KAGE_ACCENT, KAGE_DANGER, KAGE_DONE, KAGE_FILL_HOVER, KAGE_INFO, KAGE_MUTED, KAGE_OK,
};
use super::transcript::EntryKey;
use crate::store::Store;

/// The minimap's width.
const MAP_W: f32 = 72.0;
/// The minimap's distance from the view's right edge: the scrollbar's
/// eight pixel strip and a clear gap, so the two never read as one.
const MAP_RIGHT: f32 = 24.0;
/// The most a content pixel shrinks to. A short transcript draws small at
/// the top instead of stretching down the whole view as a scrollbar does.
const MAX_SCALE: f32 = 0.12;
/// Where the miniature's rows start, right of the marks' ticks.
const INK_X: f32 = 7.0;
/// The minimap's distance from the top and the bottom of the view.
const MAP_Y: f32 = 12.0;
/// The room the minimap leaves between itself and the centered column.
const MAP_CLEARANCE: f32 = 12.0;
/// The height of a mark's pointer target, which holds its thinner bar.
const MARK_HIT: f32 = 8.0;
/// The least height of the frame around the part on screen.
const FRAME_MIN: f32 = 10.0;

/// The kind of moment a minimap mark stands for.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Mark {
    /// A prompt the user sent.
    Turn,
    /// A file the agent edited or wrote.
    Edit,
    /// A failed call, a rejected ask or an error notice.
    Fail,
    /// An approved permission ask.
    Approval,
    /// A swarm run.
    Swarm,
    /// A subagent run.
    Agent,
    /// A plan the agent proposed.
    Plan,
}

/// The mark for `item`, or `None` for an item the minimap leaves unmarked.
#[must_use]
pub fn mark(item: &TranscriptItem) -> Option<Mark> {
    match item {
        TranscriptItem::User { .. } => Some(Mark::Turn),
        TranscriptItem::Injected(Injected::Report(_)) => Some(Mark::Agent),
        TranscriptItem::ToolCall(call) if call.status == ToolCallStatus::Failed => Some(Mark::Fail),
        TranscriptItem::ToolCall(call) => match call.title.as_str() {
            "swarm" => Some(Mark::Swarm),
            "agent" => Some(Mark::Agent),
            "edit" | "write" => Some(Mark::Edit),
            _ => None,
        },
        TranscriptItem::Decision { allowed, .. } => {
            Some(if *allowed { Mark::Approval } else { Mark::Fail })
        }
        TranscriptItem::Plan { .. } => Some(Mark::Plan),
        TranscriptItem::Notice {
            tone: NoticeTone::Error,
            ..
        } => Some(Mark::Fail),
        _ => None,
    }
}

/// What the tooltip of the mark for `item` says.
#[must_use]
pub fn mark_text(item: &TranscriptItem) -> String {
    let short = |text: &str| -> String {
        let line = text.lines().next().unwrap_or_default().trim();
        if line.chars().count() > 60 {
            format!("{}\u{2026}", line.chars().take(59).collect::<String>())
        } else {
            line.to_owned()
        }
    };
    match item {
        TranscriptItem::User { content, .. } => {
            format!("You: {}", short(&super::transcript::prompt_line(content)))
        }
        TranscriptItem::Injected(Injected::Report(report)) => format!("Agent {}", report.name),
        TranscriptItem::ToolCall(call) if call.status == ToolCallStatus::Failed => {
            format!("Failed: {}", short(&call.title))
        }
        TranscriptItem::ToolCall(call) => match call.title.as_str() {
            "swarm" => "Swarm".to_owned(),
            "agent" => "Subagent".to_owned(),
            _ => {
                let path = call
                    .input
                    .as_ref()
                    .and_then(|input| input.get("path"))
                    .and_then(serde_json::Value::as_str)
                    .unwrap_or_default();
                format!("Edited {}", path.rsplit('/').next().unwrap_or(path))
            }
        },
        TranscriptItem::Decision {
            subject, allowed, ..
        } => {
            let verb = if *allowed { "Approved" } else { "Rejected" };
            format!("{verb}: {}", short(subject))
        }
        TranscriptItem::Notice { text, .. } => short(text),
        _ => "Plan".to_owned(),
    }
}

/// The transcript list's rows in order: the key the list knows each one
/// by, and the index in the session of the item it shows, if any.
pub(super) type Entries = Rc<[(EntryKey, Option<usize>)]>;

/// Where the transcript's entries land in its virtual list and how its
/// view frames them. A row the list never mounted counts at the list's
/// estimate until it shows, and a measured height stays after the row
/// unmounts, so the miniature covers the whole transcript.
#[derive(Clone)]
pub(super) struct Geometry {
    heights: RwSignal<HashMap<EntryKey, f32>>,
    estimate: f32,
    view: RwSignal<Rect>,
    strip: RwSignal<Rect>,
    pub(super) scroll: ListScroll,
}

impl Geometry {
    /// An empty record for a list that estimates an unmeasured row at
    /// `estimate` and scrolls through `scroll`.
    pub(super) fn new(estimate: f32, scroll: ListScroll) -> Self {
        Self {
            heights: RwSignal::new(HashMap::new()),
            estimate,
            view: RwSignal::new(Rect::default()),
            strip: RwSignal::new(Rect::default()),
            scroll,
        }
    }

    /// Forgets the heights of rows `entries` no longer has, once they are
    /// the most of those held.
    pub(super) fn prune(&self, entries: &[(EntryKey, Option<usize>)]) {
        if self.heights.read(HashMap::len) > entries.len() * 2 + 64 {
            let shown: HashSet<EntryKey> = entries.iter().map(|(key, _)| *key).collect();
            self.heights
                .update(|heights| heights.retain(|key, _| shown.contains(key)));
        }
    }

    /// Records the height of the row the list knows by `key` whenever it
    /// lays out.
    pub(super) fn track_row(&self, key: EntryKey, row: Element<Panel>) -> Element<Panel> {
        let heights = self.heights.clone();
        row.on_layout(move |rect| {
            let height = rect.height();
            if heights.read(|heights| heights.get(&key) != Some(&height)) {
                heights.update(|heights| _ = heights.insert(key, height));
            }
        })
    }

    /// Where the row that shows item `index` starts in the list's content,
    /// and whether that row was measured. An item folded into a run is
    /// where the run is.
    pub(super) fn row_of(
        &self,
        entries: &[(EntryKey, Option<usize>)],
        index: usize,
    ) -> Option<(f32, bool)> {
        let at = entries
            .iter()
            .rposition(|(_, shown)| shown.is_some_and(|shown| shown <= index))?;
        let (_, top, _) = *self.spans(&entries[..=at]).last()?;
        let measured = self
            .heights
            .with(|heights| heights.contains_key(&entries[at].0));
        Some((top, measured))
    }

    /// The first item that shows at `offset` of the list's content or below
    /// it, and how much of its row is above.
    pub(super) fn item_at(
        &self,
        entries: &[(EntryKey, Option<usize>)],
        offset: f32,
    ) -> Option<(usize, f32)> {
        self.spans(entries)
            .into_iter()
            .find(|(index, _, end)| index.is_some() && *end > offset)
            .and_then(|(index, top, _)| Some((index?, (offset - top).max(0.0))))
    }

    /// Records the list view's own box.
    pub(super) fn track_view<W: Widget>(&self, view: Element<W>) -> Element<W> {
        let signal = self.view.clone();
        view.on_layout(move |rect| signal.set(rect))
    }

    /// Where each row of `entries` starts and ends in the list's content.
    fn spans(&self, entries: &[(EntryKey, Option<usize>)]) -> Vec<(Option<usize>, f32, f32)> {
        self.heights.with(|heights| {
            let mut top = 0.0;
            entries
                .iter()
                .map(|(key, index)| {
                    let height = heights.get(key).copied().unwrap_or(self.estimate);
                    top += height;
                    (*index, top - height, top)
                })
                .collect()
        })
    }

    /// The content's height and the view's, or `None` while the content
    /// fits the view, which leaves nothing to navigate.
    fn extents(&self) -> Option<(f32, f32)> {
        let content = self.scroll.extent();
        let view = self.scroll.viewport();
        (content > view + 1.0 && view > 0.0).then_some((content, view))
    }

    /// Whether the gutter beside the centered column holds the minimap.
    fn fits(&self) -> bool {
        let gutter = (self.view.get().width() - super::bridge::CONTENT_W) / 2.0;
        gutter >= MAP_W + MAP_RIGHT + MAP_CLEARANCE
    }

    /// The minimap's scale from content pixels to its own.
    fn scale(&self) -> f32 {
        let content = self.scroll.extent();
        if content > 0.0 {
            (self.strip.get().height() / content).min(MAX_SCALE)
        } else {
            0.0
        }
    }

    /// Centers the view on the content point `y`, or follows the end when
    /// that lands past it.
    fn center_on(&self, y: f32, following: &RwSignal<bool>) {
        let Some((content, view)) = self.extents() else {
            return;
        };
        let end = (content - view).max(0.0);
        let target = (y - view / 2.0).clamp(0.0, end);
        if target >= end - 1.0 {
            following.set(true);
        } else {
            following.set(false);
            self.scroll.seek(target);
        }
    }
}

/// The minimap over the transcript's right gutter, drawing `entries` and
/// moving the list through `geometry`. `following` is the list's follow
/// signal, and `tick` bumps when the store changes, so the marks and the
/// preference follow it. Hovering a mark names it beside the map.
pub(super) fn minimap(
    geometry: &Geometry,
    entries: Memo<EntriesRef>,
    store: &Rc<StoreCell>,
    tick: RwSignal<u64>,
    following: RwSignal<bool>,
) -> Element<Panel> {
    let shows = {
        let geometry = geometry.clone();
        let store = Rc::clone(store);
        let tick = tick.clone();
        move || {
            tick.get();
            store.borrow().prefs().rail && geometry.fits() && geometry.extents().is_some()
        }
    };
    let spans = {
        let geometry = geometry.clone();
        Memo::new(move || {
            let rows = entries.with(|entries| geometry.spans(&entries.0));
            let items = rows
                .into_iter()
                .filter_map(|(index, top, end)| Some((index?, top, end)));
            Spans(items.collect())
        })
    };
    let seek = {
        let geometry = geometry.clone();
        move |event: ButtonEvent| {
            let scale = geometry.scale();
            if scale > 0.0 {
                geometry.center_on(event.position.y / scale, &following);
            }
        }
    };
    let press = seek.clone();
    let marks = {
        let (geometry, spans, store) = (geometry.clone(), spans.clone(), Rc::clone(store));
        Memo::new(move || {
            tick.get();
            Marks(marks(&store.borrow(), &spans.get(), geometry.scale()))
        })
    };
    let pointer = RwSignal::new(None::<f32>);
    let (moved, left) = (pointer.clone(), pointer.clone());
    let strip_rect = geometry.strip.clone();
    let hovered = RwSignal::new(false);
    let hover = hovered.clone();
    panel()
        .absolute()
        .inset(Edges {
            top: px(MAP_Y),
            right: px(MAP_RIGHT),
            bottom: px(MAP_Y),
            left: Length::Auto,
        })
        .width(px(MAP_W))
        .hidden(move || !shows())
        .cursor(Cursor::Pointer)
        .accessible_label("Transcript minimap")
        .on_layout(move |rect| strip_rect.set(rect))
        .on_hover(move |on| {
            hover.set(on);
            if !on {
                left.set(None);
            }
        })
        .on_pointer_move(move |at| moved.set(Some(at.y)))
        .on_button_down(move |event| {
            press(event);
            Handled::Yes
        })
        .on_button_move(seek)
        .child(miniature(geometry, &spans, &marks, store, hovered))
        .child(mark_tip(marks, pointer, store))
}

/// The transcript list's entries, compared by identity, so a memo that
/// holds them changes once per rebuild without comparing every entry.
#[derive(Clone)]
pub(super) struct EntriesRef(pub Entries);

impl PartialEq for EntriesRef {
    fn eq(&self, other: &Self) -> bool {
        Rc::ptr_eq(&self.0, &other.0)
    }
}

/// Where each drawn item starts and ends in the list's content.
#[derive(Clone, PartialEq)]
struct Spans(Rc<[(usize, f32, f32)]>);

/// The canvas that draws the rows in miniature, shades the part on screen,
/// more strongly while `hovered`, and ticks `marks` along the left edge.
fn miniature(
    geometry: &Geometry,
    spans: &Memo<Spans>,
    marks: &Memo<Marks>,
    store: &Rc<StoreCell>,
    hovered: RwSignal<bool>,
) -> AnyElement {
    let geometry = geometry.clone();
    let store = Rc::clone(store);
    let (spans, marks) = (spans.clone(), marks.clone());
    canvas(move |painter| {
        let theme = painter.theme().clone();
        let width = painter.size().width;
        let Some((_, view)) = geometry.extents() else {
            return;
        };
        let scale = geometry.scale();
        let rows: Vec<(usize, f32, f32, bool)> = {
            let data = store.borrow();
            let session = data.active_session();
            spans.with(|spans| {
                spans
                    .0
                    .iter()
                    .map(|&(index, y0, y1)| {
                        let user = session.is_some_and(|session| {
                            matches!(session.items.get(index), Some(TranscriptItem::User { .. }))
                        });
                        (index, y0, y1, user)
                    })
                    .collect()
            })
        };
        let muted = theme.color(KAGE_MUTED);
        let (mut bubbles, mut lines) = (0.0_f32, 0.0_f32);
        for (index, y0, y1, user) in rows {
            let (y, h) = (y0 * scale, (y1 - y0) * scale);
            if user && y >= bubbles {
                let end = draw_bubble(painter, muted, y, h);
                bubbles = end + 2.0 * LINE_STEP;
                lines = lines.max(end + 1.0);
            } else if !user {
                lines = draw_lines(painter, muted, index, y.max(lines), y + h).max(lines);
            }
        }
        let content = geometry.scroll.extent() * scale;
        let frame_h = (view * scale).max(FRAME_MIN).min(content);
        let frame_y = (geometry.scroll.offset() * scale).clamp(0.0, content - frame_h);
        let shade = if hovered.get() { 0.9 } else { 0.45 };
        painter.fill_rect(
            Rect::new(0.0, frame_y, width, frame_y + frame_h),
            Corners::all(3.0),
            faded(theme.color(KAGE_FILL_HOVER), shade),
        );
        marks.with(|marks| {
            for &(y, _, kind) in &marks.0 {
                let (height, color, radius) = mark_shape(kind);
                let top = y - height / 2.0;
                painter.fill_rect(
                    Rect::new(0.0, top, 3.0, top + height),
                    Corners::all(radius),
                    theme.color(color),
                );
            }
        });
    })
    .width(pct(100.0))
    .height(pct(100.0))
    .into_any()
}

/// Draws a user turn `y` down and `h` tall as a small bubble on the
/// right, where the user's bubbles sit. Returns where the bubble ends.
fn draw_bubble(painter: &mut Painter, color: Color, y: f32, h: f32) -> f32 {
    let width = painter.size().width;
    let h = (h * 0.5).clamp(2.0, 8.0);
    painter.fill_rect(
        Rect::new(width * 0.55, y, width - 2.0, y + h),
        Corners::all(1.5),
        faded(color, 0.6),
    );
    y + h
}

/// The distance from one drawn line to the next.
const LINE_STEP: f32 = 3.0;

/// Draws an agent row from `y` down to `end` as lines of text, of lengths
/// that vary from line to line the way prose does. `index` seeds the
/// lengths, so a row keeps its look. Returns where the next line has room,
/// so the many rows of a long session thin out and never run together.
fn draw_lines(painter: &mut Painter, color: Color, index: usize, y: f32, end: f32) -> f32 {
    let span = painter.size().width - INK_X - 2.0;
    let color = faded(color, 0.35);
    if end <= y {
        return y;
    }
    let lines = ((end - y - 1.0) / LINE_STEP).floor().max(1.0) as usize;
    for line in 0..lines {
        let step = (index * 31 + line * 17) % 7;
        let length = span * (0.4 + step as f32 * 0.09);
        let at = y + line as f32 * LINE_STEP;
        painter.fill_rect(
            Rect::new(INK_X, at, INK_X + length, at + 1.5),
            Corners::all(0.75),
            color,
        );
    }
    y + lines as f32 * LINE_STEP
}

/// Where each mark sits on the minimap, from the top down, with the index of
/// its item.
#[derive(Clone, PartialEq)]
struct Marks(Vec<(f32, usize, Mark)>);

/// The marks of the session on screen at `scale`. Prompts too close to tell
/// apart share the mark of the first one.
fn marks(store: &Store, spans: &Spans, scale: f32) -> Vec<(f32, usize, Mark)> {
    let Some(session) = store.active_session() else {
        return Vec::new();
    };
    let mut turns = f32::MIN;
    let place = |&(index, top, _): &(usize, f32, f32)| {
        let kind = mark(session.items.get(index)?)?;
        let y = top * scale;
        if kind == Mark::Turn {
            if y < turns {
                return None;
            }
            turns = y + MARK_HIT;
        }
        Some((y, index, kind))
    };
    spans.0.iter().filter_map(place).collect()
}

/// The name of the mark under the pointer at `pointer`, left of the map.
fn mark_tip(
    marks: Memo<Marks>,
    pointer: RwSignal<Option<f32>>,
    store: &Rc<StoreCell>,
) -> impl IntoElement {
    let store = Rc::clone(store);
    let under = move || {
        let at = pointer.get()?;
        let (y, index, _) = marks.with(|marks| {
            let away = |mark: &(f32, usize, Mark)| (mark.0 - at).abs();
            let near = marks.0.iter().filter(|mark| away(mark) <= MARK_HIT / 2.0);
            near.copied().min_by(|a, b| away(a).total_cmp(&away(b)))
        })?;
        let store = store.borrow();
        let item = store.active_session()?.items.get(index)?;
        Some((y.to_bits(), mark_text(item)))
    };
    for_each(
        move || under().into_iter().collect(),
        Clone::clone,
        |(y, text): (u32, String)| {
            super::transcript::action_tip(&text)
                .absolute()
                .inset(Edges {
                    top: px(f32::from_bits(y) - TIP_RISE),
                    right: px(MAP_W + 6.0),
                    bottom: Length::Auto,
                    left: Length::Auto,
                })
                .max_width(px(TIP_W))
        },
    )
}

/// How far the name of a mark starts over the mark.
const TIP_RISE: f32 = 12.0;
/// The widest the name of a mark gets.
const TIP_W: f32 = 360.0;

/// A mark's tick on the minimap's left edge: its height, color and
/// corner radius.
fn mark_shape(kind: Mark) -> (f32, ColorToken, f32) {
    match kind {
        Mark::Turn => (4.0, KAGE_MUTED, 1.5),
        Mark::Edit => (5.0, KAGE_OK, 1.5),
        Mark::Fail => (6.0, KAGE_DANGER, 1.5),
        Mark::Approval => (4.0, KAGE_OK, 1.5),
        Mark::Swarm => (6.0, KAGE_DONE, 1.5),
        Mark::Agent => (5.0, KAGE_INFO, 1.5),
        Mark::Plan => (6.0, KAGE_ACCENT, 1.5),
    }
}

/// `color` at `alpha` of its own opacity.
fn faded(color: Color, alpha: f32) -> Color {
    Color::rgba(
        color.r,
        color.g,
        color.b,
        (f32::from(color.a) * alpha) as u8,
    )
}

#[cfg(test)]
mod tests {
    use kage_client::wire::{ContentBlock, NoticeTone, TextContent, ToolCallStatus, ToolKind};
    use kage_client::{ToolCallItem, TranscriptItem};
    use serde_json::json;

    use super::{Mark, mark, mark_text};

    fn call(title: &str, status: ToolCallStatus) -> TranscriptItem {
        TranscriptItem::ToolCall(ToolCallItem {
            tool_call_id: "c".to_owned(),
            title: title.to_owned(),
            name: None,
            locations: None,
            kind: ToolKind::Edit,
            status,
            input: Some(json!({ "path": "src/main.rs" })),
            swarm: None,
            content: Vec::new(),
            raw_output: None,
            took_ms: None,
        })
    }

    #[test]
    fn turns_edits_and_failures_are_marked_and_prose_is_not() {
        let items = [
            TranscriptItem::User {
                content: vec![ContentBlock::Text(TextContent {
                    text: "fix it".to_owned(),
                })],
                steered: false,
            },
            TranscriptItem::Assistant {
                text: "on it".to_owned(),
            },
            call("edit", ToolCallStatus::Completed),
            call("edit", ToolCallStatus::Failed),
            call("read", ToolCallStatus::Completed),
            TranscriptItem::Notice {
                tone: NoticeTone::Error,
                text: "provider down".to_owned(),
            },
        ];
        assert_eq!(
            items.each_ref().map(mark),
            [
                Some(Mark::Turn),
                None,
                Some(Mark::Edit),
                Some(Mark::Fail),
                None,
                Some(Mark::Fail),
            ]
        );
    }

    #[test]
    fn an_edit_mark_names_the_file() {
        let item = call("write", ToolCallStatus::Completed);
        assert_eq!(mark(&item), Some(Mark::Edit));
        assert_eq!(mark_text(&item), "Edited main.rs");
    }
}
