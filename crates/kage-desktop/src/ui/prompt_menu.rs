//! The menu over the prompt that offers commands and files for the word
//! at the caret.
//!
//! The prompt keeps the keyboard while the menu shows: the arrow keys move
//! the mark, Tab and Enter pick the marked row, and Escape closes the menu
//! until the text changes.

use std::cmp::Reverse;
use std::ops::Range;
use std::rc::Rc;

use kage_client::wire::{FsEntry, FsKind, FsListResult, UiCompletion};
use smudge::core::geometry::Rect;
use smudge::core::input::{Handled, Key, KeyEvent, Modifiers};
use smudge::core::semantics::Role;
use smudge::core::theme::ColorValue;
use smudge::core::window::Cursor;
use smudge::prelude::*;
use smudge::text::Truncate;

use super::StoreCell;
use super::bridge::{AppState, TranscriptRow};
use super::composer::{CommandOrigin, SlashCommand, icon, slash_commands};
use super::draft::ComposerDraft;
use super::kage_palette::KAGE_FAINT;
use crate::store::Store;

/// The height of the menu before it scrolls.
const MENU_MAX_H: f32 = 300.0;
/// The height of one row.
const ROW_H: f32 = 34.0;
/// How many files a mention offers at once.
const MAX_FILES: usize = 50;

/// What the word at the caret asks for.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Suggest {
    /// The prompt begins with `/token`, and the caret is in it.
    Slash {
        /// The text after the slash.
        query: String,
    },
    /// The word is `@token`.
    Mention {
        /// The text after the at.
        query: String,
        /// Byte offset of the at in the prompt.
        at: usize,
    },
}

/// What `before`, the prompt up to the caret, asks for, if anything.
#[must_use]
pub fn suggest_for(before: &str) -> Option<Suggest> {
    if let Some(rest) = before.strip_prefix('/')
        && !rest.contains(char::is_whitespace)
    {
        return Some(Suggest::Slash {
            query: rest.to_owned(),
        });
    }
    let at = before.rfind('@')?;
    if at > 0 && !before[..at].ends_with(char::is_whitespace) {
        return None;
    }
    let token = &before[at + 1..];
    if token.contains(char::is_whitespace) {
        return None;
    }
    Some(Suggest::Mention {
        query: token.to_owned(),
        at,
    })
}

/// One row of the menu.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MenuRow {
    /// The leading icon name.
    pub icon: &'static str,
    /// The row's title: `/<name>` or the path.
    pub title: String,
    /// The arguments a command takes, when it takes any.
    pub arguments: &'static str,
    /// What the row does, when that is known.
    pub detail: String,
    /// The trailing badge, when the row carries one.
    pub badge: Option<&'static str>,
    /// What picking the row writes.
    pub pick: MenuPick,
}

/// What one row does when it is picked.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MenuPick {
    /// Write this text in place of the word that starts at `from`.
    Write {
        /// Where the word starts.
        from: usize,
        /// The text that takes its place.
        text: String,
    },
    /// Nothing to pick: the row only says something.
    Nothing,
}

impl MenuPick {
    /// The part of `text` this replaces with the caret at `caret`, and the
    /// text that takes its place. The rest of the word after the caret goes
    /// too.
    fn edit<'a>(&'a self, text: &str, caret: usize) -> Option<(Range<usize>, &'a str)> {
        let Self::Write { from, text: with } = self else {
            return None;
        };
        let after = text.get(caret..)?;
        let end = after.find(char::is_whitespace).unwrap_or(after.len());
        let with = match with.strip_suffix(' ') {
            Some(word) if after[end..].starts_with(char::is_whitespace) => word,
            _ => with,
        };
        Some((*from..caret + end, with))
    }

    /// Whether `text` already says what this writes.
    fn is_written(&self, text: &str, caret: usize) -> bool {
        self.edit(text, caret)
            .is_some_and(|(range, with)| text.get(range) == Some(with.trim_end()))
    }
}

/// The rows of the `commands` that match `query`, case-insensitively, the
/// names that begin with it first: a built-in by its name, the others by
/// their description too.
#[must_use]
pub fn slash_rows(commands: &[SlashCommand], query: &str) -> Vec<MenuRow> {
    let needle = query.to_lowercase();
    let mut matches: Vec<&SlashCommand> = commands
        .iter()
        .filter(|command| {
            command.name.to_lowercase().contains(&needle)
                || (command.origin != CommandOrigin::Builtin
                    && command.detail.to_lowercase().contains(&needle))
        })
        .collect();
    matches.sort_by_key(|command| {
        let name = command.name.to_lowercase();
        Reverse((name == needle, name.starts_with(&needle)))
    });
    matches
        .into_iter()
        .map(|command| {
            let (icon, badge) = match command.origin {
                CommandOrigin::Builtin => ("terminal", None),
                CommandOrigin::Package => ("layout-dashboard", Some("Package")),
                CommandOrigin::Agent => ("slash", Some("Agent")),
            };
            MenuRow {
                icon,
                title: format!("/{}", command.name),
                arguments: command.arguments,
                detail: command.detail.clone(),
                badge,
                pick: MenuPick::Write {
                    from: 0,
                    text: format!("/{} ", command.name),
                },
            }
        })
        .collect()
}

/// The rows for the mention `query` that starts at `at`: the files and
/// folders of `listing` whose path matches, case-insensitively. The path as
/// it was typed comes first, then the names that are the same, then the names
/// and paths that begin with it.
#[must_use]
pub fn mention_rows(listing: &FsListResult, query: &str, at: usize) -> Vec<MenuRow> {
    let needle = query.to_lowercase();
    let mut matches: Vec<&FsEntry> = listing
        .entries
        .iter()
        .filter(|entry| entry.path.to_lowercase().contains(&needle))
        .collect();
    matches.sort_by_cached_key(|entry| {
        let path = entry.path.to_lowercase();
        let name = path.rsplit('/').next().unwrap_or(&path);
        Reverse((
            entry.path == query,
            path == needle,
            name == needle,
            name.starts_with(&needle) || path.starts_with(&needle),
        ))
    });
    matches
        .into_iter()
        .take(MAX_FILES)
        .map(|entry| {
            let folder = entry.kind == FsKind::Directory;
            let (icon, end) = if folder {
                ("folder", "/")
            } else {
                ("file-text", "")
            };
            let title = format!("{}{end}", entry.path);
            let text = format!("@{title}{}", if folder { "" } else { " " });
            MenuRow {
                icon,
                title,
                arguments: "",
                detail: String::new(),
                badge: None,
                pick: MenuPick::Write { from: at, text },
            }
        })
        .collect()
}

/// The rows of what packages offer to follow `before`, without one that
/// would change nothing.
#[must_use]
pub fn completion_rows(offers: &[UiCompletion], before: &str) -> Vec<MenuRow> {
    let mut rows: Vec<MenuRow> = Vec::new();
    for offer in offers {
        let last = before.rsplit(char::is_whitespace).next().unwrap_or(before);
        let replaced = offer.replaces.as_deref().unwrap_or(last);
        let title = if offer.label.is_empty() {
            &offer.value
        } else {
            &offer.label
        };
        if replaced == offer.value || rows.iter().any(|row| row.title == *title) {
            continue;
        }
        rows.push(MenuRow {
            icon: "layout-dashboard",
            title: title.clone(),
            arguments: "",
            detail: offer.detail.clone(),
            badge: Some("Package"),
            pick: MenuPick::Write {
                from: before.len().saturating_sub(replaced.len()),
                text: offer.value.clone(),
            },
        });
    }
    rows
}

/// A row that says why there are no files to offer.
fn note_row(says: &str) -> MenuRow {
    MenuRow {
        icon: "at-sign",
        title: says.to_owned(),
        arguments: "",
        detail: String::new(),
        badge: None,
        pick: MenuPick::Nothing,
    }
}

/// The rows for the prompt `text` with the caret at `caret`: the slash
/// commands, what packages offer, or the files of a mention.
fn rows_for(store: &Store, text: &str, caret: usize) -> Vec<MenuRow> {
    let before = &text[..caret];
    let suggest = suggest_for(before);
    let mut rows = if let Some(Suggest::Slash { query }) = &suggest {
        slash_rows(&slash_commands(store), query)
    } else {
        completion_rows(store.completions(before), before)
    };
    if rows.is_empty()
        && store.active_external_agent().is_none()
        && let Some(Suggest::Mention { query, at }) = &suggest
    {
        let listing = store.active_id().map(|id| store.fs_listing(id));
        rows = match listing {
            None => vec![note_row("Files are listed once the session is open")],
            Some(None) => vec![note_row("Looking up the files of this session")],
            Some(Some(listing)) => mention_rows(listing, query, *at),
        };
    }
    if matches!(rows.as_slice(), [only] if only.pick.is_written(text, caret)) {
        rows.clear();
    }
    rows
}

/// Where the user is in the menu of one prompt text.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Mark {
    Row(usize),
    Closed,
}

/// The menu over the prompt.
#[derive(Clone)]
pub struct PromptMenu {
    draft: ComposerDraft,
    rows: Memo<Vec<MenuRow>>,
    /// The user's place in the menu, and the text it holds for.
    mark: RwSignal<(String, Mark)>,
}

impl PromptMenu {
    /// The menu of `draft` with what `store` knows. `tick` moves with the
    /// store.
    #[must_use]
    pub fn new(
        draft: ComposerDraft,
        store: &Rc<StoreCell>,
        tick: RwSignal<Vec<TranscriptRow>>,
    ) -> Self {
        let mark = RwSignal::new((String::new(), Mark::Row(0)));
        let (store, prompt, at) = (Rc::clone(store), draft.clone(), mark.clone());
        let rows = Memo::new(move || {
            tick.with(|_| ());
            let (text, caret) = prompt.at_caret();
            if at.with(|(held, mark)| *mark == Mark::Closed && *held == text) {
                return Vec::new();
            }
            rows_for(&store.borrow(), &text, caret)
        });
        Self { draft, rows, mark }
    }

    /// Asks for what the menu needs to offer something: the files of the
    /// session when a mention begins, and what packages offer for a text.
    pub(super) fn ask(&self, state: &AppState) {
        let (store, active) = (&state.store, state.active_session.clone());
        let draft = self.draft.clone();
        let mention = Memo::new(move || {
            let (text, caret) = draft.at_caret();
            match suggest_for(&text[..caret]) {
                Some(Suggest::Mention { at, .. }) => active.get().map(|session| (session, at)),
                _ => None,
            }
        });
        let lister = Rc::clone(store);
        RenderEffect::new(move || {
            let external = lister.borrow().active_external_agent().is_some();
            if mention.get().is_some() && !external {
                lister.borrow_mut().fs_list(".");
            }
        });
        let (draft, store) = (self.draft.clone(), Rc::clone(store));
        let tick = state.transcript_rows.clone();
        RenderEffect::new(move || {
            tick.with(|_| ());
            let (text, caret) = draft.at_caret();
            let wanted = store.borrow().wants_completions(&text[..caret]);
            if wanted {
                store.borrow_mut().complete(&text[..caret]);
            }
        });
    }

    /// The marked row.
    fn marked(&self) -> usize {
        let text = self.draft.at_caret().0;
        let last = self.rows.with(Vec::len).saturating_sub(1);
        self.mark.with(|(held, mark)| match mark {
            Mark::Row(at) if *held == text => (*at).min(last),
            _ => 0,
        })
    }

    fn set_mark(&self, mark: Mark) {
        self.mark.set((self.draft.at_caret().0, mark));
    }

    /// Closes the menu until the text changes. Reports whether it showed.
    pub(super) fn close(&self) -> bool {
        let shows = self.rows.with(|rows| !rows.is_empty());
        if shows {
            self.set_mark(Mark::Closed);
        }
        shows
    }

    /// Takes the keys of the menu while it shows. Enter on a row that is
    /// written out already is left to the prompt, which sends it.
    pub(super) fn key(&self, event: &KeyEvent) -> Handled {
        let count = self.rows.with(Vec::len);
        if count == 0 || event.modifiers != Modifiers::default() {
            return Handled::No;
        }
        let marked = self.marked();
        match event.key {
            Key::ArrowDown => self.set_mark(Mark::Row((marked + 1) % count)),
            Key::ArrowUp => self.set_mark(Mark::Row((marked + count - 1) % count)),
            Key::Tab => {
                self.pick(marked);
            }
            Key::Enter => {
                let (text, caret) = self.draft.at_caret();
                let written = self
                    .rows
                    .with(|rows| rows[marked].pick.is_written(&text, caret));
                if written || !self.pick(marked) {
                    return Handled::No;
                }
            }
            _ => return Handled::No,
        }
        Handled::Yes
    }

    /// Writes what the row at `index` stands for. Reports whether it stands
    /// for anything.
    fn pick(&self, index: usize) -> bool {
        let (text, caret) = self.draft.at_caret();
        let row = self.rows.with(|rows| rows.get(index).cloned());
        let Some(edit) = row.as_ref().and_then(|row| row.pick.edit(&text, caret)) else {
            return false;
        };
        self.draft.splice(edit.0, edit.1);
        true
    }

    /// The menu, or nothing while it has no rows.
    pub(super) fn view(&self) -> AnyElement {
        let (menu, rows) = (self.clone(), self.rows.clone());
        show(
            move || rows.with(|rows| !rows.is_empty()),
            move || {
                let (rows, menu) = (menu.rows.clone(), menu.clone());
                let list = for_each(
                    move || rows.get().into_iter().enumerate().collect::<Vec<_>>(),
                    |(index, row)| (*index, row.title.clone()),
                    move |(index, row)| menu.row(index, row),
                )
                .column()
                .gap(Size {
                    width: 0.0,
                    height: 2.0,
                });
                panel()
                    .column()
                    .width(pct(100.0))
                    .padding_xy(Size {
                        width: 8.0,
                        height: 6.0,
                    })
                    .child(scroll(list).max_height(px(MENU_MAX_H)))
            },
        )
        .into_any()
    }

    fn row(&self, index: usize, row: MenuRow) -> Element<Panel> {
        let line = smudge::prelude::row()
            .width(pct(100.0))
            .height(px(ROW_H))
            .gap(Size {
                width: 8.0,
                height: 0.0,
            })
            .align_items(Align::Center)
            .padding_xy(Size {
                width: 8.0,
                height: 0.0,
            })
            .corner_radius(6.0)
            .keeps_focus()
            .child(icon(row.icon, ColorToken::TEXT_MUTED, 14.0));
        if row.pick == MenuPick::Nothing {
            return line.child(label(row.title).font_size(12.5).text_color(KAGE_FAINT));
        }
        let (menu, is_marked) = (self.clone(), {
            let menu = self.clone();
            move || menu.marked() == index
        });
        let (fill, reveal) = (is_marked.clone(), is_marked.clone());
        let small = |text: String| label(text).font_size(11.0).text_color(KAGE_FAINT);
        line.role(Role::MenuItem)
            .accessible_label(row.title.clone())
            .accessible_selected(is_marked)
            .background(move || {
                if fill() {
                    ColorValue::from(ColorToken::SURFACE_HOVER)
                } else {
                    ColorValue::from(Color::TRANSPARENT)
                }
            })
            .hover(|patch| patch.background(ColorToken::SURFACE_HOVER))
            .reveal(move || reveal().then_some(Rect::new(0.0, 0.0, 1.0, ROW_H)))
            .cursor(Cursor::Pointer)
            .on_press(move || {
                menu.pick(index);
            })
            .child(
                label(row.title)
                    .font_size(12.5)
                    .font_family(FontFamily::Monospace)
                    .max_lines(Some(1))
                    .truncate(Truncate::Middle)
                    .shrink(1.0),
            )
            .child(small(row.arguments.to_owned()).font_family(FontFamily::Monospace))
            .child(spacer().grow(1.0))
            .child(
                small(row.detail)
                    .max_lines(Some(1))
                    .truncate(Truncate::End)
                    .shrink(1.0),
            )
            .children(row.badge.map(|badge| small(badge.to_owned())))
    }
}
