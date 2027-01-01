//! The unsent prompt in the composer: one for each session, with pastes
//! too large for a prompt held out of the text as files, and with the
//! images that go along.

use std::cell::RefCell;
use std::collections::HashMap;
use std::ops::Range;
use std::rc::Rc;

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use kage_client::paste::{self, Paste};
use kage_client::wire::{BlobContent, NoticeTone};
use kage_client::{Draft, MAX_IMAGE_BYTES};
use kage_core::image::{human_bytes, sniff_mime};
use smudge::core::clipboard::{self, PastedImage};
use smudge::core::dropped_file::{DroppedFile, ReadError};
use smudge::core::reactive::Owner;
use smudge::core::semantics::Role;
use smudge::prelude::*;
use smudge::text::{CaretRange, Editor, TextDocument};

use super::StoreCell;
use super::kage_palette::{KAGE_HOVER, KAGE_MUTED};
use crate::store::Store;

/// What the line over the composer says while an earlier prompt is edited.
const EDIT_NOTE: &str =
    "Sending replaces your earlier message and what came after it. Files stay as they are.";

/// How an image gets into the prompt. A browser hands a pasted image to the
/// prompt field alone, which takes text only.
pub(super) const ADD_IMAGE: &str = if cfg!(target_arch = "wasm32") {
    "Drop an image on the window"
} else {
    "Paste an image, or drop it on the window"
};

/// The images providers take, in the order kage asks a clipboard for them.
const IMAGE_TYPES: &[&str] = &["image/png", "image/jpeg", "image/webp", "image/gif"];

/// The composer's draft, shared by everything that reads or replaces it.
#[derive(Clone)]
pub struct ComposerDraft {
    text: RwSignal<TextDocument>,
    /// Where the caret stands, which the composer binds to its field.
    pub(super) caret: RwSignal<CaretRange>,
    pastes: RwSignal<Vec<Paste>>,
    images: RwSignal<Vec<BlobContent>>,
    /// The text as it was before the next edit, so an edit that adds a
    /// large text at once is told from one kage made itself.
    settled: Rc<RefCell<String>>,
    /// The drafts [`Self::replace`] took off the screen, the last one at
    /// the end.
    replaced: Rc<RefCell<Vec<Draft>>>,
    /// How far the user walked through the earlier prompts of each session.
    recalled: Rc<RefCell<HashMap<String, Recalled>>>,
}

/// An earlier prompt shown by [`ComposerDraft::recall`].
struct Recalled {
    /// How many prompts are newer.
    at: usize,
    /// Its text. Once the user edits it, it is a draft of its own.
    text: String,
    /// What the composer held before the walk, without its images, which
    /// stay in it.
    draft: Draft,
}

impl ComposerDraft {
    /// An empty draft shown in `text`.
    #[must_use]
    pub fn new(text: RwSignal<TextDocument>) -> Self {
        Self {
            text,
            caret: RwSignal::new(CaretRange::default()),
            pastes: RwSignal::new(Vec::new()),
            images: RwSignal::new(Vec::new()),
            settled: Rc::default(),
            replaced: Rc::default(),
            recalled: Rc::default(),
        }
    }

    /// The draft as the composer shows it, without following its changes.
    #[must_use]
    pub fn get(&self) -> Draft {
        Draft {
            text: self.text.read(ToString::to_string),
            pastes: self.pastes.read(Clone::clone),
            images: self.images.read(Clone::clone),
        }
    }

    /// Shows `draft` instead of what the composer holds, with the caret at
    /// its end. Undo does not bring the earlier draft back.
    pub fn set(&self, draft: Draft) {
        self.replaced.borrow_mut().clear();
        let end = draft.text.len();
        self.show(draft, end);
    }

    /// Shows `draft` instead of what the composer holds, as
    /// [`Self::set`] does, but [`Self::undo`] takes it back.
    pub fn replace(&self, draft: Draft) {
        self.replaced.borrow_mut().push(self.get());
        let end = draft.text.len();
        self.show(draft, end);
    }

    /// The text on screen and where the caret stands in it, following both.
    pub(super) fn at_caret(&self) -> (String, usize) {
        let text = self.text.with(ToString::to_string);
        let caret = self.caret.with(|caret| caret.caret);
        let caret = text.floor_char_boundary(caret);
        (text, caret)
    }

    /// Writes `with` over `range` of the text and puts the caret behind it.
    /// [`Self::undo`] takes it back.
    pub(super) fn splice(&self, range: Range<usize>, with: &str) {
        let mut draft = self.get();
        let caret = range.start + with.len();
        draft.text.replace_range(range, with);
        self.replaced.borrow_mut().push(self.get());
        self.show(draft, caret);
    }

    /// Shows the prompt sent before the one on screen, or the one after it.
    /// After the newest comes what the composer held at the start. The images
    /// in the composer stay. Reports whether the user walks through them.
    pub(super) fn recall(&self, store: &StoreCell, before: bool) -> bool {
        let next = self.step(&store.borrow(), before);
        let Some(next) = next else {
            return false;
        };
        let end = next.text.len();
        self.show(self.with_images(next), end);
        true
    }

    /// What [`Self::recall`] shows next, the oldest prompt again after
    /// itself. `None` when the user does not walk through them.
    fn step(&self, store: &Store, before: bool) -> Option<Draft> {
        let session = store.drafted()?;
        let text = self.text.read(ToString::to_string);
        let mut walks = self.recalled.borrow_mut();
        let at = match walks.get(session).filter(|walk| walk.text == text) {
            Some(walk) if before => walk.at + 1,
            Some(walk) if walk.at == 0 => return walks.remove(session).map(|walk| walk.draft),
            Some(walk) => walk.at - 1,
            None if before => 0,
            None => return None,
        };
        let Some(next) = store.sent_prompt(at) else {
            return (at > 0).then(|| self.get());
        };
        let draft = match walks.remove(session) {
            Some(walk) if walk.text == text => walk.draft,
            walk => {
                let held = walk.map(|walk| walk.draft).unwrap_or_default();
                Draft {
                    images: Vec::new(),
                    ..self.get().above(held)
                }
            }
        };
        let walk = Recalled {
            at,
            text: next.text.clone(),
            draft,
        };
        walks.insert(session.to_owned(), walk);
        Some(next)
    }

    /// Ends the walk through the earlier prompts of the session on screen and
    /// returns what the composer held before it.
    pub(super) fn end_recall(&self, store: &Store) -> Draft {
        let session = store.drafted();
        let walk = session.and_then(|id| self.recalled.borrow_mut().remove(id));
        walk.map(|walk| walk.draft).unwrap_or_default()
    }

    /// What the user typed: the draft on screen, or the one under the earlier
    /// prompt that [`Self::recall`] shows, which ends the walk.
    pub(super) fn typed(&self, store: &Store) -> Draft {
        let now = self.get();
        let session = store.drafted();
        let walks = self.recalled.borrow();
        let walk = session.and_then(|id| walks.get(id));
        if walk.is_none_or(|walk| walk.text != now.text) {
            return now;
        }
        drop(walks);
        self.with_images(self.end_recall(store))
    }

    /// `draft` with the images that are in the composer.
    fn with_images(&self, draft: Draft) -> Draft {
        Draft {
            images: self.images.read(Clone::clone),
            ..draft
        }
    }

    /// Adds `text` to the end of the draft, apart from the word before it.
    /// [`Self::undo`] takes it back.
    pub fn append(&self, text: &str) {
        let held = self.get().text;
        let joined = held.is_empty() || held.ends_with(char::is_whitespace);
        let space = if joined { "" } else { " " };
        self.splice(held.len()..held.len(), &format!("{space}{text}"));
    }

    /// Takes back the last edit made in `editor`, or what was last put in
    /// place of the draft once no edit is left, which ends the editing of
    /// an earlier prompt.
    pub(super) fn undo(&self, editor: &Editor, store: &StoreCell) {
        let before = editor.text();
        editor.undo();
        if editor.text() == before && !self.cancel_edit(store) {
            let earlier = self.replaced.borrow_mut().pop();
            if let Some(earlier) = earlier {
                let end = earlier.text.len();
                self.show(earlier, end);
            }
        }
    }

    /// Puts back what the composer held before an earlier prompt of the
    /// active session was edited. Reports whether one was.
    fn cancel_edit(&self, store: &StoreCell) -> bool {
        let edits = store.borrow().edits_prompt();
        if let Some(earlier) = edits.then(|| store.borrow_mut().cancel_edit()).flatten() {
            self.set(earlier);
        }
        edits
    }

    fn show(&self, draft: Draft, caret: usize) {
        self.settled.borrow_mut().clone_from(&draft.text);
        self.caret.set(CaretRange::at(caret));
        self.pastes.set(draft.pastes);
        self.images.set(draft.images);
        self.text.set(TextDocument::from(draft.text));
    }

    /// Shows `draft` above what the composer holds.
    fn put_back(&self, draft: Draft) {
        self.set(draft.above(self.get()));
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
    /// a file, or without the control sequences a paste brought along, and
    /// where its caret goes. `None` when the last edit was neither.
    fn tidied(&self) -> Option<(Draft, usize)> {
        let new = self.text.get().to_string();
        let old = self.settled.replace(new.clone());
        if let Some(added) = paste::large_insert(&old, &new) {
            let mut pastes = self.pastes.read(Clone::clone);
            let id = pastes.iter().map(|paste| paste.id).max().unwrap_or(0) + 1;
            let held = Paste::new(id, paste::clean(&new[added.clone()]));
            let text = [&new[..added.start], &held.placeholder(), &new[added.end..]].concat();
            let caret = added.start + held.placeholder().len();
            pastes.push(held);
            let images = self.images.read(Clone::clone);
            let draft = Draft {
                text,
                pastes,
                images,
            };
            return Some((draft, caret));
        }
        let stray = |c: char| c.is_control() && c != '\n' && c != '\t';
        new.contains(stray).then(|| {
            let clean = Draft {
                text: paste::clean(&new),
                ..self.get()
            };
            (clean, self.caret.read(|caret| caret.caret))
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

    /// Whether there is nothing to send, following what the composer holds.
    pub(super) fn is_empty(&self) -> bool {
        self.images.with(Vec::is_empty) && self.text.get().to_string().trim().is_empty()
    }

    /// Adds the image on the clipboard to the prompt when no text is there,
    /// which is what the prompt field pastes itself.
    pub(super) fn paste_image(&self, store: &Rc<StoreCell>) {
        let (draft, store) = (self.clone(), Rc::clone(store));
        let into = store.borrow().drafted().map(str::to_owned);
        clipboard::read(move |text| {
            if text.is_none_or(|text| text.is_empty()) {
                draft.read_image(into, &store, |_| ());
            }
        });
    }

    /// Adds the image on the clipboard to the prompt, or says how to add
    /// one when there is none.
    pub(super) fn add_copied_image(&self, store: &Rc<StoreCell>) {
        let into = store.borrow().drafted().map(str::to_owned);
        self.read_image(into, store, |store| {
            store
                .borrow_mut()
                .note(NoticeTone::Info, format!("{ADD_IMAGE}."));
        });
    }

    /// Reads the image on the clipboard into the prompt of the session
    /// `into`, or runs `none` without one. The application owns the read,
    /// because the menu that starts it can be gone before another program
    /// hands its image over.
    fn read_image(
        &self,
        into: Option<String>,
        store: &Rc<StoreCell>,
        none: impl FnOnce(&StoreCell) + 'static,
    ) {
        let Some(root) = Owner::app_root() else {
            return;
        };
        let (draft, store) = (self.clone(), Rc::clone(store));
        root.with(|| {
            clipboard::read_image(IMAGE_TYPES, move |image| match image {
                Some(PastedImage::Encoded(bytes)) => {
                    draft.add_image(into.as_deref(), "The image", &bytes, &store);
                }
                _ => none(&store),
            });
        });
    }

    /// Adds the images among the files dropped on the window to the prompt
    /// and says why another one stays out.
    pub(super) fn drop_files(&self, files: &[DroppedFile], store: &Rc<StoreCell>) {
        let into = store.borrow().drafted().map(str::to_owned);
        for file in files {
            let (draft, store, into) = (self.clone(), Rc::clone(store), into.clone());
            let name = file.name().to_owned();
            file.read(MAX_IMAGE_BYTES, move |read| match read {
                Ok(bytes) => draft.add_image(into.as_deref(), &name, &bytes, &store),
                Err(ReadError::TooLarge { .. }) => refuse(&store, &name, &too_large()),
                Err(_) => refuse(&store, &name, "kage cannot read it"),
            });
        }
    }

    /// Adds an image to the prompt of the session `into`, or to the one of
    /// the welcome pane. A read takes a while, so another prompt can be on
    /// screen by now.
    fn add_image(&self, into: Option<&str>, name: &str, bytes: &[u8], store: &StoreCell) {
        let Some(mime) = sniff_mime(bytes) else {
            refuse(
                store,
                name,
                "only PNG, JPEG, GIF and WebP images go with a prompt. Type @ to name a file of the project",
            );
            return;
        };
        let image = |data| BlobContent {
            data,
            mime_type: mime.to_owned(),
            uri: None,
        };
        let on_screen = store.borrow().drafted() == into;
        let mut draft = if on_screen {
            self.get()
        } else {
            store.borrow().kept_draft(into)
        };
        draft.images.push(image(STANDARD.encode(bytes)));
        if bytes.len() > MAX_IMAGE_BYTES {
            refuse(store, name, &too_large());
        } else if draft.fits() {
            if on_screen {
                self.images.set(draft.images);
            } else {
                store.borrow_mut().keep_draft(into, draft);
            }
        } else {
            refuse(
                store,
                name,
                &format!("your message would be too large to send. {}", room()),
            );
        }
    }

    /// Keeps the draft with the session it was typed in, puts returned
    /// prompts back, and holds large pastes. `changed` tracks what tells
    /// that another session may be on screen.
    pub(super) fn keep(&self, store: &Rc<StoreCell>, changed: impl Fn() + 'static) {
        let draft = self.clone();
        let store = Rc::clone(store);
        RenderEffect::new(move || {
            changed();
            let refused = store.inner.borrow_mut().take_refused_prompt(|| draft.get());
            if let Some(refused) = refused {
                draft.set(refused);
            }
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
            if let Some((next, caret)) = edited.get() {
                draft.show(next, caret);
            }
        });
    }

    /// Says that sending takes the place of an earlier prompt, with a way
    /// out. Nothing while none is edited. `tick` moves with the store.
    pub(super) fn edit_view(
        &self,
        store: &Rc<StoreCell>,
        tick: RwSignal<Vec<super::bridge::TranscriptRow>>,
    ) -> AnyElement {
        let (draft, store) = (self.clone(), Rc::clone(store));
        let edits = Rc::clone(&store);
        show(
            move || {
                tick.with(|_| ());
                edits.borrow().edits_prompt()
            },
            move || {
                let (draft, store) = (draft.clone(), Rc::clone(&store));
                super::composer::above_card(held_line(
                    EDIT_NOTE,
                    action("Cancel", move || {
                        draft.cancel_edit(&store);
                    }),
                ))
            },
        )
        .into_any()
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

    /// The images that go with the prompt, each with its size and a way to
    /// take it out. Nothing while there are none.
    pub(super) fn images_view(&self) -> AnyElement {
        let (draft, shown) = (self.clone(), self.images.clone());
        show(
            move || shown.with(|images| !images.is_empty()),
            move || {
                let (held, draft) = (draft.images.clone(), draft.clone());
                super::composer::above_card(for_each(
                    move || held.with(|images| images.iter().map(image_says).enumerate().collect()),
                    |line: &(usize, String)| line.clone(),
                    move |(at, says)| {
                        let images = draft.images.clone();
                        held_line(
                            format!("Image {} goes with your message, {says}", at + 1),
                            action("Remove", move || {
                                images.update(|images| {
                                    if images.get(at).is_some_and(|held| image_says(held) == says) {
                                        images.remove(at);
                                    }
                                });
                            }),
                        )
                    },
                ))
            },
        )
        .into_any()
    }
}

/// The format and the size of an image in the prompt, such as `PNG, 42 KB`.
fn image_says(image: &BlobContent) -> String {
    let kind = image.mime_type.rsplit('/').next().unwrap_or_default();
    let size = human_bytes(image.data.trim_end_matches('=').len() * 3 / 4);
    format!("{}, {size}", kind.to_uppercase())
}

fn too_large() -> String {
    format!("it is larger than {}", human_bytes(MAX_IMAGE_BYTES))
}

/// How much goes along with one message.
pub(super) fn room() -> String {
    format!(
        "Its images and pastes can have {} together",
        human_bytes(MAX_IMAGE_BYTES)
    )
}

/// Says that the image `name` stays out of the prompt, and why.
fn refuse(store: &StoreCell, name: &str, why: &str) {
    store
        .borrow_mut()
        .note(NoticeTone::Warn, format!("{name} is not added: {why}."));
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
    held_line(says, action("Put in prompt", release(true))).child(action("Remove", release(false)))
}

/// A line over the prompt box that says what sending does, and what can be
/// done about it.
pub(super) fn held_line(says: impl Into<String>, press: impl IntoElement) -> Element<Panel> {
    row()
        .gap(Size {
            width: 6.0,
            height: 0.0,
        })
        .align_items(Align::Center)
        .child(
            label(says.into())
                .shrink(1.0)
                .font_size(12.0)
                .text_color(KAGE_MUTED),
        )
        .child(press)
}

pub(super) fn action(name: &'static str, press: impl Fn() + 'static) -> Element<Panel> {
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
                ..Draft::default()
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
