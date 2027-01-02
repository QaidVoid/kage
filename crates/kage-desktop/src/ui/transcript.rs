//! The conversation pane in the middle of the window.
//!
//! A plain row is a label; an assistant row is a `Reply` shown with
//! smudge's markdown view, so a reply reads as formatted text as it arrives.
//! A row that carries media shows its images beneath the text. The image
//! pixels arrive from smudge's loader on a later frame, so each image is
//! bound to its source rather than read once.

use std::cell::{Cell, RefCell};
use std::ops::Range;
use std::rc::Rc;
use std::time::Duration;

use kage_client::explore::{self, is_exploring};
use kage_client::tool_label::{self, ToolPhase};
use kage_client::wire::{
    ContentBlock, MessageChunk, NoticeTone, ToolCallContent, ToolCallStatus, ToolKind, TurnReason,
};
use kage_client::{Session, ToolCallItem, TranscriptItem};
use kage_core::agent_report::ReportState;
use kage_core::message::ShellRun;
use kage_core::protocol::TurnField;
use kage_core::user_text::Injected;
use serde_json::Value;
use smudge::core::element::FocusTarget;
use smudge::core::input::Handled;
use smudge::core::window::Cursor;
use smudge::image::{ImageSource, LoadState};
use smudge::markdown::MarkdownOptions;
use smudge::prelude::*;
use smudge::widgets::{ListScroll, virtual_list_keyed_with_scroll};

use super::StoreCell;
use super::brand;
use super::bridge::{AppState, TranscriptRow};
use super::detail::{self, TodoState, todos_of_call};
use super::draft::ComposerDraft;
use super::images;
use super::minimap::EntriesRef;
use super::reading::{Place, View};
use super::reply::Reply;
use super::tool_output::{self, ToolJumps};
use crate::timing::SessionTimes;

/// The markdown options kage's transcript views share. A link to a file
/// opens through `jumps`.
///
/// Footnotes render by default. Math is recognized when a resolver is
/// present. Smudge ships no TeX renderer, so a TeX expression keeps its
/// source as inline code, which is the same output the old shell gave.
pub(crate) fn markdown_options(jumps: Option<&ToolJumps>) -> MarkdownOptions {
    let jumps = jumps.cloned();
    MarkdownOptions::default()
        .math(|_tex, _style| None)
        .code_header(true)
        .link_hints(true)
        .on_link(move |target| {
            if crate::external::is_web_link(target) {
                crate::external::open_link(target);
            } else if let (Some(jumps), Some(path)) = (&jumps, linked_file(target)) {
                jumps.show_file(path);
            }
        })
}

/// The path a link to a file names, without the line it points at, or
/// `None` for a link to something else.
#[must_use]
pub fn linked_file(target: &str) -> Option<&str> {
    let mut path = target.split('#').next().unwrap_or_default();
    while let Some((head, line)) = path.rsplit_once(':') {
        if line.is_empty() || !line.bytes().all(|byte| byte.is_ascii_digit()) {
            break;
        }
        path = head;
    }
    (!path.is_empty() && !path.contains(':')).then_some(path)
}

/// Builds the transcript: the rows of the conversation.
///
/// The topbar breadcrumb is the only heading. The rows come from the
/// transcript signal, which the bridge refreshes after each store mutation.
///
/// The view scrolls to the current match whenever the bar steps, even onto
/// the row it showed last. When the matches themselves change, as a row
/// streams in or an older page lands, it scrolls only if the current match
/// is now another row, so a refresh never pulls the reader back.
#[must_use]
pub fn transcript(state: &Rc<AppState>) -> impl IntoElement + use<> {
    let stream_lines = state.stream_lines.clone();
    let no_stream = stream_lines.clone();

    column()
        .width(pct(100.0))
        .grow(1.0)
        .min_height(px(0.0))
        .padding_edges(smudge::core::style::Edges {
            top: 2.0,
            right: 0.0,
            bottom: 12.0,
            left: 0.0,
        })
        .gap(Size {
            width: 0.0,
            height: 8.0,
        })
        .child(rows_view(state))
        .child(
            centered(label(move || {
                let lines = stream_lines.get();
                lines.last().cloned().unwrap_or_default()
            }))
            .hidden(move || no_stream.with(Vec::is_empty)),
        )
}

/// The height the transcript list gives a row it has not measured yet.
const ROW_ESTIMATE: f32 = 56.0;

/// One entry of the transcript's virtual list.
#[derive(Clone)]
enum Entry {
    /// The row above the oldest loaded item while older history exists.
    /// Mounting it, which the list does as the view comes near it, asks
    /// for the page before cursor `.0`. A landed page moves the cursor,
    /// so the row mounts anew and asks again while it is still in view.
    Older(u64),
    /// Item `index` of the active session, `stable` across older pages
    /// and redrawn when `version` changes. `inside` is whether it shows
    /// under an open [`Entry::Explored`].
    Item {
        index: usize,
        stable: i64,
        row: TranscriptRow,
        version: u64,
        inside: bool,
    },
    /// The row over a run of exploring calls, which start at item `index`.
    Explored {
        index: usize,
        stable: i64,
        span: usize,
        count: usize,
        summary: String,
    },
    /// The working row at the end, shown while a run goes on.
    Working,
}

/// What decides whether a run of exploring calls shows them: the user opened
/// it, or it holds the row the cursor or the find bar is on.
#[derive(Clone)]
struct Openers {
    fold: RwSignal<detail::FoldState>,
    cursor: RwSignal<Option<usize>>,
    matches: RwSignal<Vec<usize>>,
    current: RwSignal<usize>,
}

impl Openers {
    fn is_open(&self, run: &Range<usize>) -> bool {
        let found = self
            .matches
            .with(|matches| matches.get(self.current.get()).copied());
        [self.cursor.get(), found]
            .into_iter()
            .flatten()
            .any(|index| run.contains(&index))
            | self.fold.with(|fold| fold.is_run_open(run.start))
    }
}

/// A run of two or more exploring calls that succeeded with nothing drawn
/// between them.
struct Run {
    /// From its first call to past its last.
    items: Range<usize>,
    /// How many calls it holds.
    count: usize,
    /// What they did.
    summary: String,
}

/// The runs among the items of `session` that `drawn` shows.
fn exploring_runs(session: &Session, drawn: &[usize]) -> Vec<Run> {
    let tool = |index: usize| match session.items.get(index) {
        Some(TranscriptItem::ToolCall(call))
            if call.status == ToolCallStatus::Completed && is_exploring(&call.title) =>
        {
            Some(call.title.as_str())
        }
        _ => None,
    };
    drawn
        .chunk_by(|a, b| tool(*a).is_some() && tool(*b).is_some())
        .filter(|run| run.len() > 1)
        .map(|run| Run {
            items: run[0]..run[run.len() - 1] + 1,
            count: run.len(),
            summary: explore::summary(run.iter().filter_map(|index| tool(*index))),
        })
        .collect()
}

/// What the transcript list keys an entry by: an item's place and the
/// version of its look, so a changed item draws anew.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(super) enum EntryKey {
    Older(u64),
    Item(i64, u64, bool),
    Explored(i64, usize),
    Working,
}

impl Entry {
    fn key(&self) -> EntryKey {
        match self {
            Self::Older(cursor) => EntryKey::Older(*cursor),
            Self::Item {
                stable,
                version,
                inside,
                ..
            } => EntryKey::Item(*stable, *version, *inside),
            Self::Explored { stable, count, .. } => EntryKey::Explored(*stable, *count),
            Self::Working => EntryKey::Working,
        }
    }

    /// The item the row shows, if it shows one.
    fn item(&self) -> Option<usize> {
        match self {
            Self::Item { index, .. } | Self::Explored { index, .. } => Some(*index),
            Self::Older(_) | Self::Working => None,
        }
    }
}

/// The entries of a list, compared by identity, so the memo that holds them
/// wakes its readers once per rebuild.
struct Shared<T>(Rc<[T]>);

impl<T> PartialEq for Shared<T> {
    fn eq(&self, other: &Self) -> bool {
        Rc::ptr_eq(&self.0, &other.0)
    }
}

/// The transcript of the session on screen. Every session has a list of its
/// own, which comes back to where the user left it.
fn rows_view(state: &Rc<AppState>) -> Element<Panel> {
    let active = state.active_session.clone();
    let state = Rc::clone(state);
    panel()
        .width(pct(100.0))
        .grow(1.0)
        .min_height(px(0.0))
        .child(
            for_each(
                move || vec![active.get()],
                Option::clone,
                move |session| session_rows(&state, session.as_deref()),
            )
            .column()
            .width(pct(100.0))
            .height(pct(100.0)),
        )
}

/// The rows of `session` as a virtual list that mounts only the rows near
/// its view, with the minimap over its gutter.
///
/// The list follows the end until the user scrolls up, then holds its
/// place by the row in view. Its first row, while older history exists,
/// asks for the older page as the view nears it, and the page lands above
/// the rows without moving them.
/// The find bar's current match and the row of the vim cursor are brought
/// into view through the list.
///
/// A key that scrolls moves the keyboard to the list, as the row that held it
/// may leave the view, and is gone then.
fn session_rows(state: &AppState, session: Option<&str>) -> Element<Panel> {
    let rows = &state.transcript_rows;
    let detail = &state.detail;
    let (find_matches, find_current) = (&state.find_matches, &state.find_current);
    let returning = session.and_then(|id| state.reading.place(id));
    let view = View {
        scroll: ListScroll::new(),
        following: RwSignal::new(returning.is_none()),
        returning: Rc::new(RefCell::new(returning)),
    };
    state.reading.show(view.clone());
    let geometry = super::minimap::Geometry::new(ROW_ESTIMATE, view.scroll.clone());
    let openers = Openers {
        fold: detail.fold.clone(),
        cursor: detail.cursor.clone(),
        matches: find_matches.clone(),
        current: find_current.clone(),
    };
    let entries = {
        let store = Rc::clone(&state.store);
        let rows = rows.clone();
        let versions = RefCell::new(RowVersions::default());
        let openers = openers.clone();
        Memo::new(move || {
            let data = store.borrow();
            let mut versions = versions.borrow_mut();
            let session = data.active_session();
            let times = session.and_then(|s| data.timings(&s.id));
            versions.follow(session);
            let prepended = session.map_or(0, |session| session.prepended);
            let mut list: Vec<Entry> = session
                .and_then(|session| session.older)
                .map(Entry::Older)
                .into_iter()
                .collect();
            rows.with(|rows| {
                let drawn: Vec<usize> = (0..rows.len())
                    .filter(|index| {
                        session.is_none_or(|session| !draws_nothing(session, *index, times))
                    })
                    .collect();
                let runs = session.map_or_else(Vec::new, |session| exploring_runs(session, &drawn));
                let mut runs = runs.into_iter().peekable();
                let mut open = false;
                for index in drawn {
                    while runs.next_if(|run| run.items.end <= index).is_some() {}
                    let run = runs.peek().filter(|run| run.items.contains(&index));
                    let stable = stable_place(index, prepended);
                    if let Some(run) = run
                        && run.items.start == index
                    {
                        open = openers.is_open(&run.items);
                        list.push(Entry::Explored {
                            index,
                            stable,
                            span: run.items.len(),
                            count: run.count,
                            summary: run.summary.clone(),
                        });
                    }
                    if run.is_none() || open {
                        let row = &rows[index];
                        list.push(Entry::Item {
                            index,
                            stable,
                            row: row.clone(),
                            version: session
                                .map_or(0, |session| versions.key(session, index, row, times)),
                            inside: run.is_some(),
                        });
                    }
                }
            });
            list.push(Entry::Working);
            Shared(Rc::<[Entry]>::from(list))
        })
    };
    let reveal = RwSignal::new(None::<EntryKey>);
    {
        let entries = entries.clone();
        let matches = find_matches.clone();
        let current = find_current.clone();
        let reveal = reveal.clone();
        let revealed = Cell::new(None::<EntryKey>);
        let seen = RefCell::new(Vec::<usize>::new());
        RenderEffect::new(move || {
            let (target, stepped) = matches.with(|matches| {
                let stepped = *seen.borrow() == *matches;
                if !stepped {
                    seen.replace(matches.clone());
                }
                (matches.get(current.get()).copied(), stepped)
            });
            let Some(target) = target else {
                revealed.set(None);
                return;
            };
            let Some(key) = entries.read(|entries| {
                entries.0.iter().find_map(|entry| match entry {
                    Entry::Item { index, .. } if *index == target => Some(entry.key()),
                    _ => None,
                })
            }) else {
                return;
            };
            if stepped || revealed.get() != Some(key) {
                revealed.set(Some(key));
                reveal.set(Some(key));
            }
        });
    }
    {
        let (entries, view) = (entries.clone(), view.clone());
        let (rows, cursor, reveal) = (rows.clone(), detail.cursor.clone(), reveal.clone());
        let seen = Cell::new(cursor.read(|row| *row));
        RenderEffect::new(move || {
            let row = cursor.get();
            let Some(at) = row.filter(|_| seen.replace(row) != row) else {
                return;
            };
            if rows.read(|rows| at + 1 >= rows.len()) {
                view.show_end();
                return;
            }
            let key = entries.read(|entries| {
                let mut above = entries.0.iter().rev();
                let entry = above.find(|entry| entry.item().is_some_and(|item| item <= at));
                entry.map(Entry::key)
            });
            view.returning.take();
            reveal.set(key);
        });
    }
    let build = row_builder(state, detail, openers, &geometry);
    let list = virtual_list_keyed_with_scroll(
        {
            let entries = entries.clone();
            move || entries.with(|entries| Rc::clone(&entries.0))
        },
        Entry::key,
        ROW_ESTIMATE,
        build,
        Some(reveal),
        &view.scroll,
    )
    .follow_end(view.following.clone())
    .width(pct(100.0))
    .height(pct(100.0));
    let list = geometry.track_view(list);
    let places = Memo::new(move || {
        EntriesRef(entries.with(|entries| {
            let rows = entries.0.iter().map(|entry| (entry.key(), entry.item()));
            rows.collect()
        }))
    });
    keep_place(state, session, &places, &geometry, &view);
    let focus = FocusTarget::default();
    let map = super::minimap::minimap(
        &geometry,
        places,
        &state.store,
        state.engine_tick.clone(),
        view.following.clone(),
    );
    panel()
        .width(pct(100.0))
        .grow(1.0)
        .min_height(px(0.0))
        .focus_target(&focus)
        .on_key(move |event| {
            let handled = view.key(event);
            if handled == Handled::Yes {
                focus.request_focus(None);
            }
            handled
        })
        .child(list)
        .child(map)
}

/// Brings the list of `session` back to the place `view` returns to, and
/// keeps where it is from then on.
///
/// The row of the place is brought to the top of the view first. How far
/// the view is into it counts only once the list knows the row's height,
/// which is the frame after the row lays out.
fn keep_place(
    state: &AppState,
    session: Option<&str>,
    rows: &Memo<EntriesRef>,
    geometry: &super::minimap::Geometry,
    view: &View,
) {
    let Some(id) = session.map(str::to_owned) else {
        return;
    };
    {
        let (rows, geometry, view) = (rows.clone(), geometry.clone(), view.clone());
        let (store, id) = (Rc::clone(&state.store), id.clone());
        RenderEffect::new(move || {
            let Some(place) = view.returning.borrow().clone() else {
                return;
            };
            rows.with(|rows| {
                let data = store.borrow();
                let session = data.active_session().filter(|session| session.id == id);
                let Some(session) = session.filter(|it| !it.items.is_empty()) else {
                    return;
                };
                let row = place
                    .index(session)
                    .and_then(|index| geometry.row_of(&rows.0, index));
                match row {
                    Some((top, false)) => view.scroll.seek(top),
                    Some((top, true)) => {
                        view.returning.take();
                        let scroll = view.scroll.clone();
                        smudge::core::timer::after(Duration::ZERO, move || {
                            scroll.seek(top + place.hidden);
                        });
                    }
                    None if place.is_older(session) => view.scroll.seek(0.0),
                    None => view.show_end(),
                }
            });
        });
    }
    {
        let (rows, geometry, view) = (rows.clone(), geometry.clone(), view.clone());
        let store = Rc::clone(&state.store);
        let reading = state.reading.clone();
        RenderEffect::new(move || {
            let (offset, follows) = (view.scroll.offset(), view.following.get());
            rows.with(|rows| {
                geometry.prune(&rows.0);
                let data = store.borrow();
                let session = data.active_session().filter(|session| session.id == id);
                let Some(session) = session.filter(|it| !it.items.is_empty()) else {
                    return;
                };
                if view.returning.borrow().is_some() {
                    return;
                }
                let top = (!follows).then(|| geometry.item_at(&rows.0, offset));
                let place = top
                    .flatten()
                    .map(|(index, hidden)| Place::of(session, index, hidden));
                reading.keep(&id, place);
            });
        });
    }
}

/// Item `index`'s place in the load, which stays the same when `prepended`
/// grows by the items an older page put before it.
fn stable_place(index: usize, prepended: usize) -> i64 {
    let index = i64::try_from(index).unwrap_or(i64::MAX);
    index.saturating_sub(i64::try_from(prepended).unwrap_or(i64::MAX))
}

/// The row above the oldest loaded item. It asks for the older page on
/// the frame after it mounts, outside the list's build.
fn older_row(store: &Rc<StoreCell>) -> impl IntoElement + use<> {
    let store = Rc::clone(store);
    smudge::core::timer::after(Duration::ZERO, move || store.borrow_mut().load_older());
    label("Loading earlier messages")
        .font_size(12.0)
        .text_color(ColorToken::TEXT_MUTED)
        .padding_xy(Size::new(0.0, 8.0))
}

/// `child` as one row of the transcript list: in the centered column, as
/// wide as the content measure allows, with the gap under it.
fn list_row(child: impl IntoElement) -> Element<Panel> {
    column()
        .width(pct(100.0))
        .padding_edges(smudge::core::style::Edges {
            top: 0.0,
            right: 12.0,
            bottom: 6.0,
            left: 12.0,
        })
        .align_items(Align::Center)
        .child(
            column()
                .width(pct(100.0))
                .max_width(px(super::bridge::CONTENT_W))
                .child(child),
        )
}

/// The builder the transcript list mounts each entry with.
fn row_builder(
    state: &AppState,
    detail: &detail::DetailState,
    openers: Openers,
    geometry: &super::minimap::Geometry,
) -> impl Fn(&Entry) -> AnyElement + use<> {
    let store = Rc::clone(&state.store);
    let rows_signal = state.transcript_rows.clone();
    let detail = detail.clone();
    let matches = openers.matches.clone();
    let current = openers.current.clone();
    let actions = UserActions {
        store: Rc::clone(&state.store),
        draft: state.draft.clone(),
        prompt: state.composer_focus.clone(),
        rewind_open: state.rewind_dialog_open.clone(),
        rewind_index: state.rewind_index.clone(),
        fold: detail.fold.clone(),
    };
    let jumps = ToolJumps {
        store: Rc::clone(&state.store),
        open: state.workbench_open.clone(),
        tab: state.workbench_tab.clone(),
        selected: state.workbench_selected.clone(),
    };
    let geometry = geometry.clone();
    let tick = state.engine_tick.clone();
    let prepended = Rc::clone(&state.transcript_prepended);
    move |entry: &Entry| match entry {
        Entry::Older(_) => geometry
            .track_row(entry.key(), list_row(older_row(&store)))
            .into_any(),
        Entry::Working => geometry
            .track_row(entry.key(), list_row(working_row(&store, tick.clone())))
            .into_any(),
        Entry::Explored {
            stable,
            span,
            summary,
            ..
        } => {
            let (place, span) = (*stable, *span);
            let prepended = Rc::clone(&prepended);
            let run = move || {
                let first = item_index(place, prepended.get());
                first..first + span
            };
            let row = list_row(explored_row(summary, run, &openers));
            geometry.track_row(entry.key(), row).into_any()
        }
        Entry::Item {
            stable,
            row: item,
            inside,
            ..
        } => {
            let place = *stable;
            let indent = if *inside { RUN_INDENT } else { 0.0 };
            let index_now = {
                let rows = rows_signal.clone();
                let prepended = Rc::clone(&prepended);
                let store = Rc::clone(&store);
                move || {
                    rows.with(|_| ());
                    let index = item_index(place, prepended.get());
                    (index, detail::has_row(&store.borrow(), index))
                }
            };
            let build = {
                let store = Rc::clone(&store);
                let rows_signal = rows_signal.clone();
                let detail = detail.clone();
                let matches = matches.clone();
                let current = current.clone();
                let actions = actions.clone();
                let jumps = jumps.clone();
                let item = item.clone();
                move |(index, _): (usize, bool)| {
                    item_row(
                        index,
                        &item,
                        &store,
                        &rows_signal,
                        &detail,
                        &matches,
                        &current,
                        &actions,
                        &jumps,
                    )
                }
            };
            geometry
                .track_row(
                    entry.key(),
                    list_row(
                        column()
                            .width(pct(100.0))
                            .padding_edges(smudge::core::style::Edges {
                                top: 0.0,
                                right: 0.0,
                                bottom: 0.0,
                                left: indent,
                            })
                            .child(
                                for_each(move || vec![index_now()], |place| *place, build)
                                    .column()
                                    .width(pct(100.0)),
                            ),
                    ),
                )
                .into_any()
        }
    }
}

/// How far the calls of an open run sit in from the row over them.
const RUN_INDENT: f32 = 22.0;

/// How far a row's body sits in from the list, past the cursor rail and the
/// gap after it.
const RAIL_INSET: f32 = 10.0;

/// The row over the exploring calls at `run`, which it shows and hides.
fn explored_row(
    summary: &str,
    run: impl Fn() -> Range<usize> + Clone + 'static,
    openers: &Openers,
) -> Element<Panel> {
    let title = format!("Explored {summary}");
    let open = {
        let (openers, run) = (openers.clone(), run.clone());
        move || openers.is_open(&run())
    };
    let fold = openers.fold.clone();
    let head = row_head(RowHead {
        lead: tool_icon("search", ColorToken::TEXT_MUTED).into_any(),
        verb: title.clone(),
        target: None,
        meta: Vec::new(),
        open: Some(Rc::new(open)),
    })
    .activate_on_keys()
    .accessible_label(title)
    .on_press(move || fold.update(|fold| fold.toggle_run(run().start)));
    column()
        .width(pct(100.0))
        .padding_edges(smudge::core::style::Edges {
            top: 0.0,
            right: 0.0,
            bottom: 0.0,
            left: RAIL_INSET,
        })
        .child(head)
}

/// Item `index`'s place in the session, from its `place` in the load and
/// the items `prepended` older pages put before it.
fn item_index(place: i64, prepended: usize) -> usize {
    usize::try_from(place.saturating_add(i64::try_from(prepended).unwrap_or(i64::MAX)))
        .unwrap_or(usize::MAX)
}

/// One transcript item's row content for item `index`: its detail row or
/// its body with any media, the find tint and the vim cursor rail.
///
/// A mounted row keeps its key while an older page lands before it, so the
/// list rebuilds this content under it whenever the item's index moves,
/// and every action and fold inside names the item at its index now.
#[expect(
    clippy::too_many_arguments,
    reason = "the row reads every transcript handle the list builder holds"
)]
fn item_row(
    index: usize,
    item: &TranscriptRow,
    store: &Rc<StoreCell>,
    rows_signal: &RwSignal<Vec<TranscriptRow>>,
    detail: &detail::DetailState,
    matches: &RwSignal<Vec<usize>>,
    current: &RwSignal<usize>,
    actions: &UserActions,
    jumps: &ToolJumps,
) -> AnyElement {
    let tint = {
        let matches = matches.clone();
        let current = current.clone();
        move || {
            matches.with(|matches| {
                if super::find::is_current(matches, current.get(), index) {
                    super::kage_palette::KAGE_ACCENT_SOFT.into()
                } else if super::find::is_match(matches, index) {
                    ColorToken::SURFACE_HOVER.into()
                } else {
                    Color::TRANSPARENT.into()
                }
            })
        }
    };
    if let Some(detail_row) = detail::row_for_item(store, rows_signal, detail, index) {
        return panel()
            .width(pct(100.0))
            .background(tint)
            .child(detail_row)
            .into_any();
    }
    let data = store.borrow();
    let media = media_entries(&data, index);
    let media_only = is_media_item(&data, index);
    let session = data.active_session();
    let times = session.and_then(|session| data.timings(&session.id));
    let mut body = column().grow(1.0).min_width(px(0.0)).gap(Size {
        width: 0.0,
        height: 6.0,
    });
    if !media_only {
        if let Some(session) = session.filter(|session| index < session.items.len()) {
            body = body.child(row_body(
                session,
                item,
                times,
                index,
                Some(actions),
                &actions.fold,
                Some(jumps),
            ));
        } else {
            body = body.children(match item {
                TranscriptRow::Plain | TranscriptRow::Thought(_) => None,
                TranscriptRow::Markdown(reply) => Some(
                    panel()
                        .width(pct(100.0))
                        .column()
                        .child(reply.view(Some(jumps))),
                ),
            });
        }
    }
    for (mime, data) in media {
        body = body.child(media_view(mime, data, Justify::Start));
    }
    let marked = row()
        .width(pct(100.0))
        .gap(Size {
            width: 4.0,
            height: 0.0,
        })
        .align_items(Align::Start)
        .child(detail::cursor_rail(detail.cursor.clone(), index))
        .child(body);
    panel()
        .width(pct(100.0))
        .background(tint)
        .child(marked)
        .into_any()
}

/// The row at the end of the transcript while a run goes on with nothing
/// on screen moving: the working cat and what the run is doing.
fn working_row(store: &Rc<StoreCell>, tick: RwSignal<u64>) -> impl IntoElement + use<> {
    let store = Rc::clone(store);
    for_each(
        move || {
            tick.get();
            let data = store.borrow();
            data.active_session()
                .and_then(working_label)
                .into_iter()
                .collect::<Vec<_>>()
        },
        |caption| *caption,
        |caption| {
            row()
                .width(pct(100.0))
                .max_width(px(super::bridge::CONTENT_W))
                .height(px(HEAD_H + 6.0))
                .padding_edges(smudge::core::style::Edges {
                    top: 6.0,
                    right: 0.0,
                    bottom: 0.0,
                    left: detail::RAIL_W + 4.0,
                })
                .gap(Size {
                    width: 8.0,
                    height: 0.0,
                })
                .align_items(Align::Center)
                .accessible_label(caption)
                .child(brand::working_mark(14.0))
                .child(
                    label(caption)
                        .font_size(13.0)
                        .text_color(ColorToken::TEXT_MUTED),
                )
        },
    )
    .column()
    .width(pct(100.0))
    .align_items(Align::Center)
}

/// What the working row says, or `None` while nothing runs, an ask waits
/// on the user, or the newest item already shows the run moving: text or
/// a thought streams in, or a call runs.
fn working_label(session: &Session) -> Option<&'static str> {
    if !(session.in_flight() || session.compacting) || !session.permissions.is_empty() {
        return None;
    }
    let moving = match session.items.last() {
        Some(TranscriptItem::Assistant { .. } | TranscriptItem::Thinking { .. }) => {
            session.in_flight()
        }
        Some(TranscriptItem::ToolCall(call)) => is_running(call),
        _ => false,
    };
    if moving {
        None
    } else if session.compacting {
        Some("Compacting")
    } else {
        Some("Working")
    }
}

/// Whether `call` has not finished yet.
fn is_running(call: &ToolCallItem) -> bool {
    matches!(
        call.status,
        ToolCallStatus::Pending | ToolCallStatus::InProgress
    )
}

/// `child` in the transcript's centered column, as wide as the content
/// measure allows, with the pane's side gutters.
fn centered(child: impl IntoElement) -> Element<Panel> {
    column()
        .width(pct(100.0))
        .padding_xy(Size {
            width: 12.0,
            height: 0.0,
        })
        .align_items(Align::Center)
        .child(
            column()
                .width(pct(100.0))
                .max_width(px(super::bridge::CONTENT_W))
                .child(child),
        )
}

/// The version each row was last drawn in. They move with the rows when an
/// older page lands before them, so a row keeps its key and the list keeps
/// its place.
#[derive(Default)]
struct RowVersions {
    session: Option<String>,
    items: Vec<Option<(RowShape, u64)>>,
    prepended: usize,
    next: u64,
}

impl RowVersions {
    /// Goes on with `session`, and returns how many items older pages put
    /// before those it knows.
    fn follow(&mut self, session: Option<&Session>) -> usize {
        let id = session.map(|session| session.id.as_str());
        let prepended = session.map_or(0, |session| session.prepended);
        if self.session.as_deref() != id || prepended < self.prepended {
            self.session = id.map(str::to_owned);
            self.items.clear();
            self.prepended = 0;
        }
        let landed = prepended - self.prepended;
        self.items
            .splice(0..0, std::iter::repeat_with(|| None).take(landed));
        self.prepended = prepended;
        self.items
            .truncate(session.map_or(0, |session| session.items.len()));
        landed
    }

    fn key(
        &mut self,
        session: &Session,
        index: usize,
        row: &TranscriptRow,
        times: Option<&SessionTimes>,
    ) -> u64 {
        let Some(item) = session.items.get(index) else {
            return 0;
        };
        let shape = match (row, item) {
            (TranscriptRow::Markdown(source), _) => RowShape::Markdown(Rc::clone(source)),
            (TranscriptRow::Thought(text), _) => RowShape::Thought(Rc::clone(text)),
            (TranscriptRow::Plain, TranscriptItem::Thinking { took_ms, .. }) => RowShape::Item(
                session.items.revision(index),
                Some(thinking_duration(*took_ms, times, index)),
            ),
            (TranscriptRow::Plain, _) => RowShape::Item(session.items.revision(index), None),
        };
        if let Some(Some((shown, key))) = self.items.get(index)
            && shown.same(&shape)
        {
            return *key;
        }
        self.next += 1;
        let entry = Some((shape, self.next));
        if let Some(slot) = self.items.get_mut(index) {
            *slot = entry;
        } else {
            self.items.resize_with(index, || None);
            self.items.push(entry);
        }
        self.next
    }
}

/// A plain row captures its item at mount, in the revision held here, and a
/// finished thought the time it took. A Markdown row and a live thought
/// follow their source.
enum RowShape {
    Item(Option<u64>, Option<Duration>),
    Markdown(Rc<Reply>),
    Thought(Rc<RwSignal<String>>),
}

impl RowShape {
    /// Whether a row in this shape shows all that one in `next` would.
    fn same(&self, next: &Self) -> bool {
        match (self, next) {
            (Self::Item(shown, took), Self::Item(next, next_took)) => {
                shown == next && took == next_took
            }
            (Self::Markdown(shown), Self::Markdown(next)) => Rc::ptr_eq(shown, next),
            (Self::Thought(shown), Self::Thought(next)) => Rc::ptr_eq(shown, next),
            _ => false,
        }
    }
}

/// The handles a user turn's action strip edits, forks and rewinds through.
#[derive(Clone)]
struct UserActions {
    store: Rc<StoreCell>,
    draft: ComposerDraft,
    prompt: smudge::core::element::FocusTarget,
    rewind_open: RwSignal<bool>,
    rewind_index: RwSignal<usize>,
    /// The rows' fold state, shared with the detail rows.
    fold: RwSignal<detail::FoldState>,
}

/// The body of one transcript item, in the shape its kind calls for.
///
/// A user turn is a right-aligned bubble, a tool call a compact card with
/// its metadata chips, a thought a muted block, and a turn end the small
/// timestamp footer the store timed. Assistant text keeps the markdown
/// view. A media item draws nothing here because its pixels follow.
fn row_body(
    session: &Session,
    row: &TranscriptRow,
    times: Option<&SessionTimes>,
    index: usize,
    actions: Option<&UserActions>,
    fold: &RwSignal<detail::FoldState>,
    jumps: Option<&ToolJumps>,
) -> AnyElement {
    match &session.items[index] {
        TranscriptItem::User { content, steered } => {
            let text = user_bubble_text(content);
            let hovered = RwSignal::new(false);
            let mut body = column().width(pct(100.0));
            if !text.is_empty() {
                body = body.child(user_bubble(text.clone(), *steered));
            }
            for image in content {
                if let ContentBlock::Image(image) = image {
                    body = body.child(
                        panel()
                            .row()
                            .width(pct(100.0))
                            .padding_xy(Size {
                                width: 0.0,
                                height: 2.0,
                            })
                            .justify_content(Justify::End)
                            .child(media_view(&image.mime_type, &image.data, Justify::End)),
                    );
                }
            }
            if let Some(actions) = actions {
                body = body
                    .on_hover({
                        let hovered = hovered.clone();
                        move |over| hovered.set(over)
                    })
                    .child(user_action_strip(&text, index, actions, hovered));
            }
            body.child(panel().height(px(14.0))).into_any()
        }
        TranscriptItem::Injected(part) => injected_row(part, index, fold, jumps),
        TranscriptItem::Assistant { .. } => match row {
            TranscriptRow::Markdown(reply) => answer(reply, jumps),
            _ => column().into_any(),
        },
        TranscriptItem::Thinking { text, took_ms } => match row {
            TranscriptRow::Thought(text) => live_thought(text, index, fold),
            _ => thinking_row(
                Some(thinking_duration(*took_ms, times, index)),
                (!text.trim().is_empty()).then(|| RwSignal::new(text.clone())),
                index,
                fold,
            ),
        },
        TranscriptItem::ToolCall(call) => tool_card(
            call,
            times.and_then(|times| times.tool(index)),
            index,
            fold,
            jumps,
        ),
        TranscriptItem::TurnEnd {
            reason,
            at,
            took_ms,
            fields,
            ..
        } => {
            // A tool-call boundary is not the end of the user's turn, so it
            // shows nothing. The run end carries the timestamp footer.
            if *reason == Some(TurnReason::ToolCalls) {
                return column().into_any();
            }
            let end = times.and_then(|times| times.run_end(index));
            let (at, took) = match end {
                Some(end) => (Some(end.at), Some(end.took)),
                None => (*at, took_ms.map(Duration::from_millis)),
            };
            match turn_footer_label(at, took, fields) {
                Some(text) => label(text)
                    .font_size(11.0)
                    .font_family(FontFamily::Monospace)
                    .text_color(super::kage_palette::KAGE_FAINT)
                    .padding_edges(smudge::core::style::Edges {
                        top: 4.0,
                        right: 0.0,
                        bottom: 0.0,
                        left: 0.0,
                    })
                    .into_any(),
                None => column().into_any(),
            }
        }
        TranscriptItem::Notice { tone, text } => notice_row(*tone, text),
        TranscriptItem::Compaction {
            kept,
            before,
            after,
            summarized,
            ..
        } => compaction_row(*kept, *before, *after, *summarized),
        TranscriptItem::Decision {
            subject,
            label,
            allowed,
            feedback,
        } => decision_row(subject, label, *allowed, feedback.as_deref()),
        TranscriptItem::Media { .. } => column().into_any(),
        TranscriptItem::Plan { .. } => match row {
            TranscriptRow::Markdown(reply) => panel().child(reply.view(jumps)).into_any(),
            _ => column().into_any(),
        },
    }
}

/// Whether item `index` draws nothing: a turn end at a tool-call boundary
/// or with no timing to show, or a plan update its todo call already
/// drew. The list leaves such items out, so they take no space.
fn draws_nothing(session: &Session, index: usize, times: Option<&SessionTimes>) -> bool {
    match session.items.get(index) {
        Some(TranscriptItem::TurnEnd {
            reason,
            at,
            took_ms,
            fields,
            ..
        }) => {
            if *reason == Some(TurnReason::ToolCalls) {
                return true;
            }
            let end = times.and_then(|times| times.run_end(index));
            let took = end
                .map(|end| end.took)
                .or_else(|| took_ms.map(Duration::from_millis));
            let at = end.map(|end| end.at).or(*at);
            turn_footer_label(at, took, fields).is_none()
        }
        Some(TranscriptItem::Plan { .. }) => detail::plan_comes_from_todo_tool(session, index),
        _ => false,
    }
}

/// The text of a user turn: its text blocks, one per line.
#[must_use]
pub fn user_bubble_text(content: &[ContentBlock]) -> String {
    content
        .iter()
        .filter_map(ContentBlock::as_text)
        .collect::<Vec<_>>()
        .join("\n")
}

/// What a prompt says in one line of a list: its text, or how many images it
/// has when it has no text.
pub(super) fn prompt_line(content: &[ContentBlock]) -> String {
    let text = user_bubble_text(content);
    if !text.trim().is_empty() {
        return text.split_whitespace().collect::<Vec<_>>().join(" ");
    }
    let images = content
        .iter()
        .filter(|block| matches!(block, ContentBlock::Image(_)))
        .count();
    match images {
        0 => String::new(),
        1 => "1 image".to_owned(),
        _ => format!("{images} images"),
    }
}

/// The tint behind a user bubble.
pub const USER_BUBBLE_BACKGROUND: ColorToken = super::kage_palette::KAGE_BUBBLE;

/// The side a user bubble sits on.
#[must_use]
pub fn user_bubble_align() -> Align {
    Align::End
}

/// The room above a user turn, which sets it apart from the row that ended
/// the turn before, whatever that is.
const USER_GAP: f32 = 8.0;

/// A user turn as a right-aligned rounded bubble on a tint.
fn user_bubble(text: String, steered: bool) -> AnyElement {
    let mut bubble = panel()
        .max_width(pct(85.0))
        .padding_xy(Size {
            width: 14.0,
            height: 9.0,
        })
        .background(if steered {
            ColorToken::SURFACE
        } else {
            USER_BUBBLE_BACKGROUND
        })
        .corner_radius(12.0)
        .child(selectable_text(text));
    if steered {
        bubble = bubble.border(1.0).border_color(ColorToken::BORDER);
    }
    row()
        .width(pct(100.0))
        .padding_edges(smudge::core::style::Edges {
            top: USER_GAP,
            right: 0.0,
            bottom: 0.0,
            left: 0.0,
        })
        .justify_content(Justify::End)
        .child(bubble)
        .into_any()
}

/// `text` as one selectable block, so a drag over it selects and copy
/// takes it.
fn selectable_text(text: String) -> Element<Panel> {
    super::controls::ends_selection(move || {
        let (copied, text) = (text.clone(), text.clone());
        selection_scope(
            || Rc::from([0_u8]),
            move |_| copied.clone(),
            move || {
                super::controls::breaking_text(text.clone())
                    .text_color(ColorToken::TEXT)
                    .selectable(0_u8)
            },
        )
    })
}

/// The labels of the user message action strip, in the order they draw.
#[must_use]
pub fn user_action_labels() -> Vec<&'static str> {
    vec![
        "Copy",
        "Edit and resend",
        "Fork from here",
        "Rewind to here",
    ]
}

/// The side of a user row's action button, in logical pixels.
const USER_ACTION: f32 = 24.0;

/// One icon button in a user row's strip, named by its tooltip.
fn action_button(
    glyph: &'static str,
    tip: &'static str,
    on_press: impl Fn() + 'static,
) -> Element<Panel> {
    action_frame(tip, move || tip, on_press).child(super::controls::icon(glyph, 13.0, || {
        super::kage_palette::KAGE_MUTED
    }))
}

/// How long a copy button shows its check mark.
const COPIED_FOR: Duration = Duration::from_millis(1500);

/// A button that copies `text` and shows a check mark for a moment.
fn copy_button(text: impl Fn() -> String + 'static) -> Element<Panel> {
    let copied = RwSignal::new(false);
    let (tip, mark) = (copied.clone(), copied.clone());
    action_frame(
        "Copy",
        move || if tip.get() { "Copied" } else { "Copy" },
        move || {
            let text = text();
            smudge::core::clipboard::with(move |clipboard| clipboard.set(text));
            copied.set(true);
            let copied = copied.clone();
            smudge::core::timer::after(COPIED_FOR, move || copied.set(false));
        },
    )
    .child(for_each(
        move || vec![mark.get()],
        |done| *done,
        |done| {
            if done {
                super::controls::icon("check", 13.0, || super::kage_palette::KAGE_OK).into_any()
            } else {
                super::controls::icon("copy", 13.0, || super::kage_palette::KAGE_MUTED).into_any()
            }
        },
    ))
}

/// An answer, with a copy button in its corner while the pointer is over
/// it.
fn answer(reply: &Rc<super::reply::Reply>, jumps: Option<&ToolJumps>) -> AnyElement {
    let over = RwSignal::new(false);
    let (shown, copied) = (over.clone(), Rc::clone(reply));
    panel()
        .width(pct(100.0))
        .column()
        .padding_xy(PROSE_PAD)
        .on_hover(move |inside| over.set(inside))
        .child(reply.view(jumps))
        .child(
            show(
                move || shown.get(),
                move || {
                    let reply = Rc::clone(&copied);
                    copy_button(move || reply.text())
                        .background(super::kage_palette::KAGE_RAISED)
                        .border(1.0)
                        .border_color(super::kage_palette::KAGE_LINE)
                },
            )
            .absolute()
            .inset(smudge::core::style::Edges {
                top: px(-12.0),
                right: px(0.0),
                bottom: Length::Auto,
                left: Length::Auto,
            }),
        )
        .into_any()
}

/// The frame of an icon button: a square named `name` with a tooltip.
fn action_frame(
    name: &'static str,
    tip: impl Fn() -> &'static str + 'static,
    on_press: impl Fn() + 'static,
) -> Element<Panel> {
    let tip = Rc::new(tip);
    panel()
        .width(px(USER_ACTION))
        .height(px(USER_ACTION))
        .align_items(Align::Center)
        .justify_content(Justify::Center)
        .corner_radius(6.0)
        .hover(|patch| patch.background(super::kage_palette::KAGE_FILL_HOVER))
        .role(smudge::core::semantics::Role::Button)
        .activate_on_keys()
        .accessible_label(name)
        .accessible_description({
            let tip = Rc::clone(&tip);
            move || tip().to_owned()
        })
        .tooltip(move || action_tip(tip()))
        .cursor(Cursor::Pointer)
        .on_press(on_press)
}

/// The tooltip chip under an action button or a minimap mark.
pub(super) fn action_tip(tip: &str) -> Element<Panel> {
    panel()
        .padding_xy(Size {
            width: 8.0,
            height: 4.0,
        })
        .background(super::kage_palette::KAGE_RAISED)
        .border(1.0)
        .border_color(super::kage_palette::KAGE_LINE)
        .corner_radius(6.0)
        .child(
            label(tip.to_owned())
                .font_size(11.0)
                .text_color(ColorToken::TEXT),
        )
}

/// The strip under a user bubble: Copy, Edit, Fork and Rewind as icon
/// buttons, shown while the pointer rests anywhere on the row.
///
/// The strip keeps its height while hidden, so the buttons appearing never
/// move the transcript. Copy reaches smudge's app clipboard through
/// `clipboard::with`, which is a no-op when no app owns the running code,
/// so the button is honest on a headless frame too.
fn user_action_strip(
    text: &str,
    index: usize,
    actions: &UserActions,
    hovered: RwSignal<bool>,
) -> AnyElement {
    let copy_text = text.to_owned();
    let editing = actions.clone();
    let fork_store = Rc::clone(&actions.store);
    let rewind_store = Rc::clone(&actions.store);
    let rewind_set_index = actions.rewind_index.clone();
    let rewind_set_open = actions.rewind_open.clone();

    row()
        .width(pct(100.0))
        .height(px(USER_ACTION + 4.0))
        .padding_edges(smudge::core::style::Edges {
            top: 4.0,
            right: 0.0,
            bottom: 0.0,
            left: 0.0,
        })
        .justify_content(Justify::End)
        .child(show(
            move || hovered.get(),
            move || {
                let value = copy_text.clone();
                let copy = copy_button(move || value.clone());
                let editing = editing.clone();
                let edit = action_button("pencil", "Edit and resend", move || {
                    let held = editing.draft.typed(&editing.store.borrow());
                    let text = editing.store.borrow_mut().edit_prompt(index, held);
                    if let Some(text) = text {
                        editing.draft.replace(text);
                        editing.prompt.request_focus(None);
                    }
                });
                let fork_store = Rc::clone(&fork_store);
                let fork = action_button("git-fork", "Fork from here", move || {
                    fork_store.borrow_mut().fork(Some(index));
                });
                let rewind_set_index = rewind_set_index.clone();
                let rewind_set_open = rewind_set_open.clone();
                let rewind_store = Rc::clone(&rewind_store);
                let rewind = action_button("undo-2", "Rewind to here", move || {
                    rewind_store.borrow_mut().ask_rewind(index);
                    rewind_set_index.set(index);
                    rewind_set_open.set(true);
                });
                row()
                    .gap(Size {
                        width: 2.0,
                        height: 0.0,
                    })
                    .child(copy)
                    .child(edit)
                    .child(fork)
                    .child(rewind)
                    .into_any()
            },
        ))
        .into_any()
}

/// The title a tool card shows: the verb and the thing it acted on.
#[must_use]
pub fn tool_card_title(call: &ToolCallItem) -> String {
    let (verb, target) = tool_title_parts(call);
    if target.is_empty() {
        verb
    } else {
        format!("{verb} {target}")
    }
}

/// How far `call` got. One that waits for its turn or for an approval has
/// not run yet.
fn phase_of(call: &ToolCallItem) -> ToolPhase {
    match call.status {
        ToolCallStatus::Pending => ToolPhase::Queued,
        ToolCallStatus::InProgress => ToolPhase::Running,
        ToolCallStatus::Failed => ToolPhase::Failed,
        ToolCallStatus::Completed | ToolCallStatus::Unknown => ToolPhase::Done,
    }
}

/// The verb and target of a tool row, so the verb can use the paragraph's
/// regular weight and the target a muted color, as the egui shell does.
#[must_use]
pub fn tool_title_parts(call: &ToolCallItem) -> (String, String) {
    let title = call.title.trim();
    let target = tool_target(call);
    let phase = phase_of(call);
    let open = matches!(phase, ToolPhase::Queued | ToolPhase::Running);
    let ran = phase == ToolPhase::Failed && super::workbench::exit_code(call).is_some();
    let verb = match title {
        "read" | "edit" | "write" | "shell" | "grep" | "find" | "ls" | "web_fetch" => {
            tool_label::describe(title, call.input.as_ref().unwrap_or(&Value::Null))
                .verb_for(phase, ran)
        }
        "web_search" if open => return ("Searching the web".to_owned(), String::new()),
        "web_search" => return ("Searched the web".to_owned(), String::new()),
        "todo_list" if open => return ("Updating todos".to_owned(), String::new()),
        "todo_list" => return ("Updated todos".to_owned(), String::new()),
        "ask_user_question" => return asked_parts(call, open),
        "" => return ("Tool call".to_owned(), String::new()),
        other if other.contains('.') && !other.contains(' ') => {
            let verb = if open { "Calling" } else { "Called" };
            return (format!("{verb} {other}"), target);
        }
        other => return (capitalize(other), target),
    };
    (verb.to_owned(), target)
}

/// How many questions the agent asks at once, and the first one. They are
/// `open` until the user answered them.
fn asked_parts(call: &ToolCallItem, open: bool) -> (String, String) {
    let questions = call
        .input
        .as_ref()
        .and_then(|input| input.get("questions"))
        .and_then(Value::as_array)
        .map_or(&[][..], Vec::as_slice);
    let first = questions
        .first()
        .and_then(|asked| asked.get("question"))
        .and_then(Value::as_str)
        .unwrap_or_default();
    let verb = if open { "Asking" } else { "Asked" };
    let verb = match questions.len() {
        0 | 1 => format!("{verb} a question"),
        many => format!("{verb} {many} questions"),
    };
    (verb, truncate(first, 80))
}

/// The one-line subtitle under a tool card's title, when the call has one.
/// The first line of a listing or of the user's answers says nothing about
/// the call, so those go without.
#[must_use]
pub fn tool_card_subtitle(call: &ToolCallItem) -> String {
    if matches!(
        call.title.as_str(),
        "read" | "edit" | "write" | "todo_list" | "ls" | "ask_user_question"
    ) {
        return String::new();
    }
    if let Some(input) = call.input.as_ref() {
        if let Some(description) = input.get("description").and_then(Value::as_str) {
            return truncate(description, 80);
        }
        if call.title == "shell" && input.get("command").is_some() {
            return truncate(&super::tool_output::shell_run(call).command, 80);
        }
    }
    let text = call.text();
    let first = text
        .lines()
        .map(str::trim)
        .find(|line| !line.is_empty())
        .unwrap_or_default();
    truncate(first, 80)
}

/// One item of a row head's meta cluster, at the head's right edge.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Meta {
    /// A rounded mono chip on a tint, such as a line count or todo
    /// progress.
    Chip(String),
    /// Quiet mono text, such as a duration.
    Faint(String),
    /// A chip in the success tint, such as a finished todo list.
    Good(String),
}

/// The meta cluster a tool row carries: line counts and todo progress as
/// chips, then the measured duration as faint text.
#[must_use]
pub fn meta_chips(call: &ToolCallItem, took: Option<Duration>) -> Vec<Meta> {
    let mut chips = Vec::new();
    if call.title == "todo_list" {
        if let Some(todos) = todos_of_call(call) {
            let done = todos
                .iter()
                .filter(|todo| todo.state == TodoState::Done)
                .count();
            chips.push(Meta::Chip(format!("{done}/{}", todos.len())));
        }
    } else if call.title == "read" && call.status != ToolCallStatus::Failed {
        let lines = || {
            let lines = call_line_count(call)?;
            Some(format!("{lines} line{}", if lines == 1 { "" } else { "s" }))
        };
        chips.extend(part_read(&call.text()).or_else(lines).map(Meta::Chip));
    }
    let over = matches!(
        call.status,
        ToolCallStatus::Completed | ToolCallStatus::Failed
    );
    let told = call.took_ms.filter(|_| over).map(Duration::from_millis);
    let took = took.or(told);
    if let Some(took) = took {
        chips.push(Meta::Faint(crate::clock::span(took)));
    }
    chips
}

/// The sentence a thinking row leads with.
///
/// A finished thought reads as a whole second even when the measured span
/// was shorter, the way the reference client rounds it up. A live thought
/// with no measurement still reads as `Thinking`.
#[must_use]
pub fn thinking_label(took: Option<Duration>) -> String {
    match took {
        Some(took) => format!(
            "Thought for {}",
            crate::clock::duration(took.as_secs().max(1) as i64)
        ),
        None => "Thinking".to_owned(),
    }
}

/// The footer under a finished turn: the wall clock, how long it ran and
/// what packages tell about it.
#[must_use]
pub fn turn_footer_label(
    at: Option<i64>,
    took: Option<Duration>,
    fields: &[TurnField],
) -> Option<String> {
    let took = crate::clock::span(took?);
    let parts: Vec<String> = at
        .map(crate::clock::time_of_day)
        .into_iter()
        .chain([took])
        .chain(fields.iter().map(|field| field.text.clone()))
        .collect();
    Some(parts.join(" \u{b7} "))
}

/// A 14px Lucide icon tinted with a theme token, held in a fixed box.
fn tool_icon(name: &'static str, tint: ColorToken) -> impl IntoElement {
    let source: Rc<RefCell<Option<smudge::image::ImageSource>>> = Rc::new(RefCell::new(None));
    let make = {
        let source = Rc::clone(&source);
        move || {
            let mut slot = source.borrow_mut();
            let image_source = slot.get_or_insert_with(|| brand::icon_image(name)).clone();
            image(move || image_source.image())
                .tint(tint)
                .width(px(14.0))
                .height(px(14.0))
        }
    };
    row()
        .width(px(14.0))
        .height(px(14.0))
        .align_items(Align::Center)
        .justify_content(Justify::Center)
        .child(make())
}

/// The Lucide asset that stands for one tool call.
#[must_use]
pub fn tool_icon_name(title: &str) -> &'static str {
    match title {
        "read" => "file-text",
        "edit" | "write" => "square-pen",
        "shell" => "square-terminal",
        "grep" | "find" => "search",
        "ls" => "folder",
        "web_search" | "web_fetch" => "globe",
        "todo_list" => "list-todo",
        "agent" | "swarm" => "waypoints",
        _ => "circle",
    }
}

/// A tool call as a plain row: a small icon, the title and its metadata
/// chips at the right. No card border; the surface appears only on hover,
/// as in the egui baseline.
///
/// A call with output expands to its detail box under the head, its state
/// kept in the transcript's fold set by row index so a streaming rebuild
/// does not close it. A running shell call with output stays open.
fn tool_card(
    call: &ToolCallItem,
    took: Option<Duration>,
    index: usize,
    fold: &RwSignal<detail::FoldState>,
    jumps: Option<&ToolJumps>,
) -> AnyElement {
    let subtitle = tool_card_subtitle(call);
    let expandable = tool_output::has_output(call);
    let live = tool_output::is_live_shell(call);
    let open = {
        let fold = fold.clone();
        move || live || fold.get().is_open(index)
    };
    let toggle = {
        let fold = fold.clone();
        move || fold.update(|state| state.toggle(index))
    };
    let (verb, target) = tool_title_parts(call);
    let target = if target.is_empty() { subtitle } else { target };
    let mut head = row_head(RowHead {
        lead: if is_running(call) {
            brand::working_mark(14.0).into_any()
        } else {
            let tint = if call.status == ToolCallStatus::Failed {
                super::kage_palette::KAGE_DANGER
            } else {
                ColorToken::TEXT_MUTED
            };
            tool_icon(tool_icon_name(&call.title), tint).into_any()
        },
        verb,
        target: (!target.is_empty()).then_some(target),
        meta: meta_chips(call, took),
        open: expandable.then(|| Rc::new(open.clone()) as Rc<dyn Fn() -> bool>),
    });
    if expandable {
        head = head
            .activate_on_keys()
            .accessible_label(format!("{} output", call.title))
            .on_press(toggle);
    }
    let mut body = column().width(pct(100.0)).child(head.into_any());
    if expandable {
        let call = call.clone();
        let jumps = jumps.cloned();
        body = body.child(
            show(open, move || {
                tool_output::tool_output(&call, jumps.as_ref())
            })
            .width(pct(100.0)),
        );
    }
    body.into_any()
}

/// The breathing room above and below an assistant paragraph, so prose
/// sits apart from the tool heads around it.
const PROSE_PAD: Size = Size {
    width: 0.0,
    height: 8.0,
};

/// The height of a collapsible row's head.
pub const HEAD_H: f32 = 28.0;

/// Everything the one-line head of a collapsible transcript row shows:
/// a lead glyph, the verb, an optional mono target, a meta cluster at
/// the right edge and, when the row expands, a chevron.
pub(super) struct RowHead {
    /// The lead glyph.
    pub lead: AnyElement,
    /// The verb, such as `Read` or `Thought for 2s`.
    pub verb: String,
    /// The mono text after the verb.
    pub target: Option<String>,
    /// The meta cluster, in reading order.
    pub meta: Vec<Meta>,
    /// Whether the row is open, when it expands at all.
    pub open: Option<Rc<dyn Fn() -> bool>>,
}

/// Lays out `head` on one fixed-height line. The chevron trails a verb that
/// stands alone and keeps to the right edge otherwise. An expanding head
/// takes the pointer and the hover fill; the caller adds the press.
pub(super) fn row_head(head: RowHead) -> Element<Panel> {
    let expands = head.open.is_some();
    let chevron = head
        .open
        .map(|open| detail::fold_icon(move || open(), super::kage_palette::KAGE_FAINT));
    let mut line = panel()
        .row()
        .width(pct(100.0))
        .height(px(HEAD_H))
        .gap(Size {
            width: 8.0,
            height: 0.0,
        })
        .align_items(Align::Center)
        .padding_edges(smudge::core::style::Edges {
            top: 0.0,
            right: HOVER_BLEED,
            bottom: 0.0,
            left: 0.0,
        });
    let lit = RwSignal::new(false);
    if expands {
        line = line
            .on_hover({
                let lit = lit.clone();
                move |over| lit.set(over)
            })
            .child(hover_fill(lit));
    }
    line = line
        .child(head.lead)
        .child(label(head.verb).font_size(13.0).shrink(0.0));
    let alone = head.target.is_none() && head.meta.is_empty();
    if let Some(target) = head.target {
        line = line.child(
            label(target)
                .font_size(12.0)
                .font_family(FontFamily::Monospace)
                .text_color(ColorToken::TEXT_MUTED)
                .max_lines(Some(1))
                .shrink(1.0),
        );
    }
    if !alone {
        line = line.child(spacer().grow(1.0));
    }
    for meta in head.meta {
        line = line.child(meta_view(meta));
    }
    if let Some(chevron) = chevron {
        line = line.child(chevron);
    }
    if expands {
        line = line.cursor(Cursor::Pointer);
    }
    line
}

/// How far a head's hover fill reaches past its glyph on the left and its
/// chevron on the right, so the glyph keeps the text column's edge.
const HOVER_BLEED: f32 = 8.0;

/// The fill behind a hovered head, reaching [`HOVER_BLEED`] past its
/// left edge.
fn hover_fill(lit: RwSignal<bool>) -> Element<Panel> {
    panel()
        .absolute()
        .inset(smudge::core::style::Edges {
            top: px(0.0),
            right: px(0.0),
            bottom: px(0.0),
            left: px(-HOVER_BLEED),
        })
        .corner_radius(6.0)
        .background(move || {
            if lit.get() {
                smudge::core::theme::ColorValue::from(ColorToken::SURFACE_HOVER)
            } else {
                Color::TRANSPARENT.into()
            }
        })
}

/// One item of a head's meta cluster: a rounded mono chip, or faint mono
/// text.
fn meta_view(meta: Meta) -> AnyElement {
    let mono = |text: String| {
        label(text)
            .font_size(11.0)
            .font_family(FontFamily::Monospace)
    };
    match meta {
        Meta::Chip(text) => panel()
            .height(px(20.0))
            .align_items(Align::Center)
            .padding_xy(Size {
                width: 7.0,
                height: 0.0,
            })
            .background(ColorToken::SURFACE_SELECTED)
            .corner_radius(10.0)
            .child(mono(text).text_color(ColorToken::TEXT_MUTED))
            .into_any(),
        Meta::Faint(text) => mono(text)
            .text_color(super::kage_palette::KAGE_FAINT)
            .into_any(),
        Meta::Good(text) => panel()
            .height(px(20.0))
            .align_items(Align::Center)
            .padding_xy(Size {
                width: 7.0,
                height: 0.0,
            })
            .background(super::kage_palette::KAGE_OK_SOFT)
            .corner_radius(10.0)
            .child(mono(text).text_color(super::kage_palette::KAGE_OK))
            .into_any(),
    }
}

/// The thought the model is in. Its text grows in place, so the mark in its
/// head keeps moving and the newest line stays in view.
fn live_thought(
    text: &RwSignal<String>,
    index: usize,
    fold: &RwSignal<detail::FoldState>,
) -> AnyElement {
    let silent = {
        let text = text.clone();
        Memo::new(move || text.with(|text| text.trim().is_empty()))
    };
    let (speaks, text, fold) = (silent.clone(), text.clone(), fold.clone());
    column()
        .width(pct(100.0))
        .child(show(move || silent.get(), {
            let fold = fold.clone();
            move || thinking_row(None, None, index, &fold)
        }))
        .child(show(
            move || !speaks.get(),
            move || thinking_row(None, Some(text.clone()), index, &fold),
        ))
        .into_any()
}

/// A thought as a head with its icon and measured duration, or the working
/// mark while it has none. A thought with text expands to show it, its state
/// kept in the fold set.
fn thinking_row(
    took: Option<Duration>,
    text: Option<RwSignal<String>>,
    index: usize,
    fold: &RwSignal<detail::FoldState>,
) -> AnyElement {
    let lead = match took {
        None => brand::working_mark(14.0).into_any(),
        Some(_) => tool_icon("lightbulb", ColorToken::TEXT_MUTED).into_any(),
    };
    let caption = thinking_label(took);
    let Some(text) = text else {
        return row_head(RowHead {
            lead,
            verb: caption,
            target: None,
            meta: Vec::new(),
            open: None,
        })
        .into_any();
    };
    let open = {
        let fold = fold.clone();
        move || fold.get().is_open(index)
    };
    let toggle = {
        let fold = fold.clone();
        move || fold.update(|state| state.toggle(index))
    };
    column()
        .width(pct(100.0))
        .child(
            row_head(RowHead {
                lead,
                verb: caption,
                target: None,
                meta: Vec::new(),
                open: Some(Rc::new(open.clone())),
            })
            .activate_on_keys()
            .accessible_label("Thought")
            .on_press(toggle),
        )
        .child(show(open, move || thought_body(text.clone())))
        .into_any()
}

/// What kage told the model in the user's place, as a row of its own: a
/// note is one line, and the rest opens to show what it says.
fn injected_row(
    part: &Injected,
    index: usize,
    fold: &RwSignal<detail::FoldState>,
    jumps: Option<&ToolJumps>,
) -> AnyElement {
    let (icon, verb, target, meta, body) = match part {
        Injected::Note { label, .. } => ("info", label.clone(), None, Vec::new(), String::new()),
        Injected::Shell(run) => return tool_card(&shell_call(run), None, index, fold, jumps),
        Injected::Report(report) => {
            let outcome = match report.state {
                ReportState::Started => "started",
                ReportState::Completed => "finished",
                ReportState::Cancelled => "was stopped",
                ReportState::Failed => "failed",
            };
            let took = report.stats.as_ref().and_then(|stats| stats.run_ms);
            let took = took.map(|ms| Meta::Faint(crate::clock::span(Duration::from_millis(ms))));
            let verb = format!("Agent {} {outcome}", report.name);
            (
                "bot",
                verb,
                None,
                took.into_iter().collect(),
                report.body.clone(),
            )
        }
        Injected::Mail(mail) => {
            let first = mail.body.lines().next().unwrap_or_default().to_owned();
            let verb = format!("Message from {}", mail.from);
            (
                "message-square",
                verb,
                Some(first),
                Vec::new(),
                mail.body.clone(),
            )
        }
    };
    let lead = tool_icon(icon, ColorToken::TEXT_MUTED).into_any();
    if body.trim().is_empty() {
        let head = RowHead {
            lead,
            verb,
            target,
            meta,
            open: None,
        };
        return row_head(head).into_any();
    }
    let open = {
        let fold = fold.clone();
        move || fold.get().is_open(index)
    };
    let toggle = {
        let fold = fold.clone();
        move || fold.update(|state| state.toggle(index))
    };
    let jumps = jumps.cloned();
    let name = verb.clone();
    let head = RowHead {
        lead,
        verb,
        target,
        meta,
        open: Some(Rc::new(open.clone())),
    };
    column()
        .width(pct(100.0))
        .child(
            row_head(head)
                .activate_on_keys()
                .accessible_label(name)
                .on_press(toggle),
        )
        .child(show(open, move || {
            panel()
                .column()
                .width(pct(100.0))
                .padding_xy(Size {
                    width: 22.0,
                    height: 4.0,
                })
                .child(Reply::new(&body, false).view(jumps.as_ref()))
        }))
        .into_any()
}

/// The command `run` as the `shell` call it is drawn like.
fn shell_call(run: &ShellRun) -> ToolCallItem {
    let output = ContentBlock::text(run.output.clone());
    ToolCallItem {
        tool_call_id: String::new(),
        title: "shell".to_owned(),
        name: None,
        locations: None,
        kind: ToolKind::Execute,
        status: if run.exit_code == Some(0) {
            ToolCallStatus::Completed
        } else {
            ToolCallStatus::Failed
        },
        input: Some(serde_json::json!({ "command": run.command })),
        content: vec![ToolCallContent::Content(MessageChunk {
            content: output,
            meta: None,
        })],
        swarm: None,
        raw_output: None,
        took_ms: None,
    }
}

/// How long a part of an open thought is at least, in bytes.
const PART_LEN: usize = 2048;

/// Where the parts of the thought `text` start. Each but the last ends with
/// the first line that makes it [`PART_LEN`] long, so text that arrives later
/// changes only the last part.
fn part_starts(text: &str) -> Vec<usize> {
    let mut starts = vec![0];
    let mut start = 0;
    for (at, _) in text.match_indices('\n') {
        if at - start >= PART_LEN {
            start = at + 1;
            starts.push(start);
        }
    }
    starts
}

/// An open thought: its text beside a rule under the head's glyph, in a
/// scroller capped at [`tool_output::OUTPUT_MAX_H`] that keeps the newest
/// line in view while the thought streams.
///
/// The text is a label per part, so new text lays out only the last one. As
/// a single label, a thought of 60 KB took half a core while it streamed.
fn thought_body(text: RwSignal<String>) -> Element<Panel> {
    let following = RwSignal::new(true);
    let starts = {
        let text = text.clone();
        Memo::new(move || text.with(|text| part_starts(text.trim())))
    };
    let count = starts.clone();
    let parts = for_each(
        move || (0..count.with(Vec::len)).collect(),
        |index| *index,
        move |index| {
            let (text, starts) = (text.clone(), starts.clone());
            let part = Memo::new(move || {
                text.with(|text| {
                    let text = text.trim();
                    starts.with(|starts| {
                        let end = starts.get(index + 1).map_or(text.len(), |next| next - 1);
                        let part = starts.get(index).and_then(|start| text.get(*start..end));
                        part.unwrap_or_default().to_owned()
                    })
                })
            });
            label(move || part.get())
                .font_size(12.5)
                .text_color(ColorToken::TEXT_MUTED)
        },
    );
    panel()
        .column()
        .width(pct(100.0))
        .padding_edges(smudge::core::style::Edges {
            top: 2.0,
            right: 0.0,
            bottom: 6.0,
            left: 6.0,
        })
        .child(
            panel()
                .column()
                .width(pct(100.0))
                .border_edges(smudge::core::style::Edges {
                    top: 0.0,
                    right: 0.0,
                    bottom: 0.0,
                    left: 2.0,
                })
                .border_color(super::kage_palette::KAGE_SUBTLE)
                .child(
                    scroll(parts.column().width(pct(100.0)).padding_edges(
                        smudge::core::style::Edges {
                            top: 2.0,
                            right: 12.0,
                            bottom: 2.0,
                            left: 14.0,
                        },
                    ))
                    .follow_end(following)
                    .max_height(px(tool_output::OUTPUT_MAX_H))
                    .width(pct(100.0)),
                ),
        )
}

/// A notice in the tone it was sent with.
fn notice_row(tone: NoticeTone, text: &str) -> AnyElement {
    let color = match tone {
        NoticeTone::Info => ColorToken::INFO,
        NoticeTone::Warn => ColorToken::WARNING,
        NoticeTone::Error => ColorToken::ERROR,
        NoticeTone::Success => ColorToken::SUCCESS,
    };
    label(text.to_owned()).text_color(color).into_any()
}

/// A compaction as a readable summary instead of its debug form.
fn compaction_row(
    kept: u64,
    before: Option<u64>,
    after: Option<u64>,
    summarized: Option<u64>,
) -> AnyElement {
    let mut text = format!("Compacted older turns, kept {kept}");
    if let Some(summarized) = summarized {
        text.push_str(&format!(", summarized {summarized}"));
    }
    if let (Some(before), Some(after)) = (before, after) {
        text.push_str(&format!(" ({before} to {after} tokens)"));
    }
    label(text).text_color(ColorToken::TEXT_MUTED).into_any()
}

/// An answered permission ask as a readable line.
fn decision_row(subject: &str, chosen: &str, allowed: bool, feedback: Option<&str>) -> AnyElement {
    let glyph = if allowed { "\u{2713}" } else { "\u{2715}" };
    let answered = kage_client::display::answered(subject, chosen);
    let mut text = format!("{glyph} {answered}");
    if let Some(feedback) = feedback.filter(|feedback| !feedback.trim().is_empty()) {
        text.push_str(&format!(" ({feedback})"));
    }
    label(text).text_color(ColorToken::TEXT_MUTED).into_any()
}

/// The glyph a tool card leads with.
#[must_use]
pub fn tool_glyph(title: &str) -> &'static str {
    match title {
        "read" => "\u{25a4}",
        "edit" => "\u{270e}",
        "write" => "\u{270d}",
        "shell" => "\u{203a}",
        "grep" | "find" => "\u{2315}",
        "ls" => "\u{2630}",
        "web_search" | "web_fetch" => "\u{25ce}",
        "todo_list" => "\u{2611}",
        "agent" | "swarm" => "\u{2726}",
        _ => "\u{2022}",
    }
}

/// The duration of the thinking item at `index`, from the item or the store.
///
/// A finished thought with neither a recorded duration nor a measured span
/// still reads as a second, so a replay that streams no clock metadata shows
/// the same label as a live run the reference client rounded up.
fn thinking_duration(
    recorded: Option<u64>,
    times: Option<&SessionTimes>,
    index: usize,
) -> Duration {
    recorded
        .map(Duration::from_millis)
        .or_else(|| times.and_then(|times| times.thinking(index)))
        .unwrap_or(Duration::from_secs(1))
}

/// Which part of a file `output` holds, as the note says that a read ends
/// with when it stopped early.
fn part_read(output: &str) -> Option<String> {
    let note = output.trim_end().lines().last()?;
    let note = note.strip_prefix('[')?.strip_suffix(']')?;
    let (part, _) = note.split_once(". ")?;
    part.starts_with("Line").then(|| part.to_owned())
}

/// The number of lines a tool call carries, when its content has text.
fn call_line_count(call: &ToolCallItem) -> Option<usize> {
    let mut count = None;
    for content in &call.content {
        match content {
            ToolCallContent::Diff(diff) => {
                let lines = diff.new_text.lines().count();
                if lines > 0 {
                    count = Some(lines);
                }
            }
            ToolCallContent::Content(chunk) => {
                if let ContentBlock::Text(text) = &chunk.content {
                    let lines = text.text.lines().count();
                    if lines > 0 {
                        count = Some(lines);
                    }
                }
            }
            _ => {}
        }
    }
    count
}

/// The target a tool card title names.
fn tool_target(call: &ToolCallItem) -> String {
    let input = call.input.as_ref();
    let field = |key: &str| {
        input
            .and_then(|value| value.get(key))
            .and_then(Value::as_str)
    };
    if let Some(path) = field("path")
        .or_else(|| field("file_path"))
        .or_else(|| field("filename"))
    {
        return basename(path);
    }
    if let Some(pattern) = field("pattern").or_else(|| field("query")) {
        return truncate(pattern, 48);
    }
    if let Some(url) = field("url") {
        return truncate(url, 48);
    }
    if let Some(command) = field("command") {
        return truncate(command, 48);
    }
    if let Some(description) = field("description") {
        return truncate(description, 48);
    }
    if let Some(path) = call
        .locations
        .as_ref()
        .and_then(|locations| locations.first())
        .map(|location| location.path.as_str())
    {
        return basename(path);
    }
    if call.title == "ls" {
        return ".".to_owned();
    }
    String::new()
}

/// The last component of a path, keeping a bare name whole.
fn basename(path: &str) -> String {
    path.rsplit(['/', '\\'])
        .find(|part| !part.is_empty())
        .unwrap_or(path)
        .to_owned()
}

/// `text` with its first letter capitalized.
fn capitalize(text: &str) -> String {
    let mut chars = text.chars();
    match chars.next() {
        Some(first) => first.to_uppercase().chain(chars).collect(),
        None => String::new(),
    }
}

/// `text` cut to `max` characters, with an ellipsis when it was longer.
fn truncate(text: &str, max: usize) -> String {
    if text.chars().count() <= max {
        return text.to_owned();
    }
    let kept: String = text.chars().take(max.saturating_sub(3)).collect();
    format!("{kept}...")
}

/// Whether the transcript item at `index` is a media blob rather than text.
fn is_media_item(store: &crate::store::Store, index: usize) -> bool {
    matches!(
        store
            .active_session()
            .and_then(|session| session.items.get(index)),
        Some(kage_client::TranscriptItem::Media { .. })
    )
}

/// The image and audio chunks of the transcript item at `index`.
///
/// A media item carries one blob. A tool call carries the blobs among its
/// content blocks, in the order the call reported them.
fn media_entries(store: &crate::store::Store, index: usize) -> Vec<(&str, &str)> {
    use kage_client::TranscriptItem;
    use kage_client::wire::{ContentBlock, ToolCallContent};

    let Some(session) = store.active_session() else {
        return Vec::new();
    };
    match session.items.get(index) {
        Some(TranscriptItem::Media { mime, data }) => vec![(mime.as_str(), data.as_str())],
        Some(TranscriptItem::ToolCall(call)) => call
            .content
            .iter()
            .filter_map(|content| match content {
                ToolCallContent::Content(chunk) => match &chunk.content {
                    ContentBlock::Image(blob) | ContentBlock::Audio(blob) => {
                        Some((blob.mime_type.as_str(), blob.data.as_str()))
                    }
                    _ => None,
                },
                _ => None,
            })
            .collect(),
        _ => Vec::new(),
    }
}

/// One media blob, shown as an image when it decodes as one.
///
/// The base64 bytes are decoded here. A blob whose format this build does
/// not decode reports its MIME type and the loader's reason in place of
/// pixels, so a JPEG in a PNG build says so instead of showing nothing.
/// `justify` is the side of its row an image stands on.
fn media_view(mime: &str, data: &str, justify: Justify) -> impl IntoElement {
    if !mime.starts_with("image/") {
        return column()
            .child(label(format!("audio clip ({mime})")).text_color(ColorToken::TEXT_MUTED));
    }
    match images::source_for_base64(data) {
        Ok(source) => media_element(mime, source, justify),
        Err(error) => {
            crate::warn(&format!(
                "transcript {mime} could not be decoded from base64: {error}"
            ));
            column().child(
                label(format!("{mime}: invalid base64 data")).text_color(ColorToken::TEXT_MUTED),
            )
        }
    }
}

/// The image widget and its failure label for one decoded source.
fn media_element(mime: &str, source: ImageSource, justify: Justify) -> Element<Panel> {
    let picture = images::fitted(&source, true).accessible_label("Image");
    let status_source = source;
    let status_mime = mime.to_owned();
    let status_shown = status_source.clone();
    column()
        .width(pct(100.0))
        .gap(Size {
            width: 0.0,
            height: 4.0,
        })
        .child(
            row()
                .width(pct(100.0))
                .justify_content(justify)
                .child(picture.corner_radius(6.0)),
        )
        .child(show(
            move || matches!(status_shown.state(), LoadState::Failed(_)),
            move || {
                let status = status_source.clone();
                let mime = status_mime.clone();
                label(move || match status.state() {
                    LoadState::Failed(error) => format!("{mime}: {error}"),
                    _ => String::new(),
                })
                .text_color(ColorToken::TEXT_MUTED)
            },
        ))
}

/// One row of [`pinned_agent_view`].
struct AgentEntry {
    index: usize,
    key: (i64, u64),
    row: TranscriptRow,
}

/// The transcript of subagent `id`, pinned in the workbench. It follows the
/// end until the user scrolls up, and `tick` moves with the store.
///
/// The same row bodies as the main transcript, without the user action
/// strip: fork and rewind act on the active session, not on a child.
#[must_use]
pub fn pinned_agent_view(
    store: &Rc<StoreCell>,
    tick: &RwSignal<Vec<TranscriptRow>>,
    id: &str,
) -> AnyElement {
    let entries = {
        let (store, tick, id) = (Rc::clone(store), tick.clone(), id.to_owned());
        let held = RefCell::new((RowVersions::default(), Vec::new()));
        Memo::new(move || {
            tick.with(|_| ());
            let data = store.borrow();
            let (versions, old) = &mut *held.borrow_mut();
            let session = data.state().session(&id);
            let landed = versions.follow(session);
            let rows = session.map_or_else(Vec::new, |session| {
                super::bridge::rows_of(session, old, landed, data.prefs().smooth_stream)
            });
            let list: Vec<AgentEntry> = session.map_or_else(Vec::new, |session| {
                let times = data.timings(&session.id);
                let drawn = rows.iter().enumerate();
                let drawn = drawn.filter(|(index, _)| !draws_nothing(session, *index, times));
                let entry = |(index, row): (usize, &TranscriptRow)| AgentEntry {
                    index,
                    key: (
                        stable_place(index, session.prepended),
                        versions.key(session, index, row, times),
                    ),
                    row: row.clone(),
                };
                drawn.map(entry).collect()
            });
            *old = rows;
            Shared(Rc::<[AgentEntry]>::from(list))
        })
    };
    let waits = {
        let (store, tick, id) = (Rc::clone(store), tick.clone(), id.to_owned());
        move || {
            tick.with(|_| ());
            store.borrow().state().session(&id).is_none()
        }
    };
    let fold = RwSignal::new(detail::FoldState::default());
    let (store, id) = (Rc::clone(store), id.to_owned());
    let list = virtual_list_keyed_with_scroll(
        move || entries.with(|entries| Rc::clone(&entries.0)),
        |entry: &AgentEntry| entry.key,
        ROW_ESTIMATE,
        move |entry| {
            let data = store.borrow();
            let session = data.state().session(&id);
            let session = session.filter(|session| entry.index < session.items.len());
            let body = session.map(|session| {
                let times = data.timings(&session.id);
                row_body(session, &entry.row, times, entry.index, None, &fold, None)
            });
            column()
                .width(pct(100.0))
                .padding_xy(Size::new(12.0, 3.0))
                .children(body)
        },
        None,
        &ListScroll::new(),
    );
    column()
        .width(pct(100.0))
        .grow(1.0)
        .min_height(px(0.0))
        .child(show(waits, || {
            label("Loading the agent's transcript\u{2026}").text_color(ColorToken::TEXT_MUTED)
        }))
        .child(
            list.follow_end(RwSignal::new(true))
                .width(pct(100.0))
                .grow(1.0)
                .min_height(px(0.0)),
        )
        .into_any()
}

#[cfg(test)]
mod tests {
    use kage_client::wire::{ToolCallStatus, ToolKind};
    use kage_client::{Session, ToolCallItem, TranscriptItem};

    use super::{PART_LEN, part_starts, working_label};

    #[test]
    fn text_that_arrives_changes_only_the_last_part_of_a_thought() {
        let line = "a line of a thought that goes on for a while\n";
        let text = line.repeat(3 * PART_LEN / line.len());
        let all = part_starts(&text);
        assert!(all.len() > 2);
        for end in (0..text.len()).step_by(line.len() / 2) {
            assert!(all.starts_with(&part_starts(&text[..end])));
        }
        assert!(
            all.iter()
                .all(|start| *start == 0 || text[..*start].ends_with('\n'))
        );
    }

    fn call(status: ToolCallStatus) -> TranscriptItem {
        TranscriptItem::ToolCall(ToolCallItem {
            tool_call_id: "c".to_owned(),
            title: "read".to_owned(),
            name: None,
            locations: None,
            kind: ToolKind::Read,
            status,
            input: None,
            swarm: None,
            content: Vec::new(),
            raw_output: None,
            took_ms: None,
        })
    }

    fn running(items: Vec<TranscriptItem>) -> Session {
        Session {
            running: true,
            items: items.into(),
            ..Session::default()
        }
    }

    #[test]
    fn a_todo_list_shows_once_after_other_calls() {
        let titled = |title: &str| match call(ToolCallStatus::Completed) {
            TranscriptItem::ToolCall(call) => TranscriptItem::ToolCall(ToolCallItem {
                title: title.to_owned(),
                ..call
            }),
            other => other,
        };
        let plan = || TranscriptItem::Plan {
            entries: Vec::new(),
        };
        let listed = running(vec![titled("todo_list"), titled("agent"), plan()]);
        assert!(crate::ui::detail::plan_comes_from_todo_tool(&listed, 2));
        let planned = running(vec![titled("agent"), plan()]);
        assert!(!crate::ui::detail::plan_comes_from_todo_tool(&planned, 1));
    }

    #[test]
    fn working_row_shows_while_a_run_waits_on_the_model() {
        let session = running(vec![call(ToolCallStatus::Completed)]);
        assert_eq!(working_label(&session), Some("Working"));
    }

    #[test]
    fn working_row_hides_while_something_moves_or_nothing_runs() {
        let streaming = running(vec![TranscriptItem::Assistant {
            text: "hi".to_owned(),
        }]);
        assert_eq!(working_label(&streaming), None, "text streams in");
        let tool = running(vec![call(ToolCallStatus::InProgress)]);
        assert_eq!(working_label(&tool), None, "a call runs");
        let idle = Session::default();
        assert_eq!(working_label(&idle), None, "no run");
    }

    #[test]
    fn working_row_names_a_compaction() {
        let session = Session {
            compacting: true,
            ..Session::default()
        };
        assert_eq!(working_label(&session), Some("Compacting"));
    }
}
