//! What an `agent` or `swarm` call renders as once the engine started its
//! children. One agent is one line of the transcript, with what it does
//! now under it while it works. Several are a card: a head with the live tally, the swarm's progress as a
//! segmented bar or a constellation of stars, and while open the member
//! rows, the prompt template and a retry for the failed members. A member
//! row or star opens that agent's transcript in the workbench.

use std::f32::consts::TAU;
use std::rc::Rc;
use std::time::Duration;

use kage_client::{Session, Subagent, ToolCallItem, TranscriptItem};
use serde_json::Value;
use smudge::core::geometry::{Color, Point};
use smudge::core::path::{Dash, Path, Stroke};
use smudge::core::semantics::Role;
use smudge::core::style::Edges;
use smudge::core::theme::{ColorToken, Theme};
use smudge::core::window::Cursor;
use smudge::prelude::*;
use smudge::widgets::canvas;

use super::StoreCell;
use super::brand;
use super::bridge::TranscriptRow;
use super::detail::{AgentPhase, DetailState};
use super::kage_palette::{
    KAGE_ACCENT, KAGE_ACCENT_SOFT, KAGE_DANGER, KAGE_DANGER_SOFT, KAGE_DONE, KAGE_DONE_SOFT,
    KAGE_FAINT, KAGE_GHOST, KAGE_HOVER, KAGE_INK, KAGE_INK_STRONG, KAGE_LINE, KAGE_MUTED, KAGE_OK,
    KAGE_OK_SOFT, KAGE_SUBTLE, KAGE_WARN, KAGE_WARN_SOFT, KAGE_WELL,
};
use crate::store::Store;

/// The workbench tab that lists agents and shows a pinned one.
const AGENTS_TAB: usize = 2;
/// The side padding of the card's sections.
const CARD_PX: f32 = 12.0;
/// Members past this count share one bar instead of a segment each.
const MAX_SEGMENTS: usize = 40;
/// The longest member preview line, in characters.
const PREVIEW_CHARS: usize = 96;

/// One member, as its row and star show it.
#[derive(Clone)]
struct Member {
    id: String,
    number: u32,
    item: String,
    phase: AgentPhase,
}

/// Reads what the members do now, so their rows follow it in place.
#[derive(Clone)]
struct Live {
    store: Rc<StoreCell>,
    rows: RwSignal<Vec<TranscriptRow>>,
    /// Moves once a second while a member works, for the times.
    beat: Option<RwSignal<u32>>,
    session: String,
}

impl Live {
    fn follow(&self) {
        self.rows.with(|_| ());
        if let Some(beat) = &self.beat {
            beat.get();
        }
    }

    /// The time and tokens of member `id`, or its phase without either.
    fn meta(&self, id: &str) -> String {
        self.follow();
        let data = self.store.borrow();
        data.state()
            .session(&self.session)
            .and_then(|session| Some(member_meta(&data, session, id, session.agents.get(id)?)))
            .unwrap_or_default()
    }

    /// The line member `id` last wrote, or why it failed.
    fn latest(&self, id: &str) -> Option<String> {
        self.follow();
        let data = self.store.borrow();
        let agent = data.state().session(&self.session)?.agents.get(id)?;
        let failed = (AgentPhase::of(agent) == AgentPhase::Failed)
            .then(|| agent.reason.clone())
            .flatten();
        failed
            .or_else(|| latest_line(&data, id))
            .map(|line| truncate_chars(&line, PREVIEW_CHARS))
    }

    /// The line under a member's name, while it has one.
    fn latest_view(&self, id: &str) -> impl IntoElement + use<> {
        let (any, any_id) = (self.clone(), id.to_owned());
        let (live, id) = (self.clone(), id.to_owned());
        show(
            move || any.latest(&any_id).is_some(),
            move || {
                let (live, id) = (live.clone(), id.clone());
                label(move || live.latest(&id).unwrap_or_default())
                    .font_size(12.0)
                    .text_color(KAGE_MUTED)
                    .max_lines(Some(1))
            },
        )
    }

    fn meta_view(&self, id: &str) -> impl IntoElement + use<> {
        let (live, id) = (self.clone(), id.to_owned());
        label(move || live.meta(&id))
            .font_size(11.0)
            .font_family(FontFamily::Monospace)
            .text_color(KAGE_FAINT)
            .shrink(0.0)
    }
}

/// The row or card of the call at transcript row `index`, or none before
/// the engine announced any child.
pub(super) fn agent_card(
    data: &Store,
    session: &Session,
    store: &Rc<StoreCell>,
    rows: &RwSignal<Vec<TranscriptRow>>,
    view: &DetailState,
    index: usize,
    call: &ToolCallItem,
) -> Option<AnyElement> {
    let mut children: Vec<(&String, &Subagent)> = session
        .agents
        .iter()
        .filter(|(_, agent)| agent.tool_call_id.as_deref() == Some(call.tool_call_id.as_str()))
        .collect();
    if children.is_empty() {
        return None;
    }
    children.sort_by_key(|(_, agent)| agent.swarm.as_ref().map(|swarm| swarm.index));
    let members: Vec<Member> = children
        .iter()
        .map(|(id, agent)| member(id, agent))
        .collect();
    let count = |phase: AgentPhase| members.iter().filter(|m| m.phase == phase).count();
    let tally = Tally {
        total: members.len(),
        done: count(AgentPhase::Done),
        failed: count(AgentPhase::Failed),
        cancelled: count(AgentPhase::Cancelled),
        running: count(AgentPhase::Running),
        paused: count(AgentPhase::Paused),
    };
    let title = call
        .input
        .as_ref()
        .and_then(|input| input.get("description"))
        .and_then(Value::as_str)
        .filter(|text| !text.is_empty())
        .map_or_else(|| super::transcript::tool_card_title(call), str::to_owned);
    let took = call.took_ms.map(Duration::from_millis);
    let live = Live {
        store: Rc::clone(store),
        rows: rows.clone(),
        beat: members
            .iter()
            .any(|member| matches!(member.phase, AgentPhase::Running | AgentPhase::Paused))
            .then(super::every_second),
        session: session.id.clone(),
    };

    let fold = view.fold.clone();
    let toggle = view.fold.clone();
    let open = move || fold.get().is_open(index);
    let jump = view.agent_jump.clone();
    let opener: Rc<dyn Fn(&str)> = {
        let store = Rc::clone(store);
        Rc::new(move |id: &str| {
            store.borrow_mut().load_child(id);
            jump.agent.set(Some(id.to_owned()));
            jump.tab.set(AGENTS_TAB);
            jump.open.set(true);
        })
    };

    if let ([one], "agent") = (members.as_slice(), call.title.as_str()) {
        return Some(agent_row(one, title, &live, opener).into_any());
    }

    let mut card = panel()
        .column()
        .width(pct(100.0))
        .background(KAGE_WELL)
        .border(1.0)
        .border_color(KAGE_LINE)
        .corner_radius(12.0)
        .clip(true)
        .child(
            head(&title, &tally, took, open.clone())
                .on_press(move || toggle.update(|state| state.toggle(index))),
        );
    card = card.child(if data.constellation() {
        constellation(&members, Rc::clone(&opener)).into_any()
    } else {
        segments(&members).into_any()
    });
    let template = call
        .swarm
        .as_ref()
        .and_then(|swarm| swarm.template.clone())
        .filter(|template| !template.trim().is_empty());
    let failed_ids: Vec<String> = members
        .iter()
        .filter(|member| member.phase == AgentPhase::Failed)
        .map(|member| member.id.clone())
        .collect();
    let retry_store = Rc::clone(store);
    card = card.child(
        show(open, move || {
            let mut body = column().width(pct(100.0)).child(hairline());
            let mut list = column().width(pct(100.0));
            for member in &members {
                list = list.child(member_row(member, &live, Rc::clone(&opener)));
            }
            body = body.child(
                scroll(list)
                    .max_height(px(super::tool_output::OUTPUT_MAX_H))
                    .width(pct(100.0)),
            );
            if let Some(template) = &template {
                body = body.child(hairline()).child(template_view(template));
            }
            if !failed_ids.is_empty() {
                let store = Rc::clone(&retry_store);
                let ids = failed_ids.clone();
                body = body.child(hairline()).child(retry_bar(ids.len(), move || {
                    store.borrow_mut().resume_swarm(&ids);
                }));
            }
            body
        })
        .width(pct(100.0)),
    );
    Some(card.into_any())
}

/// How the members of one card stand.
#[derive(Clone, Copy)]
struct Tally {
    total: usize,
    done: usize,
    failed: usize,
    cancelled: usize,
    running: usize,
    paused: usize,
}

impl Tally {
    fn ended(self) -> usize {
        self.done + self.failed + self.cancelled
    }

    /// The faint line under the title: how far the swarm got.
    fn summary(self, took: Option<Duration>) -> String {
        let noun = if self.total == 1 { "agent" } else { "agents" };
        let mut parts = vec![format!("{} {noun}", self.total)];
        parts.push(format!("{}/{} ended", self.ended(), self.total));
        if self.paused > 0 {
            parts.push(format!("{} rate limited", self.paused));
        }
        if let Some(took) = took {
            parts.push(crate::clock::span(took));
        }
        parts.join(" \u{b7} ")
    }

    /// The state pill at the head's right: what needs the eye first.
    fn pill(self) -> (String, ColorToken, ColorToken) {
        if self.running > 0 {
            (
                format!("{} running", self.running),
                KAGE_ACCENT,
                KAGE_ACCENT_SOFT,
            )
        } else if self.failed > 0 {
            (
                format!("{} failed", self.failed),
                KAGE_DANGER,
                KAGE_DANGER_SOFT,
            )
        } else if self.cancelled > 0 {
            (
                format!("{} stopped", self.cancelled),
                KAGE_WARN,
                KAGE_WARN_SOFT,
            )
        } else if self.ended() == self.total {
            ("done".to_owned(), KAGE_OK, KAGE_OK_SOFT)
        } else {
            ("waiting".to_owned(), KAGE_MUTED, KAGE_HOVER)
        }
    }
}

/// The pressable head: the swarm badge, the title over its tally, the
/// state pill and the fold chevron.
fn head(
    title: &str,
    tally: &Tally,
    took: Option<Duration>,
    open: impl Fn() -> bool + 'static,
) -> Element<Panel> {
    let (pill, ink, fill) = tally.pill();
    row()
        .width(pct(100.0))
        .padding_edges(Edges {
            top: 10.0,
            right: CARD_PX,
            bottom: 8.0,
            left: CARD_PX,
        })
        .gap(Size {
            width: 10.0,
            height: 0.0,
        })
        .align_items(Align::Center)
        .hover(|patch| patch.background(KAGE_HOVER))
        .role(Role::Button)
        .activate_on_keys()
        .accessible_label(format!("{title}, {} agents", tally.total))
        .cursor(Cursor::Pointer)
        .child(
            row()
                .width(px(26.0))
                .height(px(26.0))
                .shrink(0.0)
                .corner_radius(8.0)
                .background(KAGE_DONE_SOFT)
                .align_items(Align::Center)
                .justify_content(Justify::Center)
                .child(glyph("waypoints", KAGE_DONE, 14.0)),
        )
        .child(
            column()
                .grow(1.0)
                .min_width(px(0.0))
                .gap(Size {
                    width: 0.0,
                    height: 1.0,
                })
                .child(
                    label(title.to_owned())
                        .font_size(13.0)
                        .font_weight(600)
                        .text_color(KAGE_INK_STRONG)
                        .max_lines(Some(1)),
                )
                .child(
                    label(tally.summary(took))
                        .font_size(11.0)
                        .font_family(FontFamily::Monospace)
                        .text_color(KAGE_FAINT)
                        .max_lines(Some(1)),
                ),
        )
        .child(
            row()
                .height(px(20.0))
                .shrink(0.0)
                .padding_xy(Size {
                    width: 8.0,
                    height: 0.0,
                })
                .align_items(Align::Center)
                .corner_radius(10.0)
                .background(fill)
                .child(label(pill).font_size(11.0).text_color(ink)),
        )
        .child(super::detail::fold_icon(open, KAGE_FAINT))
}

/// The progress as one segment per member in its phase's tone, or one
/// shared bar for a large swarm.
fn segments(members: &[Member]) -> Element<Panel> {
    let mut bar = row().width(pct(100.0)).height(px(4.0)).gap(Size {
        width: 3.0,
        height: 0.0,
    });
    if members.len() > MAX_SEGMENTS {
        let ended = members
            .iter()
            .filter(|member| {
                matches!(
                    member.phase,
                    AgentPhase::Done | AgentPhase::Failed | AgentPhase::Cancelled
                )
            })
            .count();
        bar = bar.corner_radius(2.0).background(KAGE_SUBTLE).child(
            panel()
                .width(pct(ended as f32 / members.len() as f32 * 100.0))
                .height(pct(100.0))
                .corner_radius(2.0)
                .background(KAGE_OK),
        );
    } else {
        for member in members {
            bar = bar.child(
                panel()
                    .grow(1.0)
                    .height(pct(100.0))
                    .corner_radius(2.0)
                    .background(segment_tone(member.phase)),
            );
        }
    }
    row()
        .width(pct(100.0))
        .padding_edges(Edges {
            top: 2.0,
            right: CARD_PX,
            bottom: 12.0,
            left: CARD_PX,
        })
        .child(bar)
}

/// The line of a call that started one agent. Pressing it opens the agent.
fn agent_row(
    member: &Member,
    title: String,
    live: &Live,
    opener: Rc<dyn Fn(&str)>,
) -> Element<Panel> {
    let id = member.id.clone();
    let mut text = column().grow(1.0).min_width(px(0.0)).child(
        label(title.clone())
            .font_size(13.0)
            .text_color(KAGE_INK)
            .max_lines(Some(1)),
    );
    if !matches!(member.phase, AgentPhase::Done | AgentPhase::Cancelled) {
        text = text.child(live.latest_view(&member.id));
    }
    row()
        .width(pct(100.0))
        .min_height(px(super::transcript::HEAD_H))
        .padding_xy(Size {
            width: 0.0,
            height: 2.0,
        })
        .gap(Size {
            width: 8.0,
            height: 0.0,
        })
        .align_items(Align::Center)
        .corner_radius(6.0)
        .hover(|patch| patch.background(KAGE_HOVER))
        .role(Role::Button)
        .activate_on_keys()
        .accessible_label(format!("Open agent {title}, {}", member.phase.label()))
        .cursor(Cursor::Pointer)
        .on_press(move || opener(&id))
        .child(phase_mark(member.phase))
        .child(text)
        .child(live.meta_view(&member.id))
        .child(glyph("chevron-right", KAGE_FAINT, 12.0))
}

/// One member: its state glyph, number, item and latest line, and its
/// phase, time and tokens. Pressing it opens the agent.
fn member_row(member: &Member, live: &Live, opener: Rc<dyn Fn(&str)>) -> Element<Panel> {
    let id = member.id.clone();
    let text = column()
        .grow(1.0)
        .min_width(px(0.0))
        .gap(Size {
            width: 0.0,
            height: 1.0,
        })
        .child(
            label(member.item.clone())
                .font_size(13.0)
                .text_color(KAGE_INK)
                .max_lines(Some(1)),
        )
        .child(live.latest_view(&member.id));
    row()
        .width(pct(100.0))
        .min_height(px(40.0))
        .padding_edges(Edges {
            top: 6.0,
            right: CARD_PX,
            bottom: 6.0,
            left: CARD_PX,
        })
        .gap(Size {
            width: 10.0,
            height: 0.0,
        })
        .align_items(Align::Center)
        .hover(|patch| patch.background(KAGE_HOVER))
        .role(Role::Button)
        .activate_on_keys()
        .accessible_label(format!("Open {}", member.item))
        .cursor(Cursor::Pointer)
        .on_press(move || opener(&id))
        .child(phase_mark(member.phase))
        .child(
            label(format!("{:02}", member.number))
                .font_size(11.0)
                .font_family(FontFamily::Monospace)
                .text_color(KAGE_GHOST)
                .shrink(0.0),
        )
        .child(text)
        .child(live.meta_view(&member.id))
}

/// The prompt every member was sent, with the item filled in.
fn template_view(template: &str) -> Element<Panel> {
    column()
        .width(pct(100.0))
        .padding_edges(Edges {
            top: 8.0,
            right: CARD_PX,
            bottom: 10.0,
            left: CARD_PX,
        })
        .gap(Size {
            width: 0.0,
            height: 4.0,
        })
        .child(
            label("PROMPT TEMPLATE")
                .font_size(10.0)
                .font_weight(600)
                .text_color(KAGE_FAINT),
        )
        .child(
            label(template.to_owned())
                .font_size(12.0)
                .font_family(FontFamily::Monospace)
                .text_color(KAGE_MUTED),
        )
}

/// The footer that sends the failed members again.
fn retry_bar(failed: usize, on_press: impl Fn() + 'static) -> Element<Panel> {
    let noun = if failed == 1 { "member" } else { "members" };
    row()
        .width(pct(100.0))
        .padding_edges(Edges {
            top: 8.0,
            right: CARD_PX,
            bottom: 8.0,
            left: CARD_PX,
        })
        .align_items(Align::Center)
        .child(
            label(format!("{failed} {noun} failed"))
                .font_size(12.0)
                .text_color(KAGE_DANGER)
                .grow(1.0),
        )
        .child(
            row()
                .height(px(26.0))
                .padding_xy(Size {
                    width: 10.0,
                    height: 0.0,
                })
                .gap(Size {
                    width: 6.0,
                    height: 0.0,
                })
                .align_items(Align::Center)
                .corner_radius(13.0)
                .border(1.0)
                .border_color(KAGE_LINE)
                .hover(|patch| patch.background(KAGE_HOVER))
                .role(Role::Button)
                .activate_on_keys()
                .accessible_label("Retry failed")
                .cursor(Cursor::Pointer)
                .on_press(on_press)
                .child(glyph("rotate-cw", KAGE_INK, 12.0))
                .child(label("Retry").font_size(12.0).text_color(KAGE_INK)),
        )
}

/// A one pixel rule across the card.
fn hairline() -> Element<Panel> {
    panel()
        .width(pct(100.0))
        .height(px(1.0))
        .background(KAGE_SUBTLE)
}

/// A Lucide glyph `size` pixels square in `tint`.
pub(super) fn glyph(name: &'static str, tint: ColorToken, size: f32) -> impl IntoElement {
    let source = brand::icon_image(name);
    image(move || source.image())
        .tint(tint)
        .width(px(size))
        .height(px(size))
        .shrink(0.0)
}

/// A ring `size` pixels wide that turns while work runs. Mount it only
/// while it does, because it draws every frame.
pub(super) fn running_ring(size: f32) -> impl IntoElement {
    spinner()
        .width(px(size))
        .height(px(size))
        .text_color(KAGE_ACCENT)
        .shrink(0.0)
}

/// The mark a member's phase shows in.
fn phase_mark(phase: AgentPhase) -> AnyElement {
    let (name, tint) = match phase {
        AgentPhase::Running => return running_ring(14.0).into_any(),
        AgentPhase::Queued => ("circle", KAGE_GHOST),
        AgentPhase::Paused => ("circle-pause", KAGE_WARN),
        AgentPhase::Done => ("circle-check", KAGE_OK),
        AgentPhase::Failed => ("circle-x", KAGE_DANGER),
        AgentPhase::Cancelled => ("circle-slash", KAGE_FAINT),
    };
    glyph(name, tint, 14.0).into_any()
}

/// The tone a member's segment and star show in.
fn segment_tone(phase: AgentPhase) -> ColorToken {
    match phase {
        AgentPhase::Queued => KAGE_SUBTLE,
        AgentPhase::Running => KAGE_ACCENT,
        AgentPhase::Paused => KAGE_WARN,
        AgentPhase::Done => KAGE_OK,
        AgentPhase::Failed => KAGE_DANGER,
        AgentPhase::Cancelled => KAGE_FAINT,
    }
}

/// The constellation: the lead star at the left and one star per member
/// in launch order, joined back to the lead, lit by phase. Running stars
/// breathe, and only while one runs does the field draw every frame.
/// Pressing a star opens its agent.
fn constellation(members: &[Member], opener: Rc<dyn Fn(&str)>) -> Element<Panel> {
    let height = field_height(members.len());
    let phases: Vec<AgentPhase> = members.iter().map(|member| member.phase).collect();
    let items: Vec<String> = members.iter().map(|member| member.item.clone()).collect();
    let ids: Vec<String> = members.iter().map(|member| member.id.clone()).collect();
    let live = phases
        .iter()
        .any(|phase| matches!(phase, AgentPhase::Running | AgentPhase::Paused));
    let width = RwSignal::new(0.0_f32);
    let seen = width.clone();
    let field_items = items.clone();
    let tick = RwSignal::new(0_u32);
    if live {
        let beat = tick.clone();
        smudge::core::timer::every(FIELD_FRAME, move || {
            beat.update(|count| *count = count.wrapping_add(1));
        })
        .detach();
    }
    let field = canvas(move |painter| {
        let now = f64::from(tick.get()) * FIELD_FRAME.as_secs_f64();
        let size = painter.size();
        if seen.read(|width| *width != size.width) {
            seen.set(size.width);
        }
        let theme = painter.theme().clone();
        draw_field(painter, &theme, &phases, &field_items, size.width, now);
    })
    .width(pct(100.0))
    .height(px(height))
    .cursor(Cursor::Pointer)
    .on_pointer_down(move |at| {
        let (_, points) = layout(&items, width.get(), height);
        if let Some(hit) = points.iter().position(|point| {
            let (dx, dy) = (at.x - point.x, at.y - point.y);
            dx * dx + dy * dy <= HIT_R * HIT_R
        }) {
            opener(&ids[hit]);
        }
    });
    row()
        .width(pct(100.0))
        .padding_edges(Edges {
            top: 0.0,
            right: 10.0,
            bottom: 6.0,
            left: 10.0,
        })
        .child(field)
}

/// How often a live field draws its breathing stars: 30 times a second.
/// The field's clock is the count of these beats, so a finished swarm,
/// which never beats, rests.
///
/// The halos breathe over seconds, so drawing them at the display's full
/// refresh buys nothing. A 256 member swarm drawn on every refresh of a
/// fast display cost three quarters of a core in a release build.
const FIELD_FRAME: Duration = Duration::from_millis(33);

/// The star core radius.
const CORE_R: f32 = 4.2;
/// The breathing halo radius at rest.
const HALO_R: f32 = 10.0;
/// The lead star radius.
const LEAD_R: f32 = 6.0;
/// How near a press must land to a star to open it.
const HIT_R: f32 = 10.0;
/// The lead star's inset from the field's left edge.
const LEAD_X: f32 = 18.0;
/// Where the star band starts from the field's left edge.
const BAND_X: f32 = 64.0;
/// The width the star band leaves at the right for the jitter.
const BAND_MARGIN: f32 = 96.0;

/// The height of one row of stars.
const ROW_H: f32 = 24.0;
/// The room above the first row and below the last, which holds a jittered
/// star's breathing halo inside the field.
const FIELD_PAD: f32 = 14.0;

/// The field height for `n` members: one [`ROW_H`] per row inside the
/// [`FIELD_PAD`] on either side.
fn field_height(n: usize) -> f32 {
    rows(n) as f32 * ROW_H + 2.0 * FIELD_PAD
}

/// The rows `n` members lay out in: one up to eight, then up to four.
fn rows(n: usize) -> usize {
    match n {
        0..=8 => 1,
        9..=24 => 2,
        25..=64 => 3,
        _ => 4,
    }
}

/// Where the lead and each star sit in a field `width` wide. The jitter
/// is seeded by each item, so the layout never moves between frames.
fn layout(items: &[String], width: f32, height: f32) -> (Point, Vec<Point>) {
    let rows = rows(items.len());
    let cols = items.len().div_ceil(rows).max(1);
    let span = (width - BAND_MARGIN).max(0.0);
    let points = items
        .iter()
        .enumerate()
        .map(|(i, item)| {
            let jx = (i64::from(seed(&format!("{item}x")) % 21) - 10) as f32;
            let jy = (i64::from(seed(&format!("{item}y")) % 13) - 6) as f32;
            let col = i / rows;
            let row = i % rows;
            let x = BAND_X
                + if cols > 1 {
                    col as f32 * span / (cols - 1) as f32
                } else {
                    span / 2.0
                }
                + jx;
            let band = (height - 2.0 * FIELD_PAD).max(0.0);
            let y = FIELD_PAD
                + (row as f32 + 0.5) * band / rows as f32
                + if rows > 1 { jy } else { jy / 2.0 };
            Point { x, y }
        })
        .collect();
    (
        Point {
            x: LEAD_X,
            y: height / 2.0,
        },
        points,
    )
}

/// Paints the connectors, the lead and the stars.
fn draw_field(
    painter: &mut smudge::widgets::Painter,
    theme: &Theme,
    phases: &[AgentPhase],
    items: &[String],
    width: f32,
    now: f64,
) {
    let height = field_height(items.len());
    let (lead, points) = layout(items, width, height);
    let per_row = rows(items.len());
    let tone = |phase: AgentPhase| theme.color(segment_tone(phase));
    for (i, point) in points.iter().enumerate() {
        let (from, from_phase) = if i < per_row {
            (lead, AgentPhase::Done)
        } else {
            (points[i - per_row], phases[i - per_row])
        };
        let line = Path::line(from, *point);
        let stroke = match (from_phase, phases[i]) {
            (_, AgentPhase::Running | AgentPhase::Paused) => {
                Stroke::new(1.0, faded(theme.color(KAGE_DONE), 0.55))
                    .with_dash(Dash::new(vec![3.0, 4.0]))
            }
            (AgentPhase::Done, AgentPhase::Done) => {
                Stroke::new(1.0, faded(theme.color(KAGE_OK), 0.35))
            }
            (_, AgentPhase::Failed) => Stroke::new(1.0, faded(theme.color(KAGE_DANGER), 0.4)),
            _ => Stroke::new(1.0, theme.color(KAGE_LINE)),
        };
        painter.stroke(&line, stroke);
    }
    painter.fill(&Path::circle(lead, LEAD_R), theme.color(KAGE_ACCENT));
    for (i, (phase, point)) in phases.iter().zip(&points).enumerate() {
        let period = match phase {
            AgentPhase::Running => Some(1.6),
            AgentPhase::Paused => Some(2.6),
            _ => None,
        };
        if let Some(period) = period {
            let offset = (i as f64 * 0.263) % 1.6;
            let (scale, alpha) = breathe(now + offset, period);
            painter.fill(
                &Path::circle(*point, HALO_R * scale),
                faded(tone(*phase), alpha),
            );
        }
        let core = Path::circle(*point, CORE_R);
        painter.fill(&core, tone(*phase));
        painter.stroke(&core, Stroke::new(1.4, tone(*phase)));
    }
}

/// One breath's scale and opacity at `now`: 0.6 to 1.25 and back, 0.1 to
/// 0.3 and back, over `period` seconds.
fn breathe(now: f64, period: f64) -> (f32, f32) {
    let phase = ((now % period) / period) as f32;
    let wave = (1.0 - (phase * TAU).cos()) / 2.0;
    (0.6 + 0.65 * wave, 0.1 + 0.2 * wave)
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

/// The design's string hash, so a star's jitter agrees with the web
/// client's.
fn seed(text: &str) -> u32 {
    let mut x: i32 = 0;
    for unit in text.encode_utf16() {
        x = x.wrapping_mul(31).wrapping_add(i32::from(unit));
    }
    x.unsigned_abs()
}

/// One member's fixed facts and its phase.
fn member(id: &str, agent: &Subagent) -> Member {
    let item = agent
        .swarm
        .as_ref()
        .map(|swarm| swarm.item.clone())
        .or_else(|| agent.name.clone())
        .unwrap_or_else(|| "agent".to_owned());
    Member {
        id: id.to_owned(),
        number: agent.swarm.as_ref().map_or(0, |swarm| swarm.index + 1),
        item,
        phase: AgentPhase::of(agent),
    }
}

/// How long member `id` ran and the tokens it used, or its phase while
/// neither is known.
fn member_meta(data: &Store, session: &Session, id: &str, agent: &Subagent) -> String {
    let elapsed = data
        .timings(&session.id)
        .and_then(|times| times.agent(id))
        .or_else(|| {
            agent
                .usage
                .as_ref()
                .and_then(|usage| usage.run_ms)
                .map(Duration::from_millis)
        });
    let tokens = agent
        .usage
        .as_ref()
        .map(|usage| usage.input + usage.output)
        .or_else(|| data.state().session(id).map(|child| child.usage.used))
        .filter(|used| *used > 0);
    let mut meta = Vec::new();
    if let Some(elapsed) = elapsed {
        meta.push(crate::clock::span(elapsed));
    }
    if let Some(tokens) = tokens {
        meta.push(format!("{} tok", short_tokens(tokens)));
    }
    if meta.is_empty() {
        AgentPhase::of(agent).label().to_owned()
    } else {
        meta.join(" \u{b7} ")
    }
}

/// The last thing member session `id` said: its latest assistant line or
/// the tool it last ran.
fn latest_line(data: &Store, id: &str) -> Option<String> {
    let session = data.state().session(id)?;
    match session.items.last()? {
        TranscriptItem::Assistant { text, .. } => {
            Some(text.lines().next().unwrap_or(text).to_owned())
        }
        TranscriptItem::ToolCall(call) => Some(super::transcript::tool_card_title(call)),
        _ => None,
    }
}

/// Cuts `text` to `max` characters with an ellipsis.
fn truncate_chars(text: &str, max: usize) -> String {
    if text.chars().count() <= max {
        return text.to_owned();
    }
    let cut: String = text.chars().take(max.saturating_sub(1)).collect();
    format!("{cut}\u{2026}")
}

/// A short token count: `840`, `2.3k`, `1.2M`.
pub(super) fn short_tokens(n: u64) -> String {
    // A token count shown to one decimal place loses nothing that shows.
    #[allow(clippy::cast_precision_loss)]
    match n {
        0..1_000 => n.to_string(),
        1_000..1_000_000 => format!("{:.1}k", n as f64 / 1_000.0),
        _ => format!("{:.1}M", n as f64 / 1_000_000.0),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn items(n: usize) -> Vec<String> {
        (0..n).map(|i| format!("item-{i}")).collect()
    }

    #[test]
    fn rows_grow_with_the_member_count() {
        assert_eq!(
            (rows(8), rows(9), rows(24), rows(25), rows(65)),
            (1, 2, 2, 3, 4)
        );
        assert_eq!(field_height(4), 52.0);
    }

    #[test]
    fn a_layout_is_stable_and_keeps_launch_order_left_to_right() {
        let field = items(6);
        let (lead, first) = layout(&field, 720.0, field_height(6));
        let (_, again) = layout(&field, 720.0, field_height(6));
        assert_eq!(first, again, "the jitter is seeded, not random");
        assert!(first.windows(2).all(|pair| pair[0].x < pair[1].x));
        assert!(first.iter().all(|point| point.x > lead.x));
    }

    #[test]
    fn a_breath_stays_between_its_bounds() {
        let (rest, faint) = breathe(0.0, 1.6);
        let (peak, bright) = breathe(0.8, 1.6);
        assert!((rest - 0.6).abs() < 1e-4 && (faint - 0.1).abs() < 1e-4);
        assert!((peak - 1.25).abs() < 1e-4 && (bright - 0.3).abs() < 1e-4);
    }
}
