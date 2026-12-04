//! The top-level layout of the smudge shell.

use smudge::core::input::{Handled, KeyEvent};
use smudge::prelude::*;

use super::bridge::{AppState, shortcut_for_event};
use super::controls::{settings_modal, workbench};
use super::composer::composer;
use super::sidebar::sidebar;
use super::transcript::transcript;

/// Builds the whole window: a top bar, the split panes and the modal layer.
///
/// The outer split places the sidebar beside the conversation and the
/// workbench. The inner split gives the transcript most of the width and the
/// composer its own row beneath it. Both splits hold their minimum widths so
/// neither pane can be squeezed out of view.
#[must_use]
pub fn shell(state: &AppState) -> impl IntoElement {
    let open = state.settings_open.clone();
    let row_titles = state.session_titles.clone();
    let selected = state.selected_session.clone();

    let shortcuts = state.shortcuts();
    let capture = move |event: &KeyEvent| {
        let settings_open = shortcuts.settings_open.get();
        let Some(command) = shortcut_for_event(event, settings_open) else {
            return Handled::No;
        };
        shortcuts.run(command);
        Handled::Yes
    };

    let conversation = column()
        .grow(1.0)
        .child(
            split(
                Direction::Row,
                transcript(state),
                workbench(state),
            )
            .min_first(360.0)
            .min_second(240.0)
            .grow(1.0),
        )
        .child(composer(state));

    column()
        .width(pct(100.0))
        .height(pct(100.0))
        .on_key_capture(capture)
        .child(
            row()
                .gap(Size {
                    width: 12.0,
                    height: 0.0,
                })
                .align_items(Align::Center)
                .padding(px(10.0))
                .child(label("kage").weight(FontWeight::BOLD))
                .child(
                    label(move || {
                        let at = selected.get();
                        row_titles
                            .get()
                            .get(at)
                            .cloned()
                            .unwrap_or_else(|| String::new())
                    })
                    .text_color(ColorToken::TEXT_MUTED),
                )
                .child(spacer().grow(1.0))
                .child(button("New session"))
                .child({
                    let open = open.clone();
                    button("Settings").on_press(move || open.set(true))
                }),
        )
        .child(
            split(Direction::Row, sidebar(state), conversation)
                .min_first(200.0)
                .min_second(600.0)
                .grow(1.0),
        )
        .child(settings_modal(state))
}
