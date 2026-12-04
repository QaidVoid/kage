//! The workbench tabs and the settings dialog.

use smudge::prelude::*;

use super::bridge::AppState;
use super::settings::settings_modal as full_settings_modal;

/// The names of the five workbench tabs, in order.
pub const TABS: [&str; 5] = ["Changes", "Files", "Agents", "Terminal", "Fetched"];

/// Builds the workbench: a tab strip and the label of the active tab.
///
/// Pressing a tab writes its index to the workbench signal; the label reads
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
        let tab = tab.clone();
        strip = strip.child(button(*name).on_press(move || tab.set(index)));
    }

    let active = tab.clone();
    column()
        .width(px(240.0))
        .min_width(px(240.0))
        .padding(px(8.0))
        .background(ColorToken::SURFACE)
        .child(strip)
        .child(label(move || {
            let index = active.get().min(TABS.len() - 1);
            TABS[index].to_owned()
        }))
}

/// Builds the settings dialog, with all ten sections in its nav column.
///
/// The dialog itself lives in [`super::settings`]; this re-export keeps the
/// shell's import unchanged.
#[must_use]
pub fn settings_modal(state: &AppState) -> impl IntoElement {
    full_settings_modal(state)
}
