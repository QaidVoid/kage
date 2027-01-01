//! Where the user reads in the transcript of each session.

use std::cell::RefCell;
use std::collections::HashMap;
use std::rc::Rc;

use kage_client::wire::{ContentBlock, PromptRef};
use kage_client::{Session, TranscriptItem};
use smudge::prelude::*;

/// A row of a session's transcript, named so that it is found again after
/// the session let go of its transcript and loaded it anew.
#[derive(Clone, Debug, PartialEq)]
pub(super) struct Place {
    /// The last prompt at or above the row, or `None` when the loaded part
    /// has none there.
    prompt: Option<PromptRef>,
    /// How many items the row is below that prompt, or below the first
    /// loaded item.
    below: usize,
    /// How many items were loaded from that one on.
    loaded: usize,
    /// How much of the row's height is above the view.
    pub(super) hidden: f32,
}

impl Place {
    /// The place of item `index` of `session`, `hidden` pixels of which are
    /// above the view.
    pub(super) fn of(session: &Session, index: usize, hidden: f32) -> Self {
        let start = (0..=index).rev().find(|at| is_prompt(session, *at));
        Self {
            prompt: start.and_then(|start| session.prompt_ref(start)),
            below: index - start.unwrap_or(0),
            loaded: session.items.len() - start.unwrap_or(0),
            hidden,
        }
    }

    /// The index the item has in `session` now, when it is loaded.
    pub(super) fn index(&self, session: &Session) -> Option<usize> {
        let start = match &self.prompt {
            None => 0,
            Some(prompt) => (0..session.items.len())
                .rev()
                .filter(|at| is_prompt(session, *at))
                .filter(|at| prompt_text(session, *at) == prompt.text.as_deref())
                .nth(prompt.later.and_then(|n| n.try_into().ok()).unwrap_or(0))?,
        };
        Some(start + self.below).filter(|index| *index < session.items.len())
    }

    /// Whether an older page of `session` can hold the place, which was
    /// loaded when the user left it.
    pub(super) fn is_older(&self, session: &Session) -> bool {
        session.older.is_some() && session.items.len() < self.loaded
    }
}

fn is_prompt(session: &Session, index: usize) -> bool {
    matches!(session.items.get(index), Some(TranscriptItem::User { .. }))
}

fn prompt_text(session: &Session, index: usize) -> Option<&str> {
    let Some(TranscriptItem::User { content, .. }) = session.items.get(index) else {
        return None;
    };
    content.iter().find_map(ContentBlock::as_text)
}

/// Where each session is scrolled to. A session that follows its end has
/// no place.
#[derive(Clone)]
pub(super) struct Reading {
    places: Rc<RefCell<HashMap<String, Place>>>,
    /// Counts how often the transcript on screen was sent to its end.
    pub(super) ends: RwSignal<u64>,
}

impl Reading {
    pub(super) fn new() -> Self {
        Self {
            places: Rc::default(),
            ends: RwSignal::new(0),
        }
    }

    /// Brings the transcript on screen to its end, which it then follows.
    pub(super) fn show_end(&self) {
        self.ends.update(|ends| *ends += 1);
    }

    /// Where session `id` was scrolled to, or `None` when it followed its
    /// end.
    pub(super) fn place(&self, id: &str) -> Option<Place> {
        self.places.borrow().get(id).cloned()
    }

    /// Keeps `place` for session `id`.
    pub(super) fn keep(&self, id: &str, place: Option<Place>) {
        let mut places = self.places.borrow_mut();
        match place {
            Some(place) => _ = places.insert(id.to_owned(), place),
            None => _ = places.remove(id),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn session(items: &[(&str, bool)], older: Option<u64>) -> Session {
        let items = items.iter().map(|(text, prompt)| {
            if *prompt {
                TranscriptItem::User {
                    content: vec![ContentBlock::text(*text)],
                    steered: false,
                }
            } else {
                TranscriptItem::Assistant {
                    text: (*text).to_owned(),
                }
            }
        });
        Session {
            items: items.collect(),
            older,
            ..Session::default()
        }
    }

    #[test]
    fn a_place_is_found_in_another_window_of_the_session() {
        let first = [
            ("go on", true),
            ("one", false),
            ("go on", true),
            ("two", false),
        ];
        let place = Place::of(&session(&first, None), 1, 12.0);

        let grown = [&first[..], &[("more", true), ("three", false)]].concat();
        assert_eq!(place.index(&session(&grown, None)), Some(1));

        let window = session(&first[2..], Some(2));
        assert_eq!(place.index(&window), None);
        assert!(place.is_older(&window));
        assert!(!place.is_older(&session(&[("new", true)], None)));
    }
}
