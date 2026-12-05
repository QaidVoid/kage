//! The prompt composer below the transcript.

use std::rc::Rc;

use smudge::core::input::{Handled, Key};
use smudge::prelude::*;
use smudge::text::{TextAreaExt, TextDocument, text_area_document};

use super::bridge::AppState;

/// Builds the composer: a growing text area and a Send button.
///
/// The area shares a revisioned [`TextDocument`] with the state, so a long
/// prompt is not copied in full on each keystroke. Send prompts the active
/// session with the current text, clears the document and refreshes the
/// transcript. Control+Enter sends the same way, so the shortcut works
/// without moving the pointer. A plain Enter inserts a line break, which the
/// area handles before a parent could see it.
#[must_use]
pub fn composer(state: &AppState) -> impl IntoElement {
    let text = state.composer_text.clone();
    let lines = state.transcript_lines.clone();
    let rows = state.transcript_rows.clone();
    let store = Rc::clone(&state.store);

    let send = Rc::new({
        let text = text.clone();
        let lines = lines.clone();
        let rows = rows.clone();
        let store = Rc::clone(&store);
        move || {
            let prompt = text.get().to_string();
            if prompt.trim().is_empty() {
                return;
            }
            {
                let mut store = store.borrow_mut();
                store.prompt(&prompt);
                lines.set(super::bridge::transcript_lines_from_store(&store));
                rows.set(super::bridge::transcript_rows_from_store(&store));
            }
            text.set(TextDocument::default());
        }
    });

    let input_send = Rc::clone(&send);
    let input = text_area_document(text.clone())
        // The vim `i` and `a` keys request this destination, so the field
        // takes the keyboard without the user reaching for the pointer.
        .focus_target(&state.composer_focus)
        .on_key_first(move |event| {
            if event.pressed
                && event.key == Key::Enter
                && event.modifiers.control
                && !event.modifiers.shift
            {
                input_send();
                return Handled::Yes;
            }
            Handled::No
        });

    let button_send = Rc::clone(&send);
    row()
        .gap(Size {
            width: 8.0,
            height: 0.0,
        })
        .align_items(Align::Center)
        .child(input.grow(1.0))
        .child(button("Send").on_press(move || button_send()))
}

/// The focus destination the vim `i` and `a` keys request.
///
/// The composer attaches it to its text area, so a caller that needs the
/// handle does not have to reach into the state.
#[must_use]
pub fn focus_target(state: &AppState) -> smudge::core::element::FocusTarget {
    state.composer_focus.clone()
}
