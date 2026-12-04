//! The session list on the left of the window.

use std::rc::Rc;

use smudge::prelude::*;

use super::bridge::AppState;

/// Builds the sidebar: a heading, a new-session button and the session rows.
///
/// The rows read the titles signal through a keyed `for_each`, so a change
/// to the titles only mounts rows whose keys changed. Pressing a row selects
/// it; pressing New session opens one in the store and refreshes the signal.
#[must_use]
pub fn sidebar(state: &AppState) -> impl IntoElement {
    let titles = state.session_titles.clone();
    let selected = state.selected_session.clone();
    let store = Rc::clone(&state.store);

    column()
        .width(px(200.0))
        .min_width(px(200.0))
        .padding(px(12.0))
        .gap(Size {
            width: 0.0,
            height: 8.0,
        })
        .background(ColorToken::SURFACE)
        .child(label("Sessions").weight(FontWeight::SEMI_BOLD))
        .child({
            let store = Rc::clone(&store);
            button("New session").on_press(move || {
                store.borrow_mut().new_session();
            })
        })
        .child(
            scroll(
                for_each(
                    move || titles.get(),
                    |title| title.clone(),
                    move |title| {
                        let selected = selected.clone();
                        button(title.clone()).on_press(move || {
                            selected.set(0);
                        })
                    },
                )
                .column()
                .gap(Size {
                    width: 0.0,
                    height: 4.0,
                }),
            )
            .grow(1.0),
        )
}
