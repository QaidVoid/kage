//! The transcript minimap: a miniature of the conversation beside the
//! transcript's scrollbar, with the moments worth finding marked on it and
//! the part on screen framed.
//!
//! A press or a drag on it centers the transcript on that point, so a press
//! on a mark brings its row to the middle of the view. It shows only while
//! the transcript overflows its view and the gutter beside the centered
//! column has room for it, so it never covers a row.

use std::collections::BTreeMap;
use std::rc::Rc;

use kage_client::wire::{NoticeTone, ToolCallStatus};
use kage_client::{Session, TranscriptItem};
use smudge::core::input::{ButtonEvent, Handled};
use smudge::core::style::Edges;
use smudge::core::widget::Widget;
use smudge::prelude::*;
use smudge::widgets::{Painter, canvas};

use super::StoreCell;
use super::kage_palette::{
    KAGE_ACCENT, KAGE_DANGER, KAGE_DONE, KAGE_FILL_HOVER, KAGE_INFO, KAGE_MUTED, KAGE_OK,
};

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

/// The mark for the item at `index` of `session`, with the text its tooltip
/// shows, or `None` for an item the minimap leaves unmarked.
#[must_use]
pub fn mark(session: &Session, index: usize) -> Option<(Mark, String)> {
    let short = |text: &str| -> String {
        let line = text.lines().next().unwrap_or_default().trim();
        if line.chars().count() > 60 {
            format!("{}\u{2026}", line.chars().take(59).collect::<String>())
        } else {
            line.to_owned()
        }
    };
    match session.items.get(index)? {
        TranscriptItem::User { content, .. } => {
            let text = super::transcript::user_bubble_text(content);
            Some((Mark::Turn, format!("You: {}", short(&text))))
        }
        TranscriptItem::ToolCall(call) if call.status == ToolCallStatus::Failed => {
            Some((Mark::Fail, format!("Failed: {}", short(&call.title))))
        }
        TranscriptItem::ToolCall(call) => match call.title.as_str() {
            "swarm" => Some((Mark::Swarm, "Swarm".to_owned())),
            "agent" => Some((Mark::Agent, "Subagent".to_owned())),
            "edit" | "write" => {
                let path = call
                    .input
                    .as_ref()
                    .and_then(|input| input.get("path"))
                    .and_then(serde_json::Value::as_str)
                    .unwrap_or_default();
                let name = path.rsplit('/').next().unwrap_or(path);
                Some((Mark::Edit, format!("Edited {name}")))
            }
            _ => None,
        },
        TranscriptItem::Decision {
            subject, allowed, ..
        } => Some(if *allowed {
            (Mark::Approval, format!("Approved: {}", short(subject)))
        } else {
            (Mark::Fail, format!("Rejected: {}", short(subject)))
        }),
        TranscriptItem::Plan { .. } => Some((Mark::Plan, "Plan".to_owned())),
        TranscriptItem::Notice {
            tone: NoticeTone::Error,
            text,
        } => Some((Mark::Fail, short(text))),
        _ => None,
    }
}

/// Where the transcript's rows land and how its scroll view frames them,
/// as the layout last reported, in the scroll content's paint coordinates.
#[derive(Clone)]
pub struct Geometry {
    rows: RwSignal<BTreeMap<usize, (f32, f32)>>,
    content: RwSignal<Rect>,
    view: RwSignal<Rect>,
    strip: RwSignal<Rect>,
}

impl Default for Geometry {
    /// An empty record, filled as the tracked nodes lay out.
    fn default() -> Self {
        Self {
            rows: RwSignal::new(BTreeMap::new()),
            content: RwSignal::new(Rect::default()),
            view: RwSignal::new(Rect::default()),
            strip: RwSignal::new(Rect::default()),
        }
    }
}

impl Geometry {
    /// Records where the row of item `index` lands, until the row goes.
    pub fn track_row(&self, index: usize, row: Element<Panel>) -> Element<Panel> {
        let rows = self.rows.clone();
        Owner::on_cleanup({
            let rows = rows.clone();
            move || rows.update(|rows| _ = rows.remove(&index))
        });
        row.on_layout(move |rect| {
            let span = (rect.y0, rect.y1);
            if rows.read(|rows| rows.get(&index) != Some(&span)) {
                rows.update(|rows| _ = rows.insert(index, span));
            }
        })
    }

    /// Records where the scroll content lands.
    pub fn track_content(&self, content: Element<Panel>) -> Element<Panel> {
        let signal = self.content.clone();
        content.on_layout(move |rect| signal.set(rect))
    }

    /// Records the scroll view's own box.
    pub fn track_view<W: Widget>(&self, view: Element<W>) -> Element<W> {
        let signal = self.view.clone();
        view.on_layout(move |rect| signal.set(rect))
    }

    /// The content's height and the view's, or `None` while the content
    /// fits the view, which leaves nothing to navigate.
    fn extents(&self) -> Option<(f32, f32)> {
        let content = self.content.get().height();
        let view = self.view.get().height();
        (content > view + 1.0 && view > 0.0).then_some((content, view))
    }

    /// Whether the gutter beside the centered column holds the minimap.
    fn fits(&self) -> bool {
        let gutter = (self.view.get().width() - super::bridge::CONTENT_W) / 2.0;
        gutter >= MAP_W + MAP_RIGHT + MAP_CLEARANCE
    }

    /// The minimap's scale from content pixels to its own.
    fn scale(&self) -> f32 {
        let content = self.content.get().height();
        if content > 0.0 {
            (self.strip.get().height() / content).min(MAX_SCALE)
        } else {
            0.0
        }
    }

    /// Where the row of item `index` starts and ends in the content.
    fn span(&self, index: usize) -> Option<(f32, f32)> {
        let top = self.content.get().y0;
        self.rows
            .read(|rows| rows.get(&index).copied())
            .map(|(y0, y1)| (y0 - top, y1 - top))
    }
}

/// The handles the minimap moves the transcript through.
#[derive(Clone)]
pub struct Scroll {
    /// The view's offset, in content pixels.
    pub offset: RwSignal<f32>,
    /// Whether the view follows the end.
    pub following: RwSignal<bool>,
}

impl Scroll {
    /// Centers the view on the content point `y`, or follows the end when
    /// that lands past it.
    fn center_on(&self, y: f32, content: f32, view: f32) {
        let end = (content - view).max(0.0);
        let target = (y - view / 2.0).clamp(0.0, end);
        if target >= end - 1.0 {
            self.following.set(true);
        } else {
            self.following.set(false);
            self.offset.set(target);
        }
    }
}

/// The minimap over the transcript's right gutter. `tick` bumps when the
/// store changes, so the marks and the preference follow it.
pub fn minimap(
    geometry: &Geometry,
    store: &Rc<StoreCell>,
    tick: RwSignal<u64>,
    scroll: &Scroll,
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
    let seek = {
        let geometry = geometry.clone();
        let scroll = scroll.clone();
        move |event: ButtonEvent| {
            let scale = geometry.scale();
            if let Some((content, view)) = geometry.extents()
                && scale > 0.0
            {
                scroll.center_on(event.position.y / scale, content, view);
            }
        }
    };
    let press = seek.clone();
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
        .on_hover(move |on| hover.set(on))
        .on_button_down(move |event| {
            press(event);
            Handled::Yes
        })
        .on_button_move(seek)
        .child(miniature(geometry, store, scroll.offset.clone(), hovered))
        .child(marks(geometry, store, tick))
}

/// The canvas that draws the rows in miniature and shades the part on
/// screen, more strongly while `hovered`.
fn miniature(
    geometry: &Geometry,
    store: &Rc<StoreCell>,
    offset: RwSignal<f32>,
    hovered: RwSignal<bool>,
) -> AnyElement {
    let geometry = geometry.clone();
    let store = Rc::clone(store);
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
            geometry.rows.read(|rows| {
                rows.iter()
                    .map(|(index, (y0, y1))| {
                        let user = session.is_some_and(|session| {
                            matches!(session.items.get(*index), Some(TranscriptItem::User { .. }))
                        });
                        (*index, *y0, *y1, user)
                    })
                    .collect()
            })
        };
        let top = geometry.content.get().y0;
        for (index, y0, y1, user) in rows {
            let (y, h) = ((y0 - top) * scale, (y1 - y0) * scale);
            if user {
                draw_bubble(painter, &theme, y, h);
            } else {
                draw_lines(painter, &theme, index, y, h);
            }
        }
        let content = geometry.content.get().height() * scale;
        let frame_h = (view * scale).max(FRAME_MIN).min(content);
        let frame_y = (offset.get() * scale).clamp(0.0, content - frame_h);
        let shade = if hovered.get() { 0.9 } else { 0.45 };
        painter.fill_rect(
            Rect::new(0.0, frame_y, width, frame_y + frame_h),
            Corners::all(3.0),
            faded(theme.color(KAGE_FILL_HOVER), shade),
        );
    })
    .width(pct(100.0))
    .height(pct(100.0))
    .into_any()
}

/// Draws a user turn `y` down and `h` tall as a small bubble on the
/// right, where the user's bubbles sit.
fn draw_bubble(painter: &mut Painter, theme: &Theme, y: f32, h: f32) {
    let width = painter.size().width;
    let h = (h * 0.5).clamp(2.0, 8.0);
    painter.fill_rect(
        Rect::new(width * 0.55, y, width - 2.0, y + h),
        Corners::all(1.5),
        faded(theme.color(KAGE_MUTED), 0.6),
    );
}

/// Draws an agent row `y` down and `h` tall as lines of text, one every
/// three pixels, of lengths that vary from line to line the way prose
/// does. `index` seeds the lengths, so a row keeps its look.
fn draw_lines(painter: &mut Painter, theme: &Theme, index: usize, y: f32, h: f32) {
    let span = painter.size().width - INK_X - 2.0;
    let color = faded(theme.color(KAGE_MUTED), 0.35);
    let lines = ((h - 1.0) / 3.0).floor().max(1.0) as usize;
    for line in 0..lines {
        let step = (index * 31 + line * 17) % 7;
        let length = span * (0.4 + step as f32 * 0.09);
        let at = y + line as f32 * 3.0;
        painter.fill_rect(
            Rect::new(INK_X, at, INK_X + length, at + 1.5),
            Corners::all(0.75),
            color,
        );
    }
}

/// The marks, each a target with its tooltip at its row's top.
fn marks(geometry: &Geometry, store: &Rc<StoreCell>, tick: RwSignal<u64>) -> AnyElement {
    let source = {
        let store = Rc::clone(store);
        let rows = geometry.rows.clone();
        move || {
            tick.get();
            let data = store.borrow();
            let Some(session) = data.active_session() else {
                return Vec::new();
            };
            rows.read(|rows| {
                rows.keys()
                    .filter_map(|index| {
                        mark(session, *index).map(|(kind, text)| (*index, kind, text))
                    })
                    .collect::<Vec<_>>()
            })
        }
    };
    let geometry = geometry.clone();
    for_each(
        source,
        |(index, kind, text)| (*index, *kind, text.clone()),
        move |(index, kind, text)| mark_target(&geometry, index, kind, text),
    )
    .absolute()
    .inset(Edges::all(px(0.0)))
    .into_any()
}

/// One mark's pointer target, centered on its row's top, with its bar.
fn mark_target(geometry: &Geometry, index: usize, kind: Mark, text: String) -> AnyElement {
    let (height, color, radius) = mark_shape(kind);
    let place = {
        let geometry = geometry.clone();
        move || {
            let scale = geometry.scale();
            let y = geometry.span(index).map_or(0.0, |(y0, _)| y0 * scale);
            Edges {
                top: px(y - MARK_HIT / 2.0),
                right: px(0.0),
                bottom: Length::Auto,
                left: px(0.0),
            }
        }
    };
    let tip = text.clone();
    panel()
        .absolute()
        .inset(place)
        .height(px(MARK_HIT))
        .accessible_description(text)
        .tooltip(move || super::transcript::action_tip(&tip))
        .child(
            panel()
                .absolute()
                .inset(Edges {
                    top: px((MARK_HIT - height) / 2.0),
                    right: Length::Auto,
                    bottom: Length::Auto,
                    left: px(0.0),
                })
                .width(px(3.0))
                .height(px(height))
                .corner_radius(radius)
                .background(color),
        )
        .into_any()
}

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
    use kage_client::{Session, ToolCallItem, TranscriptItem};
    use serde_json::json;

    use super::{Mark, mark};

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

    fn kinds(items: Vec<TranscriptItem>) -> Vec<Option<Mark>> {
        let session = Session {
            items,
            ..Session::default()
        };
        (0..session.items.len())
            .map(|index| mark(&session, index).map(|(kind, _)| kind))
            .collect()
    }

    #[test]
    fn turns_edits_and_failures_are_marked_and_prose_is_not() {
        let marks = kinds(vec![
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
        ]);
        assert_eq!(
            marks,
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
        let session = Session {
            items: vec![call("write", ToolCallStatus::Completed)],
            ..Session::default()
        };
        assert_eq!(
            mark(&session, 0),
            Some((Mark::Edit, "Edited main.rs".to_owned()))
        );
    }
}
