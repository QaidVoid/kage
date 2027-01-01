//! The session list on the left of the window.
//!
//! The layout follows the egui sidebar: a brand row with the real mark,
//! two actions with keycaps, an uppercase `SESSIONS` section, project
//! groups with folder icons and session rows, and a connection footer
//! behind a divider. Every row reads its data from shared signals, so a
//! change to the store refreshes the list without a rebuild of the whole
//! window.
//!
//! A row carries what the egui shell drew: the fork-forest guide rails, an
//! attention badge or the working cat, the swarm glyph, the relative
//! time, the unread weight, the child count and the pin. Groups collapse
//! from their header, the pinned sessions sort first, and archived ones
//! leave the list. The pure parts are plain functions, so a headless test
//! can pin them without a window.

use std::collections::{BTreeSet, HashMap};
use std::rc::Rc;

use kage_client::Session;
use kage_client::wire::StopReason;
use smudge::core::semantics::Role;
use smudge::core::style::Edges;
use smudge::core::theme::ColorValue;
use smudge::core::window::Cursor;
use smudge::prelude::*;

use super::brand;
use super::bridge::{AppState, PaletteAction};
use super::controls::icon;
use super::kage_palette::{
    KAGE_ACCENT, KAGE_ACCENT_BD, KAGE_ACCENT_SOFT, KAGE_DANGER, KAGE_DANGER_SOFT, KAGE_DONE,
    KAGE_FAINT, KAGE_FILL_HOVER, KAGE_HOVER, KAGE_INK, KAGE_INK_STRONG, KAGE_LINE,
    KAGE_LINE_STRONG, KAGE_MUTED, KAGE_OK, KAGE_OK_SOFT, KAGE_SELECTED, KAGE_SELECTED_HOVER,
    KAGE_SIDEBAR, KAGE_WARN,
};
use super::keyboard::live_cap;
use super::shell::sidebar_floats;
use super::theme::FOCUS_INSIDE;
use crate::store::{Store, plan_review};

/// The brand row's version, stamped from the package Cargo manifest.
pub const VERSION: &str = env!("CARGO_PKG_VERSION");

/// The brand mark's height, in logical pixels.
pub const BRAND_SIZE: f32 = 22.0;

/// The width of the brand SVG at the sidebar's height, from its view box.
const BRAND_WIDTH: f32 = BRAND_SIZE * 240.0 / 228.0;

/// The height reserved for the connection footer.
const FOOTER_HEIGHT: f32 = 52.0;

/// The sidebar's inset around the list and header controls.
const PANE_INSET: f32 = 8.0;

/// The nav action's height, separate from that of a session row.
const ACTION_HEIGHT: f32 = 34.0;

/// The horizontal padding the sidebar's rows share.
pub const PAD_X: f32 = 12.0;

/// Every row's height, as the egui crop draws it.
pub const ROW_HEIGHT: f32 = 32.0;

/// The gap between a row's leading icon and its label.
pub const ICON_GAP: f32 = 8.0;

/// The brand glyph kept as a label while the real mark's pixels load.
pub const BRAND_GLYPH: &str = "\u{25c6}";

/// The list-menu glyph kept for the accessibility label of the list icon.
pub const LIST_MENU_GLYPH: &str = "\u{2261}";

/// The add glyph kept for the accessibility label of the plus icon.
pub const ADD_GLYPH: &str = "+";

/// The section header above the project groups.
pub const SECTION_TITLE: &str = "SESSIONS";

/// The footer's first line when the store names no link.
pub const FOOTER_NAME: &str = "replay";

/// The footer's second line when the store names no link.
pub const FOOTER_DETAIL: &str = "recorded transcript";

/// The engine's version, when the agent reported one.
#[must_use]
pub fn engine_version(store: &crate::store::Store) -> Option<String> {
    store
        .state()
        .agent
        .as_ref()
        .and_then(|agent| agent.version.clone())
}

/// The note a project group shows before any session exists under it.
pub const EMPTY_GROUP: &str = "No conversations yet";

/// What a session row leads or badges with, the most pressing one first.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum RowState {
    /// A permission ask waits; the row badges Approve.
    Approve,
    /// A question waits for an answer; the row badges Answer.
    Answer,
    /// A plan waits for review; the row badges Review.
    Review,
    /// A turn is in flight; the row shows the working cat.
    Running,
    /// The last turn stopped in a refusal; the row badges Failed.
    Failed,
    /// Quiet: the row shows its relative time, or the swarm glyph.
    Idle,
}

impl RowState {
    /// The badge text, when the row badges instead of showing a glyph.
    #[must_use]
    pub fn badge(self) -> Option<&'static str> {
        match self {
            Self::Approve => Some("Approve"),
            Self::Answer => Some("Answer"),
            Self::Review => Some("Review"),
            Self::Failed => Some("Failed"),
            Self::Running | Self::Idle => None,
        }
    }
}

/// Where session `session` stands, as its sidebar row shows it. What an
/// agent under it waits for counts as its own.
#[must_use]
pub fn row_state(store: &Store, session: &Session) -> RowState {
    let asks = store.asks_under(&session.id);
    if plan_review(session).is_some() {
        RowState::Review
    } else if let Some((_, ask)) = asks.first() {
        if ask.question.is_some() {
            RowState::Answer
        } else {
            RowState::Approve
        }
    } else if session.in_flight() {
        RowState::Running
    } else if session.last_stop == Some(StopReason::Refusal) {
        RowState::Failed
    } else {
        RowState::Idle
    }
}

/// One session row of the grouped list.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SessionEntry {
    /// The store's id, used to select the row.
    pub id: String,
    /// The title shown in the row.
    pub title: String,
    /// The short project name the row groups under.
    pub project: String,
    /// The working directory, so a group's plus opens there.
    pub dir: Option<String>,
    /// ISO 8601 time of the last activity.
    pub updated_at: Option<String>,
    /// What the row leads or badges with.
    pub state: RowState,
    /// Whether the row is the active session.
    pub active: bool,
    /// Whether it moved since the user last looked.
    pub unread: bool,
    /// Whether the session works in swarm mode.
    pub swarm: bool,
    /// The session it was forked from.
    pub parent: Option<String>,
    /// Whether the user pinned it to the top.
    pub pinned: bool,
}

impl SessionEntry {
    /// A quiet row for just an id and a title.
    #[must_use]
    pub fn plain(id: impl Into<String>, title: impl Into<String>) -> Self {
        Self {
            id: id.into(),
            title: title.into(),
            project: String::new(),
            dir: None,
            updated_at: None,
            state: RowState::Idle,
            active: false,
            unread: false,
            swarm: false,
            parent: None,
            pinned: false,
        }
    }
}

/// One project group in the sidebar's session list.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SessionGroup {
    /// The short project name, as the group header shows it.
    pub name: String,
    /// The sessions under this project, in store order.
    pub entries: Vec<SessionEntry>,
}

impl SessionGroup {
    /// The count the group header shows beside its name.
    #[must_use]
    pub fn count(&self) -> usize {
        self.entries.len()
    }
}

/// Where a row sits in the fork forest.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Place {
    /// The row's index in the list the forest was built from.
    pub ix: usize,
    /// How many forks deep it sits.
    pub depth: usize,
    /// Whether it is its parent's last fork.
    pub last: bool,
    /// Per depth, whether a guide rail runs past the row there because
    /// a later sibling of an ancestor follows.
    pub rails: Vec<bool>,
    /// How many forks it has.
    pub kids: usize,
}

/// The fork forest of `parents` and `ids`: each row's depth, guide rails
/// and child count, in a parent-before-child order.
#[must_use]
pub fn forest(parents: &[Option<&str>], ids: &[&str]) -> Vec<Place> {
    fn walk(
        ix: usize,
        depth: usize,
        last: bool,
        rails: Vec<bool>,
        kids_of: &[Vec<usize>],
        out: &mut Vec<Place>,
    ) {
        let kids = &kids_of[ix];
        out.push(Place {
            ix,
            depth,
            last,
            rails: rails.clone(),
            kids: kids.len(),
        });
        for (n, &kid) in kids.iter().enumerate() {
            let mut rails = rails.clone();
            rails.resize(depth + 2, false);
            rails[depth + 1] = n + 1 < kids.len();
            walk(kid, depth + 1, n + 1 == kids.len(), rails, kids_of, out);
        }
    }
    let mut at_of: HashMap<&str, usize> = HashMap::with_capacity(ids.len());
    for (ix, id) in ids.iter().copied().enumerate() {
        at_of.entry(id).or_insert(ix);
    }
    let mut kids_of = vec![Vec::new(); ids.len()];
    let mut roots = Vec::new();
    for (ix, parent) in parents.iter().enumerate() {
        match parent
            .and_then(|id| at_of.get(id).copied())
            .filter(|&at| at != ix)
        {
            Some(at) => kids_of[at].push(ix),
            None => roots.push(ix),
        }
    }
    let mut out = Vec::with_capacity(ids.len());
    for root in roots {
        walk(root, 0, true, Vec::new(), &kids_of, &mut out);
    }
    out
}

/// Short label for a session's project, used as the group header.
#[must_use]
pub fn group_name(cwd: Option<&str>, fallback: &str) -> String {
    cwd.and_then(|dir| {
        std::path::Path::new(dir)
            .file_name()
            .and_then(std::ffi::OsStr::to_str)
            .filter(|name| !name.is_empty())
    })
    .unwrap_or(fallback)
    .to_owned()
}

/// Groups sessions by their project, keeping list order.
#[must_use]
pub fn group_sessions(sessions: &[SessionEntry], fallback: &str) -> Vec<SessionGroup> {
    let mut groups: Vec<SessionGroup> = Vec::new();
    for entry in sessions {
        let name = if entry.project.trim().is_empty() {
            fallback.to_owned()
        } else {
            entry.project.clone()
        };
        match groups.iter_mut().find(|group| group.name == name) {
            Some(group) => group.entries.push(entry.clone()),
            None => groups.push(SessionGroup {
                name,
                entries: vec![entry.clone()],
            }),
        }
    }
    groups
}

/// Whether `entry` is the row marked as selected.
#[must_use]
pub fn is_selected(entry: &SessionEntry, active: Option<&str>) -> bool {
    active.is_some_and(|id| id == entry.id)
}

/// The two lines the footer shows for a link.
#[must_use]
pub fn footer_lines(name: &str, detail: &str) -> [String; 2] {
    let name = if name.trim().is_empty() {
        FOOTER_NAME
    } else {
        name
    };
    let detail = if detail.trim().is_empty() {
        FOOTER_DETAIL
    } else {
        detail
    };
    [name.to_owned(), detail.to_owned()]
}

/// The footer's second line for a connection state: the link detail when
/// connected, else what the link is doing.
#[must_use]
pub fn footer_status(state: &crate::transport::State, detail: &str) -> String {
    use crate::transport::State;
    match state {
        State::Connected => detail.to_owned(),
        State::Connecting => "connecting\u{2026}".to_owned(),
        State::Reconnecting { .. } => "reconnecting\u{2026}".to_owned(),
        State::Refused(_) | State::Closed => "not running".to_owned(),
    }
}

/// The connection lamp's mood, which its color follows.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Lamp {
    /// Connected: the success color.
    Live,
    /// Connecting or reconnecting: the warning color.
    Waiting,
    /// Refused: the danger color.
    Refused,
    /// Closed: the faint color.
    Closed,
}

/// The lamp a connection state shows.
#[must_use]
pub fn connect_lamp(state: &crate::transport::State) -> Lamp {
    use crate::transport::State;
    match state {
        State::Connected => Lamp::Live,
        State::Connecting | State::Reconnecting { .. } => Lamp::Waiting,
        State::Refused(_) => Lamp::Refused,
        State::Closed => Lamp::Closed,
    }
}

/// The relative label a session row carries: now, minutes, hours or days,
/// halves rounded up like the web client's.
#[must_use]
pub fn ago_label(seconds: i64) -> String {
    let s = seconds.max(0);
    if s < 45 {
        "now".to_owned()
    } else if s < 3_600 {
        format!("{}m", (s + 30) / 60)
    } else if s < 86_400 {
        format!("{}h", (s + 1_800) / 3_600)
    } else {
        format!("{}d", (s + 43_200) / 86_400)
    }
}

/// The relative label for an ISO 8601 timestamp against `now`, or `None`
/// when the time is missing or unreadable.
#[must_use]
pub fn ago(iso: Option<&str>, now: i64) -> Option<String> {
    let updated = chrono::DateTime::parse_from_rfc3339(iso?).ok()?.timestamp();
    Some(ago_label(now - updated))
}

/// When `session` was last used, or `None` while it works: the end of its
/// last run, or what the host said of it. Opening a session is no use of
/// it, so its row stays where it was.
fn last_used(store: &crate::store::Store, session: &Session) -> Option<String> {
    if session.in_flight() {
        return None;
    }
    let listed = store
        .state()
        .directory
        .iter()
        .find(|info| info.session_id == session.id)
        .and_then(|info| info.updated_at.as_deref());
    let said = [session.updated_at.as_deref(), listed]
        .into_iter()
        .flatten()
        .filter_map(|iso| chrono::DateTime::parse_from_rfc3339(iso).ok())
        .map(|at| at.timestamp());
    let at = said.chain(store.last_run_end(&session.id)).max()?;
    Some(chrono::DateTime::from_timestamp(at, 0)?.to_rfc3339())
}

/// The rows the sidebar lists: the [`session_entries`] that are not
/// archived.
#[must_use]
pub fn sidebar_entries(store: &crate::store::Store) -> Vec<SessionEntry> {
    let mut entries = session_entries(store);
    entries.retain(|entry| !store.prefs().archived.contains(&entry.id));
    entries
}

/// Every root session and every recorded one, pinned first and then newest
/// first.
///
/// A session at work, or one never used, counts as the newest.
#[must_use]
pub fn session_entries(store: &crate::store::Store) -> Vec<SessionEntry> {
    let state = store.state();
    let prefs = store.prefs();
    let mut items: Vec<SessionEntry> = Vec::new();
    for (id, session) in state.sessions.iter().filter(|(_, s)| s.parent.is_none()) {
        items.push(SessionEntry {
            id: id.clone(),
            title: store.display_title(id),
            project: group_name(session.cwd.as_deref(), "local"),
            dir: session.cwd.clone(),
            updated_at: last_used(store, session),
            state: row_state(store, session),
            active: store.active_id() == Some(id.as_str()),
            unread: store.is_unread(id),
            swarm: session
                .config_options
                .iter()
                .any(|option| option.id == "swarm" && option.current_value == "on"),
            parent: store.fork_parent(id).map(str::to_owned),
            pinned: prefs.pinned.contains(id),
        });
    }
    for info in &state.directory {
        if state.sessions.contains_key(&info.session_id) {
            continue;
        }
        items.push(SessionEntry {
            id: info.session_id.clone(),
            title: info
                .title
                .clone()
                .unwrap_or_else(|| "untitled session".to_owned()),
            project: group_name(Some(&info.cwd), "local"),
            dir: Some(info.cwd.clone()),
            updated_at: info.updated_at.clone(),
            state: RowState::Idle,
            active: store.active_id() == Some(info.session_id.as_str()),
            unread: false,
            swarm: false,
            parent: store.fork_parent(&info.session_id).map(str::to_owned),
            pinned: prefs.pinned.contains(&info.session_id),
        });
    }
    items.sort_by_key(|item| {
        (
            !item.pinned,
            std::cmp::Reverse(
                item.updated_at
                    .as_deref()
                    .and_then(|iso| {
                        chrono::DateTime::parse_from_rfc3339(iso)
                            .ok()
                            .map(|at| at.timestamp())
                    })
                    .unwrap_or(i64::MAX),
            ),
        )
    });
    items
}

/// A small bordered label used for the shortcut keycaps, each `+` drawn
/// as a space the way the keys read.
fn keycap(text: String) -> impl IntoElement {
    row()
        .padding_xy(Size {
            width: 5.0,
            height: 1.0,
        })
        .border(1.0)
        .border_color(KAGE_LINE)
        .corner_radius(RadiusToken::SMALL)
        .child(
            label(text)
                .font_family(FontFamily::Monospace)
                .font_size(10.0)
                .text_color(KAGE_FAINT),
        )
}

/// An icon with a ghost hit target, sized independently of its glyph.
fn icon_button(
    name: &'static str,
    label: impl Into<smudge::core::element::Value<String>>,
    size: f32,
    glyph: f32,
    tint: ColorToken,
) -> Element<Panel> {
    panel()
        .width(px(size))
        .height(px(size))
        .shrink(0.0)
        .align_items(Align::Center)
        .justify_content(Justify::Center)
        .corner_radius(8.0)
        .hover(|patch| patch.background(KAGE_FILL_HOVER))
        .child(icon(name, glyph, move || tint))
        .activate_on_keys()
        .role(Role::Button)
        .accessible_label(label)
}

/// The bundled SVG, at the same proportions as the wordmark's original cat.
fn brand_mark() -> impl IntoElement {
    let source = brand::head_image_at(BRAND_WIDTH);
    image(move || source.image())
        .width(px(BRAND_WIDTH))
        .height(px(BRAND_SIZE))
        .shrink(0.0)
}

/// The badge of `state`, or the working cat. `None` for a quiet session.
fn state_mark(state: RowState) -> Option<AnyElement> {
    match state.badge() {
        Some(text) => Some(state_badge(state, text).into_any()),
        None if state == RowState::Running => Some(brand::working_mark(14.0).into_any()),
        None => None,
    }
}

/// The attention badge of a row, in its tone.
fn state_badge(state: RowState, text: &'static str) -> Element<Panel> {
    let (ink, fill) = match state {
        RowState::Failed => (KAGE_DANGER, KAGE_DANGER_SOFT),
        RowState::Answer => (KAGE_ACCENT, KAGE_ACCENT_SOFT),
        _ => (KAGE_OK, KAGE_OK_SOFT),
    };
    row()
        .height(px(18.0))
        .align_items(Align::Center)
        .padding_xy(Size::new(6.0, 0.0))
        .background(fill)
        .corner_radius(9.0)
        .child(label(text).font_size(11.0).font_weight(600).text_color(ink))
}

/// The trailing badge, working cat, swarm glyph or time, then the pin.
fn row_trail(entry: &SessionEntry, now: i64) -> AnyElement {
    let mut trail = row()
        .align_items(Align::Center)
        .shrink(0.0)
        .gap(Size::new(8.0, 0.0));
    if let Some(mark) = state_mark(entry.state) {
        trail = trail.child(mark);
    } else if entry.swarm {
        trail = trail.child(icon("waypoints", 12.0, || KAGE_DONE));
    } else if let Some(when) = ago(entry.updated_at.as_deref(), now) {
        trail = trail.child(label(when).font_size(12.0).text_color(KAGE_FAINT));
    }
    if entry.pinned {
        trail = trail.child(icon("pin", 11.0, || KAGE_FAINT));
    }
    trail.into_any()
}

/// The fork guides left of a row: a rail per depth, with the elbow at the
/// row's own depth.
fn fork_guides(place: &Place, selected: bool) -> AnyElement {
    let mut guides = row().height(pct(100.0));
    for depth in 1..=place.depth {
        let rail = place.rails.get(depth).copied().unwrap_or(false);
        let glyph = if depth == place.depth {
            "\u{2514}"
        } else if rail {
            "\u{2502}"
        } else {
            " "
        };
        guides = guides.child(
            panel()
                .width(px(16.0))
                .height(pct(100.0))
                .align_items(Align::Center)
                .child(label(glyph).font_size(10.0).text_color(
                    if selected && depth == place.depth {
                        KAGE_ACCENT_BD
                    } else {
                        KAGE_LINE_STRONG
                    },
                )),
        );
    }
    guides.into_any()
}

/// One session row: the fork guides, the title, the child count and the
/// trail. An unread row reads in the semibold weight; the active one takes
/// the selected fill.
fn session_row(
    entry: &SessionEntry,
    place: &Place,
    grouped: bool,
    now: i64,
    on_press: impl Fn() + 'static,
) -> AnyElement {
    let base: f32 = if grouped { 32.0 } else { 8.0 };
    let selected = entry.active;
    let hovered = RwSignal::new(false);
    let title_hovered = hovered.clone();
    let weight = if entry.unread && !selected { 600 } else { 400 };
    let mut kids = row()
        .align_items(Align::Center)
        .shrink(0.0)
        .gap(Size::new(2.0, 0.0));
    if place.kids > 0 {
        kids = kids.padding_edges(Edges {
            top: 0.0,
            right: 8.0,
            bottom: 0.0,
            left: 4.0,
        });
        kids = kids.child(icon("git-branch", 11.0, || KAGE_FAINT)).child(
            label(place.kids.to_string())
                .font_family(FontFamily::Monospace)
                .font_size(10.5)
                .text_color(KAGE_FAINT),
        );
    }
    row()
        .width(pct(100.0))
        .height(px(ROW_HEIGHT))
        .align_items(Align::Center)
        .padding_edges(Edges {
            top: 0.0,
            right: PANE_INSET,
            bottom: 0.0,
            left: base,
        })
        .corner_radius(8.0)
        .background(if selected {
            ColorValue::from(KAGE_SELECTED)
        } else {
            ColorValue::from(Color::TRANSPARENT)
        })
        .hover(|patch| {
            patch.background(if selected {
                KAGE_SELECTED_HOVER
            } else {
                KAGE_HOVER
            })
        })
        .on_hover(move |is_hovered| hovered.set(is_hovered))
        .child(fork_guides(place, selected))
        .child(
            label(entry.title.clone())
                .grow(1.0)
                .min_width(px(0.0))
                .font_size(13.0)
                .font_weight(weight)
                .text_color(move || {
                    ColorValue::from(if selected {
                        KAGE_INK_STRONG
                    } else if title_hovered.get() {
                        KAGE_INK
                    } else {
                        KAGE_MUTED
                    })
                })
                .max_lines(Some(1)),
        )
        .child(kids)
        .child(row_trail(entry, now))
        .class(FOCUS_INSIDE)
        .activate_on_keys()
        .role(Role::Button)
        .accessible_label(entry.title.clone())
        .accessible_selected(selected)
        .cursor(Cursor::Pointer)
        .on_press(on_press)
        .into_any()
}

/// One entry of the sidebar's session list.
#[derive(Clone, Debug)]
enum ListItem {
    /// A project group's header, with the folder its new sessions open in.
    Header {
        name: String,
        count: usize,
        dir: Option<String>,
        /// The most pressing state of the sessions a folded group hides.
        hidden: RowState,
    },
    /// The note under an open group without sessions.
    Empty,
    /// A session row, with the time its relative age is told from.
    Row {
        entry: SessionEntry,
        place: Place,
        grouped: bool,
        now: i64,
    },
}

/// What the list keys an item by. A row's key moves whenever anything it
/// draws does, so the list rebuilds the row then and keeps it otherwise.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
enum ListKey {
    Header(String, usize, Option<String>, RowState),
    Empty,
    Row(String, String),
}

impl ListItem {
    fn key(&self) -> ListKey {
        match self {
            Self::Header {
                name,
                count,
                dir,
                hidden,
            } => ListKey::Header(name.clone(), *count, dir.clone(), *hidden),
            Self::Empty => ListKey::Empty,
            Self::Row {
                entry,
                place,
                grouped,
                now,
            } => ListKey::Row(
                entry.id.clone(),
                format!(
                    "{entry:?}{place:?}{grouped}{:?}",
                    ago(entry.updated_at.as_deref(), *now)
                ),
            ),
        }
    }
}

/// The sidebar's list: each group's header while grouping, then, unless
/// the group is collapsed, its rows in fork order or the empty note.
fn list_items(
    groups: Vec<SessionGroup>,
    grouped: bool,
    collapsed: &BTreeSet<String>,
    now: i64,
) -> Rc<[ListItem]> {
    let mut items = Vec::new();
    for group in groups {
        let folded = collapsed.contains(&group.name);
        if grouped {
            let states = group.entries.iter().map(|entry| entry.state);
            items.push(ListItem::Header {
                name: group.name.clone(),
                count: group.count(),
                dir: group.entries.iter().find_map(|entry| entry.dir.clone()),
                hidden: states.min().filter(|_| folded).unwrap_or(RowState::Idle),
            });
        }
        if folded {
            continue;
        }
        if group.entries.is_empty() {
            items.push(ListItem::Empty);
        }
        let parents: Vec<Option<&str>> = group
            .entries
            .iter()
            .map(|entry| entry.parent.as_deref())
            .collect();
        let ids: Vec<&str> = group
            .entries
            .iter()
            .map(|entry| entry.id.as_str())
            .collect();
        for place in forest(&parents, &ids) {
            items.push(ListItem::Row {
                entry: group.entries[place.ix].clone(),
                place,
                grouped,
                now,
            });
        }
    }
    items.into()
}

/// Draws one item of the session list inside the pane's inset.
fn list_row(
    item: &ListItem,
    collapsed: &RwSignal<BTreeSet<String>>,
    state: &Rc<AppState>,
) -> AnyElement {
    let inner = match item {
        ListItem::Header {
            name,
            count,
            dir,
            hidden,
        } => group_header(
            name.clone(),
            *count,
            dir.clone(),
            *hidden,
            collapsed.clone(),
            Rc::clone(state),
        ),
        ListItem::Empty => label(EMPTY_GROUP)
            .font_size(13.0)
            .text_color(KAGE_FAINT)
            .padding_edges(Edges {
                top: 0.0,
                right: PAD_X,
                bottom: 4.0,
                left: PAD_X,
            })
            .into_any(),
        ListItem::Row {
            entry,
            place,
            grouped,
            now,
        } => {
            let id = entry.id.clone();
            let state = Rc::clone(state);
            session_row(entry, place, *grouped, *now, move || {
                state.store.borrow_mut().set_active(id.clone());
                state.refresh();
                leave(&state);
            })
        }
    };
    column()
        .width(pct(100.0))
        .padding_xy(Size::new(PANE_INSET, 0.0))
        .child(inner)
        .into_any()
}

/// A group header: the folder, the name, the session count and the button
/// that opens a new session in the group's folder. A press folds the group,
/// and then it carries the mark of the `hidden` sessions.
fn group_header(
    name: String,
    count: usize,
    dir: Option<String>,
    hidden: RowState,
    collapsed: RwSignal<BTreeSet<String>>,
    state: Rc<AppState>,
) -> AnyElement {
    let closed = {
        let collapsed = collapsed.clone();
        let name = name.clone();
        move || collapsed.get().contains(&name)
    };
    let expand = {
        let closed = closed.clone();
        move || !closed()
    };
    let toggle = {
        let name = name.clone();
        move || {
            collapsed.update(|set| {
                if !set.remove(&name) {
                    set.insert(name.clone());
                }
            });
        }
    };
    let hovered = RwSignal::new(false);
    let title_hovered = hovered.clone();
    row()
        .width(pct(100.0))
        .class(FOCUS_INSIDE)
        .activate_on_keys()
        .role(Role::Button)
        .accessible_label(name.clone())
        .accessible_expanded(expand.clone())
        .height(px(ROW_HEIGHT))
        .align_items(Align::Center)
        .gap(Size {
            width: ICON_GAP,
            height: 0.0,
        })
        .padding_edges(Edges {
            top: 0.0,
            right: PANE_INSET,
            bottom: 0.0,
            left: PANE_INSET,
        })
        .corner_radius(8.0)
        .hover(|patch| patch.background(KAGE_HOVER))
        .on_hover(move |is_hovered| hovered.set(is_hovered))
        .cursor(Cursor::Pointer)
        .on_press(toggle)
        .child(
            panel()
                .width(px(14.0))
                .height(px(14.0))
                .shrink(0.0)
                .child(show(closed, || icon("folder", 14.0, || KAGE_MUTED)))
                .child(show(expand, || icon("folder-open", 14.0, || KAGE_MUTED))),
        )
        .child(
            label(name.clone())
                .grow(1.0)
                .min_width(px(0.0))
                .max_lines(Some(1))
                .font_size(13.0)
                .text_color(move || {
                    ColorValue::from(if title_hovered.get() {
                        KAGE_INK
                    } else {
                        KAGE_MUTED
                    })
                }),
        )
        .children(state_mark(hidden))
        .child(
            label(count.to_string())
                .font_size(12.0)
                .text_color(KAGE_FAINT),
        )
        .child(
            icon_button(
                "plus",
                format!("New session in {name}"),
                22.0,
                13.0,
                KAGE_FAINT,
            )
            .cursor(Cursor::Pointer)
            .on_press(move || open_new_session(&state, dir.as_deref())),
        )
        .into_any()
}

/// An action row: a leading real icon, its label, and a keycap on the right.
fn action_row(
    text: &'static str,
    key: impl IntoElement,
    name: &'static str,
    on_press: impl FnMut() + 'static,
) -> impl IntoElement {
    panel()
        .width(pct(100.0))
        .height(px(ACTION_HEIGHT))
        .padding_xy(Size::new(PANE_INSET, 0.0))
        .corner_radius(8.0)
        .hover(|patch| patch.background(KAGE_HOVER))
        .activate_on_keys()
        .role(Role::Button)
        .accessible_label(text)
        .child(
            row()
                .width(pct(100.0))
                .align_items(Align::Center)
                .gap(Size {
                    width: ICON_GAP,
                    height: 0.0,
                })
                .height(pct(100.0))
                .child(icon(name, 16.0, || KAGE_INK))
                .child(
                    label(text)
                        .font_size(14.0)
                        .text_color(KAGE_INK)
                        .max_lines(Some(1))
                        .min_width(px(0.0))
                        .grow(1.0),
                )
                .child(row().shrink(0.0).child(key)),
        )
        .cursor(Cursor::Pointer)
        .on_press(on_press)
}

/// Closes a sidebar that lies over the conversation once it was used.
fn leave(state: &AppState) {
    if sidebar_floats() {
        state.sidebar_open.set(false);
    }
}

/// Prepares a fresh session in the welcome pane without sending a request.
pub(super) fn open_new_session(state: &AppState, dir: Option<&str>) {
    let was_welcome = state.welcome_open.get();
    {
        let mut store = state.store.borrow_mut();
        if let Some(dir) = dir {
            store.set_project(Some(dir.to_owned()));
        }
        store.show_welcome();
    }
    state.refresh();
    if was_welcome {
        state.composer_focus.request_focus(None);
    }
    leave(state);
}

/// Builds the sidebar: brand, actions, grouped sessions and a connection
/// footer. `state` owns every signal handler, so the listeners live as long
/// as the app does.
#[must_use]
pub fn sidebar(state: &Rc<AppState>) -> impl IntoElement {
    let store = Rc::clone(&state.store);
    let titles = state.session_titles.clone();
    let sidebar_open = state.sidebar_open.clone();
    let settings_open = state.settings_open.clone();
    let connect = state.connect.clone();
    let link = state.store.borrow().link().clone();
    let footer_top = link.name;
    let footer_detail = link.detail.clone();
    // The tick a row's relative time and state recompute on: every store
    // refresh rewrites the titles signal, and the rows read it.
    let tick = titles.clone();
    let collapsed = state.sidebar_folds.clone();

    let items = {
        let store = Rc::clone(&store);
        let titles = titles.clone();
        let collapsed = collapsed.clone();
        move || {
            let _ = titles.get();
            let collapsed = collapsed.get();
            let data = store.borrow();
            let entries = sidebar_entries(&data);
            let grouped = data.prefs().group_by_project;
            let groups = if grouped {
                group_sessions(&entries, "local")
            } else {
                vec![SessionGroup {
                    name: String::new(),
                    entries,
                }]
            };
            list_items(groups, grouped, &collapsed, crate::clock::unix_seconds())
        }
    };
    let grouping = {
        let store = Rc::clone(&store);
        let titles = titles.clone();
        move || {
            let _ = titles.get();
            store.borrow().prefs().group_by_project
        }
    };

    column()
        .width(pct(100.0))
        .min_width(px(0.0))
        .height(pct(100.0))
        .background(KAGE_SIDEBAR)
        .child(
            row()
                .height(px(ROW_HEIGHT + PANE_INSET))
                .shrink(0.0)
                .align_items(Align::Center)
                .gap(Size::new(9.0, 0.0))
                .padding_edges(Edges {
                    top: PANE_INSET,
                    right: PAD_X,
                    bottom: 0.0,
                    left: PANE_INSET + 6.0,
                })
                .child(brand_mark())
                .child(
                    label("kage")
                        .font_weight(700)
                        .font_size(15.0)
                        .text_color(KAGE_INK_STRONG)
                        .shrink(0.0),
                )
                .child({
                    let tick = tick.clone();
                    let store = Rc::clone(&store);
                    label(move || {
                        let _ = tick.get();
                        engine_version(&store.borrow()).unwrap_or_else(|| VERSION.to_owned())
                    })
                    .font_family(FontFamily::Monospace)
                    .font_size(12.0)
                    .text_color(KAGE_FAINT)
                    .max_lines(Some(1))
                    .shrink(1.0)
                    .min_width(px(0.0))
                })
                .child(spacer().grow(1.0))
                .child({
                    let open = sidebar_open.clone();
                    icon_button("panel-left", "Hide sidebar", 28.0, 16.0, KAGE_INK)
                        .cursor(Cursor::Pointer)
                        .on_press(move || open.update(|shown| *shown = !*shown))
                }),
        )
        .child(
            column()
                .shrink(0.0)
                .padding_edges(Edges {
                    top: 4.0,
                    right: PANE_INSET,
                    bottom: 16.0,
                    left: PANE_INSET,
                })
                .gap(Size {
                    width: 0.0,
                    height: 1.0,
                })
                .child({
                    let key = live_cap(&state.keys, PaletteAction::NewSession.binding(), keycap);
                    let state = Rc::clone(state);
                    action_row("New session", key, "square-pen", move || {
                        open_new_session(&state, None);
                    })
                })
                .child({
                    let shortcuts = state.shortcuts();
                    let key = live_cap(&state.keys, "action:OpenCommandPalette", keycap);
                    action_row("Search", key, "search", move || {
                        shortcuts.run("palette");
                    })
                }),
        )
        .child(
            row()
                .height(px(24.0))
                .shrink(0.0)
                .align_items(Align::Center)
                .padding_edges(Edges {
                    top: 0.0,
                    right: PANE_INSET,
                    bottom: 4.0,
                    left: PANE_INSET * 2.0,
                })
                .child(
                    label(SECTION_TITLE)
                        .font_size(12.0)
                        .font_weight(600)
                        .text_color(KAGE_FAINT),
                )
                .child(spacer().grow(1.0))
                .child({
                    let state = Rc::clone(state);
                    let label_grouping = grouping.clone();
                    let list_icon = grouping.clone();
                    let folder_icon = grouping.clone();
                    panel()
                        .width(px(20.0))
                        .height(px(20.0))
                        .align_items(Align::Center)
                        .justify_content(Justify::Center)
                        .corner_radius(RadiusToken::SMALL)
                        .hover(|patch| patch.background(KAGE_HOVER))
                        .activate_on_keys()
                        .role(Role::Button)
                        .accessible_label(move || {
                            if label_grouping() {
                                "Show as one list"
                            } else {
                                "Group by project"
                            }
                            .to_owned()
                        })
                        .child(show(list_icon, || icon("list", 13.0, || KAGE_FAINT)))
                        .child(show(
                            move || !folder_icon(),
                            || icon("folder", 13.0, || KAGE_FAINT),
                        ))
                        .cursor(Cursor::Pointer)
                        .on_press(move || {
                            state.store.borrow_mut().update_prefs(|prefs| {
                                prefs.group_by_project = !prefs.group_by_project;
                            });
                            state.refresh();
                        })
                }),
        )
        .child(
            virtual_list_keyed(items, ListItem::key, ROW_HEIGHT, {
                let state = Rc::clone(state);
                move |item| list_row(item, &collapsed, &state)
            })
            .width(pct(100.0))
            .grow(1.0)
            .min_height(px(0.0)),
        )
        .child({
            let lamp_state = connect.clone();
            let status_state = connect.clone();
            let status_detail = footer_detail.clone();
            row()
                .height(px(FOOTER_HEIGHT))
                .shrink(0.0)
                .align_items(Align::Center)
                .gap(Size::new(8.0, 0.0))
                .padding_edges(Edges {
                    top: 0.0,
                    right: 10.0,
                    bottom: 0.0,
                    left: 14.0,
                })
                .border_edges(Edges {
                    top: 1.0,
                    right: 0.0,
                    bottom: 0.0,
                    left: 0.0,
                })
                .border_color(KAGE_LINE)
                .child(
                    panel()
                        .width(px(14.0))
                        .height(px(14.0))
                        .corner_radius(7.0)
                        .align_items(Align::Center)
                        .justify_content(Justify::Center)
                        .background({
                            let lamp_state = lamp_state.clone();
                            move || match connect_lamp(&lamp_state.get()) {
                                Lamp::Live => ColorValue::from(KAGE_OK_SOFT),
                                _ => ColorValue::from(Color::TRANSPARENT),
                            }
                        })
                        .child(
                            panel()
                                .width(px(8.0))
                                .height(px(8.0))
                                .corner_radius(4.0)
                                .background(move || {
                                    ColorValue::from(match connect_lamp(&lamp_state.get()) {
                                        Lamp::Live => KAGE_OK,
                                        Lamp::Waiting => KAGE_WARN,
                                        Lamp::Refused => KAGE_DANGER,
                                        Lamp::Closed => KAGE_FAINT,
                                    })
                                }),
                        ),
                )
                .child(
                    column()
                        .child(label(footer_top).font_size(13.0).text_color(KAGE_INK))
                        .child(
                            label(move || {
                                let state = status_state.get();
                                footer_status(&state, &status_detail)
                            })
                            .font_size(11.0)
                            .text_color(KAGE_FAINT),
                        ),
                )
                .child(spacer().grow(1.0))
                .child({
                    let open = settings_open.clone();
                    icon_button("settings", "Settings", 28.0, 16.0, KAGE_INK)
                        .cursor(Cursor::Pointer)
                        .on_press({
                            let section = state.settings_section.clone();
                            move || {
                                section.set(0);
                                open.set(true);
                            }
                        })
                })
        })
}
