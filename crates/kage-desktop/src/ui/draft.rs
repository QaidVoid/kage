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

    /// Shows `draft` above what the composer holds.
    fn put_back(&self, draft: Draft) {
        let below = self.get();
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

    /// Puts the whole text of `paste` where its placeholder stands.
    fn put_in(&self, paste: &Paste) {
        let mut draft = self.get();
        draft.text = paste::expand(&draft.text, std::slice::from_ref(paste));
        draft.pastes.retain(|held| held != paste);
        self.set(draft);
    }

    /// Takes `paste` out of the prompt.
    fn remove(&self, paste: &Paste) {
        let mut draft = self.get();
        draft.text = draft.text.replacen(&paste.placeholder(), "", 1);
        draft.pastes.retain(|held| held != paste);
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
            let next = store.borrow_mut().follow_draft(|| draft.get());
            if let Some(next) = next {
                draft.set(next);
            }
            let returned = store.borrow_mut().take_returned_prompt();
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
                let mut lines = column().gap(Size {
                    width: 0.0,
                    height: 4.0,
                });
                for paste in draft.files() {
                    lines = lines.child(file_line(&draft, paste));
                }
                super::composer::above_card(lines)
            },
        )
        .into_any()
    }
}

fn file_line(draft: &ComposerDraft, paste: Paste) -> Element<Panel> {
    let says = format!(
        "Pasted text #{} goes as a file, {}",
        paste.id,
        paste.human_size()
    );
    let put_in = {
        let (draft, paste) = (draft.clone(), paste.clone());
        move || draft.put_in(&paste)
    };
    let draft = draft.clone();
    row()
        .gap(Size {
            width: 6.0,
            height: 0.0,
        })
        .align_items(Align::Center)
        .child(label(says).font_size(12.0).text_color(KAGE_MUTED))
        .child(action("Put in prompt", put_in))
        .child(action("Remove", move || draft.remove(&paste)))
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
