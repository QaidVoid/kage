//! The workbench tabs and the settings dialog.

use smudge::prelude::*;

use super::bridge::AppState;
use super::settings::settings_modal as full_settings_modal;
use super::workbench;

/// The names of the five workbench tabs, in order.
pub const TABS: [&str; 5] = ["Changes", "Files", "Agents", "Terminal", "Fetched"];

/// Builds the workbench: a tab strip over the body of the active tab.
///
/// Pressing a tab writes its index to the workbench signal. The body reads
/// that signal, so clicking a tab changes the view without rebuilding the
/// strip.
#[must_use]
pub fn workbench(state: &AppState) -> impl IntoElement {
    let tab = state.workbench_tab.clone();
    let mut strip = row()
        .gap(Size {
            width: 4.0,
            height: 0.0,
        })
        .padding(px(8.0));
    for (index, name) in TABS.iter().enumerate() {
        let picked = tab.clone();
        strip = strip.child(button(*name).on_press(move || picked.set(index)));
    }

    let handles = state.workbench_handles();
    let open_tab = handles.tab.clone();
    column()
        .background(ColorToken::SURFACE)
        .child(strip)
        .child(show(
            move || open_tab.get() < TABS.len(),
            move || workbench::workbench_body(&handles),
        ))
}

/// Builds the settings dialog, with all ten sections in its nav column.
///
/// The dialog itself lives in [`super::settings`]; this re-export keeps the
/// shell's import unchanged.
#[must_use]
pub fn settings_modal(state: &AppState) -> impl IntoElement {
    full_settings_modal(state)
}
