//! The workbench tabs and the settings dialog.

use smudge::prelude::*;

use super::bridge::AppState;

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

/// Builds the settings modal with its two sections and a close button.
///
/// The dialog reads the settings-open signal. Closing writes `false` to it,
/// which unmounts the dialog on the next frame.
#[must_use]
pub fn settings_modal(state: &AppState) -> impl IntoElement {
    let open = state.settings_open.clone();
    let close = open.clone();
    modal(
        open,
        move || {
            let close = close.clone();
            column()
                .padding(px(20.0))
                .gap(Size {
                    width: 0.0,
                    height: 12.0,
                })
                .background(ColorToken::SURFACE)
                .child(label("Settings").weight(FontWeight::BOLD))
                .child(label("General").weight(FontWeight::SEMI_BOLD))
                .child(label("Theme and interface preferences."))
                .child(label("Agent and Sessions").weight(FontWeight::SEMI_BOLD))
                .child(label("Agent and session preferences."))
                .child(button("Close").on_press(move || close.set(false)))
        },
    )
}
