//! The unsent prompt in the composer: one for each session, with pastes
//! too large for a prompt held out of the text as files.

use std::cell::RefCell;
use std::rc::Rc;

use kage_client::Draft;
use kage_client::paste::{self, Paste};
use smudge::core::semantics::Role;
use smudge::prelude::*;
use smudge::text::TextDocument;

use super::StoreCell;
use super::kage_palette::{KAGE_HOVER, KAGE_MUTED};

/// The composer's draft, shared by everything that reads or replaces it.
#[derive(Clone)]
pub struct ComposerDraft {
    text: RwSignal<TextDocument>,
    pastes: RwSignal<Vec<Paste>>,
    /// The text as it was before the next edit, so an edit that adds a
    /// large text at once is told from one kage made itself.
    settled: Rc<RefCell<String>>,
}

impl ComposerDraft {
    /// An empty draft shown in `text`.
    #[must_use]
    pub fn new(text: RwSignal<TextDocument>) -> Self {
        Self {
            text,
            pastes: RwSignal::new(Vec::new()),
            settled: Rc::default(),
        }
    }

    /// The draft as the composer shows it, without following its changes.
    #[must_use]
    pub fn get(&self) -> Draft {
        Draft {
            text: self.text.read(ToString::to_string),
            pastes: self.pastes.read(Clone::clone),
        }
    }

    /// Shows `draft` instead of what the composer holds.
    pub fn set(&self, draft: Draft) {
        self.settled.borrow_mut().clone_from(&draft.text);
        self.pastes.set(draft.pastes);
        self.text.set(TextDocument::from(draft.text));
    }

    /// Shows `draft` above what the composer holds. Its pastes take
    /// numbers the composer does not use.
    fn put_back(&self, mut draft: Draft) {
        let below = self.get();
        let used = below.pastes.iter().map(|paste| paste.id).max().unwrap_or(0);
        draft
            .pastes
            .sort_by_key(|paste| std::cmp::Reverse(paste.id));
        for paste in &mut draft.pastes {
            let old = paste.placeholder();
            paste.id += used;
            draft.text = draft.text.replace(&old, &paste.placeholder());
        }
        draft.pastes.reverse();
        if below.text.trim().is_empty() {
            self.set(draft);
        } else {
            self.set(Draft {
                text: format!("{}\n\n{}", draft.text, below.text),
                pastes: [draft.pastes, below.pastes].concat(),
            });
        }
    }

    /// Whether any paste stands in the prompt as a file.
    fn holds_files(&self) -> bool {
        !self.files().is_empty()
    }

    /// The pastes whose placeholder stands in the prompt.
    fn files(&self) -> Vec<Paste> {
        let text = self.text.get().to_string();
        let mut pastes = self.pastes.get();
        pastes.retain(|paste| text.contains(&paste.placeholder()));
        pastes
    }

    /// The draft with a large text that was just added in one edit held as
    /// a file, or without the control sequences a paste brought along.
    /// `None` when the last edit was neither.
    fn tidied(&self) -> Option<Draft> {
        let new = self.text.get().to_string();
        let old = self.settled.replace(new.clone());
        if let Some(added) = paste::large_insert(&old, &new) {
            let mut pastes = self.pastes.read(Clone::clone);
            let id = pastes.iter().map(|paste| paste.id).max().unwrap_or(0) + 1;
            let held = Paste::new(id, paste::clean(&new[added.clone()]));
            let text = [&new[..added.start], &held.placeholder(), &new[added.end..]].concat();
            pastes.push(held);
            return Some(Draft { text, pastes });
        }
        let stray = |c: char| c.is_control() && c != '\n' && c != '\t';
        new.contains(stray).then(|| Draft {
            text: paste::clean(&new),
            pastes: self.pastes.read(Clone::clone),
        })
    }

    /// Takes the paste `id` out of the prompt, and puts its whole text
    /// where its placeholder stood when `put_in` is set.
    fn release(&self, id: u32, put_in: bool) {
        let mut draft = self.get();
        let Some(at) = draft.pastes.iter().position(|held| held.id == id) else {
            return;
        };
        let paste = draft.pastes.remove(at);
        draft.text = if put_in {
            paste::expand(&draft.text, &[paste])
        } else {
            draft.text.replacen(&paste.placeholder(), "", 1)
        };
        self.set(draft);
    }

    /// Keeps the draft with the session it was typed in, puts returned
    /// prompts back, and holds large pastes. `changed` tracks what tells
    /// that another session may be on screen.
    pub(super) fn keep(&self, store: &Rc<StoreCell>, changed: impl Fn() + 'static) {
        let draft = self.clone();
        let store = Rc::clone(store);
        RenderEffect::new(move || {
            changed();
            let next = store.inner.borrow_mut().follow_draft(|| draft.get());
            if let Some(next) = next {
                draft.set(next);
            }
            let returned = store.inner.borrow_mut().take_returned_prompt();
            if let Some(returned) = returned {
                draft.put_back(returned);
            }
        });
        let edited = RwSignal::new(None);
        let draft = self.clone();
        let tidied = edited.clone();
        RenderEffect::new(move || {
            if let Some(next) = draft.tidied() {
                tidied.set(Some(next));
            }
        });
        let draft = self.clone();
        RenderEffect::new(move || {
            if let Some(next) = edited.get() {
                draft.set(next);
            }
        });
    }

    /// The pastes the prompt sends as files, each with its size and what
    /// can be done about it. Nothing while there are none.
    pub(super) fn files_view(&self) -> AnyElement {
        let draft = self.clone();
        let shown = self.clone();
        show(
            move || shown.holds_files(),
            move || {
                let (held, draft) = (draft.clone(), draft.clone());
                super::composer::above_card(for_each(
                    move || held.files(),
                    |paste| (paste.id, paste.human_size()),
                    move |paste| file_line(&draft, &paste),
                ))
            },
        )
        .into_any()
    }
}

fn file_line(draft: &ComposerDraft, paste: &Paste) -> Element<Panel> {
    let says = format!(
        "Pasted text #{} goes as a file, {}",
        paste.id,
        paste.human_size()
    );
    let id = paste.id;
    let release = |put_in: bool| {
        let draft = draft.clone();
        move || draft.release(id, put_in)
    };
    row()
        .gap(Size {
            width: 6.0,
            height: 0.0,
        })
        .align_items(Align::Center)
        .child(label(says).font_size(12.0).text_color(KAGE_MUTED))
        .child(action("Put in prompt", release(true)))
        .child(action("Remove", release(false)))
}

fn action(name: &'static str, press: impl Fn() + 'static) -> Element<Panel> {
    panel()
        .padding_xy(Size {
            width: 6.0,
            height: 2.0,
        })
        .corner_radius(6.0)
        .hover(|patch| patch.background(KAGE_HOVER))
        .role(Role::Button)
        .accessible_label(name)
        .activate_on_keys()
        .cursor(Cursor::Pointer)
        .on_press(press)
        .child(label(name).font_size(12.0).text_color(ColorToken::TEXT))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_prompt_put_back_keeps_its_pastes_apart_from_those_below() {
        let held = |ids: &[u32], letter: &str| {
            let pastes: Vec<_> = ids
                .iter()
                .map(|id| Paste::new(*id, letter.repeat(70_000)))
                .collect();
            let text: Vec<_> = pastes.iter().map(Paste::placeholder).collect();
            Draft {
                text: text.join(" "),
                pastes,
            }
        };
        let draft = ComposerDraft::new(RwSignal::new(TextDocument::from(String::new())));
        draft.set(held(&[1], "b"));
        draft.put_back(held(&[1, 2], "a"));
        let ids: Vec<_> = draft.get().pastes.iter().map(|paste| paste.id).collect();
        assert_eq!(ids, [2, 3, 1]);

        draft.release(1, false);
        let left = draft.get();
        assert_eq!(left.text.matches("[paste #").count(), 2);
        assert!(left.pastes.iter().all(|paste| paste.text.starts_with('a')));
    }
}
