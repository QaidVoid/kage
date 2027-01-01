//! The workbench tabs, its right-side overlay and the settings dialog.

use std::rc::Rc;

use smudge::core::element::{Layer, Placement};
use smudge::core::semantics::Role;
use smudge::core::theme::ColorValue;
use smudge::core::window::Cursor;
use smudge::prelude::*;
use smudge::text::RichTextWrapExt;

use super::brand;
use super::bridge::{AppState, WorkbenchHandles};
use super::kage_palette::*;
use super::settings::settings_modal as full_settings_modal;
use super::workbench::{self, AgentFilter};

/// The names of the five workbench tabs, in order.
pub const TABS: [&str; 5] = ["Changes", "Files", "Agents", "Terminal", "Browser"];

/// The Lucide icon each tab leads with, in the same order as [`TABS`].
/// The names are the ones the app's brand module can rasterize, and match
/// the egui workbench's icons: file-diff, folder, users, terminal, globe.
pub const TAB_ICONS: [&str; 5] = ["file-diff", "folder", "users", "terminal", "globe"];

/// The egui head's tab height, in logical pixels. Each tab fills this
/// strip, so its selected pill keeps the same footprint as egui's.
pub const TAB_HEIGHT: f32 = 30.0;

/// The glyph of the close button at the head's far right.
pub const CLOSE_GLYPH: &str = "\u{d7}";

/// The workbench overlay's width, in logical pixels: the egui panel is
/// 460px on the 1100px window and covers the right part of the view.
pub const WORKBENCH_WIDTH: f32 = 460.0;

/// The breakpoint under which the workbench floats over the conversation
/// instead of taking a column, as the web client's 1180px one.
pub const MID_W: f32 = 1180.0;

/// Whether the workbench floats over the conversation at this window
/// width. Outside a live window the size reads zero, which counts as
/// narrow, so a headless frame keeps the overlay.
#[must_use]
pub fn workbench_overlays() -> bool {
    smudge::core::window::size().width <= MID_W
}

/// `text` that breaks a word at any place when it is longer than a line.
pub(super) fn breaking_text(text: String) -> Element<RichText> {
    let spans: Rc<[Span]> = Rc::from([Span::new(text, SpanStyle::default())]);
    rich_text(spans).overflow_wrap_anywhere(true)
}

/// Frames a text field: a sunken fill and a hairline that turns
/// to the accent while the field has focus.
pub(super) fn framed<W: smudge::core::widget::Widget>(field: Element<W>) -> Element<W> {
    field
        .width(pct(100.0))
        .padding_xy(Size {
            width: 10.0,
            height: 6.0,
        })
        .background(KAGE_SUNKEN)
        .border(1.0)
        .border_color(KAGE_LINE)
        .corner_radius(8.0)
        .focused(|patch| patch.border_color(KAGE_ACCENT))
}

/// [`framed`] for a field that shares its row, which takes the room its
/// neighbors leave.
pub(super) fn framed_in_row<W: smudge::core::widget::Widget>(field: Element<W>) -> Element<W> {
    framed(field)
        .width(Length::Auto)
        .grow(1.0)
        .min_width(px(0.0))
}

/// A view with text to select, which drops its selection when the
/// keyboard focus leaves it. A selection scope of smudge keeps its marks
/// until someone clicks into it again, so the view is built anew.
pub(super) fn ends_selection<E: IntoElement>(view: impl Fn() -> E + 'static) -> Element<Panel> {
    let round = RwSignal::new(0_u32);
    let left = round.clone();
    column()
        .on_focus_within(move |inside| {
            if !inside {
                left.update(|round| *round = round.wrapping_add(1));
            }
        })
        .child(
            for_each(move || vec![round.get()], |round| *round, move |_| view())
                .column()
                .min_width(px(0.0)),
        )
}

/// The label a tab carries, given its index.
#[must_use]
pub fn tab_label(index: usize) -> Option<&'static str> {
    TABS.get(index).copied()
}

/// The icon a tab carries, given its index.
#[must_use]
pub fn tab_icon(index: usize) -> Option<&'static str> {
    TAB_ICONS.get(index).copied()
}

/// A tinted Lucide icon, independently sized from its hit target.
pub(super) fn icon(
    name: &'static str,
    size: f32,
    tint: impl Fn() -> ColorToken + 'static,
) -> impl IntoElement {
    let bytes = match name {
        "file" => Some(include_str!("../../assets/icons/file.svg")),
        "file-plus" => Some(include_str!("../../assets/icons/file-plus.svg")),
        "loader-circle" => Some(include_str!("../../assets/icons/loader-circle.svg")),
        "minus" => Some(include_str!("../../assets/icons/minus.svg")),
        _ => None,
    };
    let image_source = bytes.map_or_else(
        || brand::icon_image(name),
        |svg| {
            smudge::image::load_svg_bytes(svg.replace("currentColor", "#FFFFFF").into_bytes(), size)
        },
    );
    image(move || image_source.image())
        .width(px(size))
        .height(px(size))
        .tint(move || ColorValue::from(tint()))
}

/// The counts shown beside the tabs, when the store has something to
/// count: changed files, live agents, shell calls and fetched pages.
#[must_use]
pub fn tab_counts(handles: &WorkbenchHandles) -> [Option<String>; 5] {
    let store = handles.store.borrow();
    let Some(session) = store.active_session() else {
        return [None, None, None, None, None];
    };
    let changes = workbench::changed_files(&store, session);
    let agents = session
        .agents
        .values()
        .fold((0usize, 0usize), |(live, all), agent| {
            let running = agent.state.is_none()
                || matches!(agent.state, Some(kage_client::wire::SubagentState::Running));
            (live + usize::from(running), all + 1)
        });
    let terminal = workbench::session_run_count(&store, session);
    let fetched = workbench::fetch_count(session);
    [
        (changes > 0).then(|| changes.to_string()),
        None,
        (agents.0 > 0)
            .then(|| format!("{} live", agents.0))
            .or_else(|| (agents.1 > 0).then(|| agents.1.to_string())),
        (terminal > 0).then(|| terminal.to_string()),
        (fetched > 0).then(|| fetched.to_string()),
    ]
}

/// Builds the workbench view with an explicit open signal, so the same
/// tree can be mounted as an overlay at the window's right edge.
///
/// Each tab leads with its Lucide icon; the active one is tinted and
/// backed by a selected surface, and a count appears when the session
/// supplies one. Pressing a tab writes its index to the signal.
#[must_use]
pub fn wb_view(handles: WorkbenchHandles, open: RwSignal<bool>) -> impl IntoElement {
    wb_view_sized(handles, open, false)
}

/// The workbench view, docked in a split or floating over the window.
///
/// Docked, it fills the pane the split gave it, full height. Floating, it
/// takes up to 460 logical pixels and fills the window height.
#[must_use]
pub fn wb_view_sized(
    handles: WorkbenchHandles,
    open: RwSignal<bool>,
    docked: bool,
) -> impl IntoElement {
    let counts = {
        let handles = handles.clone();
        Memo::new(move || {
            handles.transcript_rows.with(|_| ());
            tab_counts(&handles)
        })
    };
    let tab = handles.tab.clone();
    let mut tabs = row()
        .grow(1.0)
        .min_width(px(0.0))
        .wrap(true)
        .gap(Size::new(2.0, 2.0))
        .align_items(Align::Center);
    for (index, name) in TABS.iter().enumerate() {
        let picked = tab.clone();
        let active = tab.clone();
        let active_bg = tab.clone();
        let active_name = tab.clone();
        let tint = move || {
            if active.get() == index {
                KAGE_INK_STRONG
            } else {
                KAGE_MUTED
            }
        };
        let has_count = counts.clone();
        let count_value = counts.clone();
        let after_icon = || {
            row().padding_edges(smudge::core::style::Edges {
                top: 0.0,
                right: 0.0,
                bottom: 0.0,
                left: 6.0,
            })
        };
        let item = row()
            .align_items(Align::Center)
            .child(icon(TAB_ICONS[index], 14.0, tint))
            .child(show(
                move || active_name.get() == index,
                move || {
                    after_icon().child(label(*name).font_size(13.0).text_color(KAGE_INK_STRONG))
                },
            ))
            .child(show(
                move || has_count.with(|values| values[index].is_some()),
                move || {
                    let count_value = count_value.clone();
                    after_icon().child(
                        label(move || {
                            count_value.with(|values| values[index].clone().unwrap_or_default())
                        })
                        .font_family(FontFamily::Monospace)
                        .font_size(10.0)
                        .text_color(KAGE_FAINT),
                    )
                },
            ));
        let selected = tab.clone();
        tabs = tabs.child(
            panel()
                .row()
                .align_items(Align::Center)
                .background(move || {
                    if active_bg.get() == index {
                        KAGE_SELECTED.into()
                    } else {
                        ColorValue::from(Color::TRANSPARENT)
                    }
                })
                .hover(|patch| patch.background(KAGE_HOVER))
                .height(px(TAB_HEIGHT))
                .padding_edges(smudge::core::style::Edges {
                    top: 0.0,
                    right: 10.0,
                    bottom: 0.0,
                    left: 10.0,
                })
                .corner_radius(8.0)
                .role(Role::Tab)
                .activate_on_keys()
                .accessible_label(*name)
                .accessible_selected(move || selected.get() == index)
                .cursor(Cursor::Pointer)
                .on_press(move || picked.set(index))
                .child(item),
        );
    }
    let closer = open.clone();
    let strip = row()
        .min_height(px(48.0))
        .shrink(0.0)
        .align_items(Align::Center)
        .gap(Size::new(4.0, 0.0))
        .padding_edges(smudge::core::style::Edges {
            top: 8.0,
            right: 4.0,
            bottom: 8.0,
            left: 8.0,
        })
        .border_edges(smudge::core::style::Edges {
            top: 0.0,
            right: 0.0,
            bottom: 1.0,
            left: 0.0,
        })
        .border_color(KAGE_LINE)
        .child(tabs)
        .child(
            panel()
                .row()
                .width(px(20.0))
                .height(px(20.0))
                .shrink(0.0)
                .corner_radius(8.0)
                .align_items(Align::Center)
                .justify_content(Justify::Center)
                .hover(|patch| patch.background(KAGE_HOVER))
                .role(Role::Button)
                .activate_on_keys()
                .accessible_label("Close workbench")
                .cursor(Cursor::Pointer)
                .on_press(move || closer.set(false))
                .child(icon("x", 12.0, || KAGE_INK)),
        );

    let filter = RwSignal::new(AgentFilter::default());
    let body = for_each(
        move || vec![tab.get().min(TABS.len() - 1)],
        |index| *index,
        move |index| workbench::workbench_body(handles.clone(), index, &filter),
    )
    .column()
    .grow(1.0)
    .min_height(px(0.0));

    column()
        .width(move || {
            if docked {
                pct(100.0)
            } else {
                px(WORKBENCH_WIDTH.min(smudge::core::window::size().width.max(1.0)))
            }
        })
        .height(move || {
            if docked {
                pct(100.0)
            } else {
                px(smudge::core::window::size().height)
            }
        })
        .clip(true)
        .background(KAGE_SIDEBAR)
        .border_edges(smudge::core::style::Edges {
            top: 0.0,
            right: 0.0,
            bottom: 0.0,
            left: 1.0,
        })
        .border_color(KAGE_LINE)
        .child(strip)
        .child(body)
}

/// The docked workbench pane, filling the column the shell's split gives it.
#[must_use]
pub fn wb_pane(handles: WorkbenchHandles, open: RwSignal<bool>) -> impl IntoElement {
    wb_view_sized(handles, open, true)
}

/// Mounts the workbench as an overlay over the right edge of the window
/// while the window is narrow enough for [`workbench_overlays`]. A
/// zero-sized host takes no space in the shell's layout, and
/// Placement::TopRight puts the panel's top right corner at the window's,
/// covering the right of the transcript and composer as the egui panel did.
#[must_use]
pub fn workbench_overlay(state: &AppState) -> impl IntoElement {
    let open = state.workbench_open.clone();
    let handles = state.workbench_handles();
    pane_overlay(
        state.workbench_open.clone(),
        workbench_overlays,
        Placement::TopRight,
        move || wb_view(handles.clone(), open.clone()),
    )
}

/// Lays `pane` over the window at `placement` while it is `open` and
/// `floats` says that the window has no column for it. A press outside
/// closes it.
pub(super) fn pane_overlay<E: IntoElement>(
    open: RwSignal<bool>,
    floats: fn() -> bool,
    placement: Placement,
    pane: impl Fn() -> E + 'static,
) -> impl IntoElement {
    let shown = RwSignal::new(false);
    let read = open.clone();
    let visible = shown.clone();
    RenderEffect::new(move || visible.set(read.get() && floats()));
    let visible = shown.clone();
    let was_visible = std::cell::Cell::new(false);
    RenderEffect::new(move || {
        let next = visible.get();
        if was_visible.replace(next) && !next && floats() && open.get() {
            open.set(false);
        }
    });
    panel()
        .absolute()
        .width(px(0.0))
        .height(px(0.0))
        .overlay_in(Layer::Popup, shown, placement, pane)
}

/// Builds the settings dialog, with all ten sections in its nav column.
///
/// The dialog itself lives in [`super::settings`]; this re-export keeps the
/// shell's import unchanged.
#[must_use]
pub fn settings_modal(state: &AppState) -> impl IntoElement {
    full_settings_modal(state)
}
