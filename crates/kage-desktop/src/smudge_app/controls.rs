//! The workbench tabs, its right-side overlay and the settings dialog.

use std::cell::RefCell;
use std::rc::Rc;

use smudge::core::element::{Layer, Placement};
use smudge::core::semantics::Role;
use smudge::core::theme::ColorValue;
use smudge::prelude::*;

use super::brand;
use super::bridge::{AppState, WorkbenchHandles};
use super::settings::settings_modal as full_settings_modal;
use super::workbench;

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

/// An overlay placed beside a node is content-sized in smudge, so a
/// percentage height resolves to nothing. This is tall enough to cover
/// any window kage opens; the window clips what lies past its bottom.
pub const OVERLAY_HEIGHT: f32 = 4000.0;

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

/// A 15px Lucide icon tinted with a theme token, in a fixed box.
fn icon(name: &'static str, tint: ColorToken) -> impl IntoElement {
    let source: Rc<RefCell<Option<smudge::image::ImageSource>>> = Rc::new(RefCell::new(None));
    let make = {
        let source = Rc::clone(&source);
        move || {
            let mut slot = source.borrow_mut();
            let image_source = slot.get_or_insert_with(|| brand::icon_image(name)).clone();
            image(move || image_source.image()).tint(tint)
        }
    };
    row()
        .width(px(15.0))
        .height(px(15.0))
        .align_items(Align::Center)
        .justify_content(Justify::Center)
        .child(make())
}

/// The counts shown beside the tabs, when the store has something to
/// count: changed files, live agents, shell calls and fetched pages.
#[must_use]
pub fn tab_counts(handles: &WorkbenchHandles) -> [Option<String>; 5] {
    let store = handles.store.borrow();
    let Some(session) = store.active_session() else {
        return [None, None, None, None, None];
    };
    let changes = workbench::session_changes(&store, session);
    let agents = session
        .agents
        .values()
        .fold((0usize, 0usize), |(live, all), agent| {
            let running = agent.state.is_none()
                || matches!(agent.state, Some(kage_client::wire::SubagentState::Running));
            (live + usize::from(running), all + 1)
        });
    let terminal = workbench::terminal_lines(&session.items).len()
        + session
            .agents
            .keys()
            .filter_map(|id| store.state().session(id))
            .map(|child| workbench::terminal_lines(&child.items).len())
            .sum::<usize>();
    let fetched = workbench::fetch_entries(&session.items).len();
    [
        (!changes.is_empty()).then(|| changes.len().to_string()),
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
    let counts = tab_counts(&handles);
    let tab = handles.tab.clone();
    let mut strip = row()
        .gap(Size {
            width: 2.0,
            height: 0.0,
        })
        .height(px(TAB_HEIGHT))
        .padding_edges(smudge::core::style::Edges {
            top: 0.0,
            right: 8.0,
            bottom: 0.0,
            left: 8.0,
        })
        .align_items(Align::Center);
    for (index, (name, count)) in TABS.iter().zip(counts.iter()).enumerate() {
        let picked = tab.clone();
        let icon_source = TAB_ICONS[index];
        let is_active = tab.get() == index;
        let tint: ColorToken = if is_active {
            ColorToken::TEXT
        } else {
            ColorToken::TEXT_MUTED
        };
        // At 460px the egui head keeps the icon for every tab and the
        // label and count only for the active one.
        let mut item = row()
            .gap(Size {
                width: 6.0,
                height: 0.0,
            })
            .height(px(TAB_HEIGHT))
            .padding_edges(smudge::core::style::Edges {
                top: 0.0,
                right: 10.0,
                bottom: 0.0,
                left: 10.0,
            })
            .align_items(Align::Center)
            .child(icon(icon_source, tint));
        if is_active {
            item = item.child(label(*name).text_color(tint).text_size(12.0));
        }
        if let Some(count) = count {
            item = item.child(
                label(count.clone())
                    .text_size(11.0)
                    .text_color(ColorToken::TEXT_MUTED),
            );
        }
        strip = strip.child(
            button("")
                .background(ColorValue::from(if is_active {
                    ColorToken::SURFACE_HOVER
                } else {
                    ColorToken::SURFACE
                }))
                .height(px(TAB_HEIGHT))
                .corner_radius(8.0)
                .role(Role::Tab)
                .accessible_label(*name)
                .accessible_selected(is_active)
                .on_press(move || picked.set(index))
                .child(item),
        );
    }
    let closer = open.clone();
    strip = strip.child(spacer().grow(1.0)).child(
        button("")
            .width(px(20.0))
            .height(px(20.0))
            .padding(px(0.0))
            .accessible_label("Close workbench")
            .on_press(move || closer.set(false))
            .child(label(CLOSE_GLYPH).text_size(16.0)),
    );

    column()
        .width(px(WORKBENCH_WIDTH))
        .height(px(OVERLAY_HEIGHT))
        .clip(true)
        .background(ColorToken::SURFACE)
        .border_edges(smudge::core::style::Edges {
            top: 0.0,
            right: 0.0,
            bottom: 0.0,
            left: 1.0,
        })
        .border_color(ColorToken::BORDER)
        .child(strip)
        .child(separator())
        .child(
            show(
                move || tab.get() < TABS.len(),
                move || workbench::workbench_body(&handles),
            )
            .padding(px(12.0)),
        )
}

/// Mounts the workbench as an overlay over the right edge of the window,
/// floor to ceiling, above the conversation and transcript. A zero-sized
/// host takes no space in the shell's layout. Placement::TopRight puts the
/// panel's top right corner at the window's, so it covers the right side
/// of the transcript and composer just as the egui panel did.
#[must_use]
pub fn workbench_overlay(state: &AppState) -> impl IntoElement {
    let open = state.workbench_open.clone();
    let handles = state.workbench_handles();
    panel()
        .absolute()
        .width(px(0.0))
        .height(px(0.0))
        .overlay_in(Layer::Popup, open.clone(), Placement::TopRight, move || {
            wb_view(handles.clone(), open.clone())
        })
}

/// Builds the settings dialog, with all ten sections in its nav column.
///
/// The dialog itself lives in [`super::settings`]; this re-export keeps the
/// shell's import unchanged.
#[must_use]
pub fn settings_modal(state: &AppState) -> impl IntoElement {
    full_settings_modal(state)
}
