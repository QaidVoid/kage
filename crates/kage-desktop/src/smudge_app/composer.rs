//! The prompt composer below the transcript.

use std::rc::Rc;

use smudge::core::input::{Handled, Key};
use smudge::prelude::*;
use smudge::text::TextInputExt;

use super::bridge::AppState;

/// Builds the composer: a text field and a Send button.
///
/// Send prompts the active session with the current text, clears the field
/// and refreshes the transcript. Control+Enter in the field sends the same
/// way, so the shortcut works without moving the pointer.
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
            let prompt = text.get();
            if prompt.trim().is_empty() {
                return;
            }
            {
                let mut store = store.borrow_mut();
                store.prompt(&prompt);
                lines.set(super::bridge::transcript_lines_from_store(&store));
                rows.set(super::bridge::transcript_rows_from_store(&store));
            }
            text.set(String::new());
        }
    });

    let input_send = Rc::clone(&send);
    let input = text_input(text.clone()).on_key_first(move |event| {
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
