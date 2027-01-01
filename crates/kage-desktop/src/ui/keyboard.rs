//! The keys of the shell: running what a key press stands for, and the
//! Keyboard page of the settings, where a key changes by pressing the new
//! one.

use std::cell::Cell;
use std::rc::Rc;

use kage_client::wire::NoticeTone;
use kage_core::keymap::{DESKTOP_COMMANDS, Key};
use smudge::core::input::{self, Handled, KeyEvent};
use smudge::core::semantics::Role;
use smudge::core::style::Edges;
use smudge::core::theme::ColorValue;
use smudge::core::window::Cursor;
use smudge::prelude::*;

use super::StoreCell;
use super::bridge::{AppState, PaletteAction, SettingsState};
use super::kage_palette::{
    KAGE_ACCENT, KAGE_ACCENT_SOFT, KAGE_DANGER, KAGE_FAINT, KAGE_FILL, KAGE_HOVER, KAGE_INK,
    KAGE_MUTED, KAGE_SUBTLE,
};
use super::settings::{
    KEY_CAP_RADIUS, Press, Section, SettingRow, VIM_ROWS, form_button, mono_text, rebuild_on,
    settings_box, settings_group,
};
use super::theme::FOCUS_INSIDE;
use crate::shortcuts::{Shortcut, Shortcuts, key_label, key_of};

/// A command whose new key the Keyboard page waits for.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Recording {
    /// What the key will run.
    pub rhs: String,
    /// The key pressed last.
    pub key: Option<Key>,
}

/// The actions of the shell a session has to be open for.
fn needs_session(action: PaletteAction) -> bool {
    matches!(
        action,
        PaletteAction::Swarm
            | PaletteAction::Plan
            | PaletteAction::Goal
            | PaletteAction::Agents
            | PaletteAction::Changes
    )
}

/// Runs what a shortcut stands for: a command of the shell, or one of a
/// package.
pub(super) fn run(state: &Rc<AppState>, rhs: &str) {
    if let Some(action) = PaletteAction::ALL
        .into_iter()
        .find(|action| action.binding() == rhs)
    {
        let mut store = state.store.borrow_mut();
        if needs_session(action) && store.active_session().is_none() {
            store.note(NoticeTone::Info, "Open a session first");
            return;
        }
        drop(store);
        super::palette::run_action(state, action);
        return;
    }
    match rhs {
        "action:OpenCommandPalette" => state.shortcuts().run("palette"),
        "action:BeginSearch" => state.shortcuts().run("find"),
        "action:CyclePermissionMode" => state.shortcuts().run("cycle-mode"),
        "quit" => state.shortcuts().run("quit"),
        line => {
            let (name, args) = line.split_once(' ').unwrap_or((line, ""));
            let mut store = state.store.borrow_mut();
            store.run_package_command(name, args.trim());
        }
    }
}

/// Handles a key press while the Keyboard page waits for a new key, and
/// says whether it did.
pub(super) fn record(state: &SettingsState, event: &KeyEvent) -> Handled {
    let Some(recording) = state.recording.get() else {
        return Handled::No;
    };
    if Section::at(state.settings_section.get()) != Section::Keyboard {
        state.recording.set(None);
        return Handled::No;
    }
    if !event.pressed || event.repeat {
        return Handled::Yes;
    }
    let plain = event.modifiers == input::Modifiers::default();
    match (&event.key, recording.key) {
        (input::Key::Escape, _) if plain => state.recording.set(None),
        (input::Key::Enter, Some(key)) if plain => {
            save(
                &state.store,
                &state.keys,
                &state.recording,
                key,
                &recording.rhs,
            );
        }
        (input::Key::Enter, None) if plain => {}
        _ => {
            if let Some(key) = key_of(event) {
                state.recording.set(Some(Recording {
                    key: Some(key),
                    ..recording
                }));
            }
        }
    }
    Handled::Yes
}

/// Makes `key` the key of `rhs`, unless it cannot be used.
fn save(
    store: &Rc<StoreCell>,
    keys: &RwSignal<Shortcuts>,
    recording: &RwSignal<Option<Recording>>,
    key: Key,
    rhs: &str,
) {
    let now = keys.get();
    if now.check(key, rhs, true).is_err() {
        return;
    }
    recording.set(None);
    if !now.of(rhs).any(|shortcut| shortcut.key == key) {
        change(store, keys, &now.rebind(key, rhs));
    }
}

fn change(store: &Rc<StoreCell>, keys: &RwSignal<Shortcuts>, edits: &[(Key, Option<String>)]) {
    store.borrow_mut().save_shortcuts(edits);
    keys.update(|keys| keys.apply(edits));
}

/// The key cap of what `rhs` names, which follows the key. Nothing shows
/// while no key runs it.
pub(super) fn live_cap<E: IntoElement>(
    keys: &RwSignal<Shortcuts>,
    rhs: &'static str,
    cap: impl Fn(String) -> E + 'static,
) -> Element<Slot> {
    let keys = keys.clone();
    for_each(
        move || keys.with(|keys| keys.label(rhs)).into_iter().collect(),
        String::clone,
        cap,
    )
}

/// A row of the page: what a key runs and its name.
struct Command {
    rhs: String,
    name: String,
}

/// Everything a key can run: the commands of the shell, those of the
/// packages, then what else a key runs now. A browser page cannot close
/// its own tab, so it offers no key to quit.
fn commands(store: &StoreCell, keys: &Shortcuts) -> Vec<Command> {
    let mut commands: Vec<Command> = DESKTOP_COMMANDS
        .iter()
        .filter(|command| command.rhs != "quit" || cfg!(not(target_arch = "wasm32")))
        .map(|command| Command {
            rhs: command.rhs.to_owned(),
            name: command.label.to_owned(),
        })
        .collect();
    let packages = store.borrow();
    let names = packages.package_commands().iter().map(|c| c.name.as_str());
    for rhs in names.chain(keys.all().iter().map(|shortcut| shortcut.rhs.as_str())) {
        let known = DESKTOP_COMMANDS.iter().any(|command| command.rhs == rhs);
        if !known && !commands.iter().any(|command| command.rhs == rhs) {
            commands.push(Command {
                rhs: rhs.to_owned(),
                name: format!("/{rhs}"),
            });
        }
    }
    commands
}

/// The Keyboard page: the shortcuts to change, then the keys that stay.
pub(super) fn page(
    store: &Rc<StoreCell>,
    keys: &RwSignal<Shortcuts>,
    recording: &RwSignal<Option<Recording>>,
    tick: &RwSignal<u64>,
) -> AnyElement {
    recording.set(None);
    let table = {
        let (watched, watched_store) = (keys.clone(), Rc::clone(store));
        let watched_recording = recording.clone();
        let tick = tick.clone();
        let (store, keys, recording) = (Rc::clone(store), keys.clone(), recording.clone());
        let revision = Cell::new(0_u64);
        let seen = std::cell::RefCell::new(None);
        rebuild_on(
            move || {
                let _ = tick.get();
                let shown = (
                    watched.get(),
                    watched_recording.get(),
                    watched_store.borrow().package_commands().to_vec(),
                );
                let mut seen = seen.borrow_mut();
                if seen.as_ref() != Some(&shown) {
                    *seen = Some(shown);
                    revision.set(revision.get() + 1);
                }
                revision.get().to_string()
            },
            move || shortcut_table(&store, &keys, &recording).into_any(),
        )
    };
    let prefs = {
        let (store, tick) = (Rc::clone(store), tick.clone());
        move || {
            tick.get();
            let store = store.borrow();
            (store.prefs().enter_sends, store.prefs().vim)
        }
    };
    let (key, watched) = (prefs.clone(), keys.clone());
    let fixed = rebuild_on(
        move || {
            let taken = ["Ctrl Enter", "Shift Enter", "Shift Tab"]
                .map(|label| watched.with(|keys| keys.has(label)));
            format!("{:?}|{taken:?}", key())
        },
        {
            let keys = keys.clone();
            move || {
                let (enter_sends, vim) = prefs();
                keys.with(|keys| fixed_tables(enter_sends, vim, keys))
            }
        },
    );
    column()
        .child(settings_group(
            "Shortcuts",
            column()
                .gap(Size {
                    width: 0.0,
                    height: 8.0,
                })
                .child(
                    label(
                        "Select a shortcut and press its new key. \
                         The terminal uses the same key where it has the same command.",
                    )
                    .font_size(12.0)
                    .text_color(KAGE_MUTED),
                )
                .child(table),
        ))
        .child(fixed)
        .into_any()
}

/// The keys that stay: those of the prompt and of vim mode. A key of the
/// prompt that a shortcut of `keys` took is not listed.
fn fixed_tables(enter_sends: bool, vim: bool, keys: &Shortcuts) -> AnyElement {
    let prompt = [
        SettingRow {
            label: "Send",
            keys: if enter_sends { "Enter" } else { "Ctrl Enter" },
        },
        SettingRow {
            label: "Steer a running turn",
            keys: if enter_sends { "Ctrl Enter" } else { "" },
        },
        SettingRow {
            label: "New line",
            keys: if enter_sends { "Shift Enter" } else { "Enter" },
        },
        SettingRow {
            label: "Next permission mode",
            keys: "Shift Tab",
        },
        SettingRow {
            label: "Stop the running turn",
            keys: "Esc Esc",
        },
        SettingRow {
            label: "Answer the approval in focus",
            keys: "1 2 3 Y S A N",
        },
    ];
    let kept: Vec<SettingRow> = prompt
        .into_iter()
        .filter(|row| !row.keys.is_empty() && !keys.has(row.keys))
        .collect();
    column()
        .child(settings_group("Prompt", fixed_rows(&kept)))
        .child(settings_group(
            if vim {
                "Vim mode (on)"
            } else {
                "Vim mode (turn it on under General)"
            },
            fixed_rows(&VIM_ROWS),
        ))
        .into_any()
}

fn caps(text: &str) -> Element<Panel> {
    let mut caps = row().wrap(true).justify_content(Justify::End).gap(Size {
        width: 4.0,
        height: 4.0,
    });
    for key in text.split_ascii_whitespace() {
        caps = caps.child(
            panel()
                .padding_xy(Size {
                    width: 6.0,
                    height: 1.0,
                })
                .background(KAGE_FILL)
                .border(1.0)
                .border_color(KAGE_SUBTLE)
                .corner_radius(KEY_CAP_RADIUS)
                .child(mono_text(key, 10.5).text_color(KAGE_MUTED)),
        );
    }
    caps
}

fn table_row() -> Element<Panel> {
    row()
        .min_height(px(38.0))
        .padding_xy(Size {
            width: 16.0,
            height: 8.0,
        })
        .border_edges(Edges {
            top: 1.0,
            right: 0.0,
            bottom: 0.0,
            left: 0.0,
        })
        .border_color(KAGE_SUBTLE)
        .gap(Size {
            width: 12.0,
            height: 0.0,
        })
        .align_items(Align::Center)
}

/// One table of keys that cannot change.
fn fixed_rows(rows: &[SettingRow]) -> Element<Panel> {
    let mut table = settings_box();
    for binding in rows {
        table = table.child(
            table_row()
                .child(label(binding.label).font_size(13.0).grow(1.0))
                .child(caps(binding.keys).max_width(pct(55.0))),
        );
    }
    table
}

fn shortcut_table(
    store: &Rc<StoreCell>,
    keys: &RwSignal<Shortcuts>,
    recording: &RwSignal<Option<Recording>>,
) -> Element<Panel> {
    let now = keys.get();
    let waiting = recording.get();
    let mut table = settings_box();
    for command in commands(store, &now) {
        let waiting = waiting.as_ref().filter(|w| w.rhs == command.rhs);
        table = table.child(match waiting {
            Some(waiting) => recording_row(store, keys, recording, &command.name, waiting),
            None => shortcut_row(store, keys, recording, &command, &now),
        });
    }
    table
}

fn shortcut_row(
    store: &Rc<StoreCell>,
    keys: &RwSignal<Shortcuts>,
    recording: &RwSignal<Option<Recording>>,
    command: &Command,
    now: &Shortcuts,
) -> Element<Panel> {
    let held: Vec<&Shortcut> = now.of(&command.rhs).collect();
    let yours = held.iter().any(|shortcut| shortcut.is_yours());
    let owner = if yours {
        "Yours"
    } else {
        held.first().and_then(|held| held.package()).unwrap_or("")
    };
    let shown = held
        .iter()
        .map(|shortcut| key_label(shortcut.key))
        .collect::<Vec<_>>();
    let described = match shown.as_slice() {
        [] => format!("{}, no key", command.name),
        shown => format!("{}, {}", command.name, shown.join(" or ")),
    };
    let start = {
        let (recording, rhs) = (recording.clone(), command.rhs.clone());
        move || {
            recording.set(Some(Recording {
                rhs: rhs.clone(),
                key: None,
            }));
        }
    };
    let mut line = table_row()
        .hover(|patch| patch.background(KAGE_HOVER))
        .class(FOCUS_INSIDE)
        .activate_on_keys()
        .role(Role::Button)
        .accessible_label(described)
        .cursor(Cursor::Pointer)
        .on_press(start)
        .child(label(command.name.clone()).font_size(13.0).grow(1.0))
        .child(
            label(owner.to_owned())
                .font_size(12.0)
                .text_color(KAGE_FAINT),
        );
    if yours {
        let (store, keys, rhs) = (Rc::clone(store), keys.clone(), command.rhs.clone());
        line = line.child(
            form_button("Reset", Press::Plain, move || {
                let edits = keys.get().reset(&rhs);
                change(&store, &keys, &edits);
            })
            .accessible_label(format!("Reset {}", command.name)),
        );
    }
    if shown.is_empty() {
        line = line.child(label("No key").font_size(12.0).text_color(KAGE_FAINT));
    }
    for keys in shown {
        line = line.child(caps(&keys));
    }
    line
}

fn recording_row(
    store: &Rc<StoreCell>,
    keys: &RwSignal<Shortcuts>,
    recording: &RwSignal<Option<Recording>>,
    name: &str,
    waiting: &Recording,
) -> Element<Panel> {
    let enter_sends = store.borrow().prefs().enter_sends;
    let checked = waiting.key.map(|key| {
        (
            key,
            keys.with(|keys| keys.check(key, &waiting.rhs, enter_sends)),
        )
    });
    let (note, tone) = match &checked {
        None => ("Esc cancels.".to_owned(), ColorValue::from(KAGE_MUTED)),
        Some((_, Ok(note))) => (note.clone(), ColorValue::from(KAGE_INK)),
        Some((_, Err(reason))) => (reason.clone(), ColorValue::from(KAGE_DANGER)),
    };
    let mut line = row()
        .align_items(Align::Center)
        .gap(Size {
            width: 12.0,
            height: 0.0,
        })
        .child(label(name.to_owned()).font_size(13.0).grow(1.0));
    line = match waiting.key {
        Some(key) => line.child(caps(&key_label(key))),
        None => line.child(
            label("Press the new key")
                .font_size(12.0)
                .text_color(KAGE_ACCENT),
        ),
    };
    if let Some((key, Ok(_))) = checked {
        let (store, keys, recording) = (Rc::clone(store), keys.clone(), recording.clone());
        let rhs = waiting.rhs.clone();
        line = line.child(form_button("Save", Press::Primary, move || {
            save(&store, &keys, &recording, key, &rhs);
        }));
    }
    let cancel = recording.clone();
    line = line.child(form_button("Cancel", Press::Plain, move || {
        cancel.set(None);
    }));
    column()
        .padding_xy(Size {
            width: 16.0,
            height: 8.0,
        })
        .gap(Size {
            width: 0.0,
            height: 4.0,
        })
        .background(KAGE_ACCENT_SOFT)
        .focusable()
        .autofocus()
        .child(line)
        .child(label(note).font_size(12.0).text_color(tone))
}
