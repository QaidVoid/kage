//! The shell's three modal dialogs in smudge: setting a goal, confirming
//! swarm mode and rewinding a session.
//!
//! Each dialog reads one `RwSignal<bool>` from [`AppState`] and writes the
//! store inside its action handler. Smudge's `modal` owns the backdrop, the
//! focus trap and Escape, so closing a dialog is just writing `false` to its
//! signal. The bodies and the labels are pure helpers, so a headless test can
//! pin the words the dialogs say without a window.

use std::rc::Rc;

use kage_client::{TranscriptItem, unquote_and_trim};
use smudge::core::input::{Handled, Key, KeyEvent};
use smudge::prelude::*;

use super::bridge::AppState;
use super::workbench::change_entries;

/// The goal dialog's card width.
pub const GOAL_W: f32 = 480.0;
/// The swarm confirmation's card width.
pub const SWARM_W: f32 = 460.0;
/// The rewind confirmation's card width.
pub const REWIND_W: f32 = 560.0;

/// The goal dialog's title.
pub const GOAL_TITLE: &str = "Set a goal";
/// The swarm confirmation's title.
pub const SWARM_TITLE: &str = "Enable swarm mode?";
/// The rewind confirmation's title.
pub const REWIND_TITLE: &str = "Rewind to this message?";

/// The goal dialog's input placeholder.
pub const GOAL_PLACEHOLDER: &str = "e.g. all retry tests pass three runs in a row";
/// The note under a rewind's file list.
pub const FILES_NOTE: &str = "Files stay as they are";
/// The rewind warning under the quote.
pub const REWIND_NOTE: &str = "This message and everything after it leave the conversation, and the message goes back in the composer.";

/// One count chip of a rewind preview, as `n` and its noun.
#[must_use]
pub fn counted(n: usize, one: &str, many: &str) -> String {
    format!("{n} {}", if n == 1 { one } else { many })
}

/// The chips a rewind shows: turns, entries, tool calls, agents and files.
///
/// Agents only show when the preview found one; files always show, warning
/// when a dropped tool call changed any.
#[must_use]
pub fn rewind_chips(turns: usize, entries: usize, tools: usize, agents: usize) -> Vec<String> {
    let mut chips = vec![
        counted(turns, "turn", "turns"),
        counted(entries, "entry", "entries"),
        counted(tools, "tool call", "tool calls"),
    ];
    if agents > 0 {
        chips.push(counted(agents, "agent", "agents"));
    }
    chips
}

/// The file chip a rewind shows: the count, or `0 files`.
#[must_use]
pub fn rewind_file_chip(files: usize) -> String {
    if files == 0 {
        "0 files".to_owned()
    } else {
        counted(files, "file", "files")
    }
}

/// What rewinding before item `prompt` drops from the active session.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct RewindCounts {
    /// The prompts from the rewind point on.
    pub turns: usize,
    /// The transcript items from it on, turn boundaries aside.
    pub entries: usize,
    /// The tool calls among them.
    pub tools: usize,
    /// The subagents those calls started.
    pub agents: usize,
    /// The files the dropped calls changed, in the active session.
    pub files: usize,
}

/// Counts the items a rewind to before `prompt` drops.
///
/// A missing prompt, or one after the end of the session, yields zeros, so
/// a dialog opened on a stale index shows no turns instead of a stale lie.
#[must_use]
pub fn rewind_counts(items: &[TranscriptItem], prompt: usize) -> RewindCounts {
    let Some(gone) = items.get(prompt..) else {
        return RewindCounts::default();
    };
    let mut counts = RewindCounts {
        turns: gone
            .iter()
            .filter(|item| matches!(item, TranscriptItem::User { .. }))
            .count(),
        entries: gone
            .iter()
            .filter(|item| !matches!(item, TranscriptItem::TurnEnd { .. }))
            .count(),
        tools: gone
            .iter()
            .filter(|item| matches!(item, TranscriptItem::ToolCall(_)))
            .count(),
        ..RewindCounts::default()
    };
    let mut agents = Vec::new();
    for item in gone {
        if let TranscriptItem::ToolCall(call) = item
            && !agents.contains(&call.tool_call_id)
        {
            agents.push(call.tool_call_id.clone());
        }
    }
    counts.agents = agents.len();
    counts.files = change_entries(gone).len();
    counts
}

/// The quoted prompt a rewind dialog shows, trimmed and unquoted.
#[must_use]
pub fn rewind_quote(text: &str) -> String {
    unquote_and_trim(text).to_owned()
}

fn card(width: f32, title: &str, badge: &'static str, tint: ColorToken) -> Element<Panel> {
    column()
        .width(px(width))
        .max_width(pct(94.0))
        .padding(px(20.0))
        .gap(Size {
            width: 0.0,
            height: 12.0,
        })
        .background(ColorToken::SURFACE)
        .border(1.0)
        .border_color(ColorToken::BORDER)
        .corner_radius(RadiusToken::LARGE)
        .accessible_label(title)
        .child(
            row()
                .gap(Size {
                    width: 10.0,
                    height: 0.0,
                })
                .align_items(Align::Center)
                .child(
                    panel()
                        .width(px(28.0))
                        .height(px(28.0))
                        .align_items(Align::Center)
                        .justify_content(Justify::Center)
                        .background(tint)
                        .corner_radius(7.0)
                        .child(label(badge).text_size(13.0)),
                )
                .child(label(title).text_size(18.0).weight(FontWeight::SEMI_BOLD)),
        )
}

/// The goal dialog: a target badge, a text field and Cancel/Set goal.
#[must_use]
pub fn goal_dialog(state: &AppState) -> impl IntoElement {
    let open = state.goal_dialog_open.clone();
    let close = open.clone();
    let store = Rc::clone(&state.store);
    let text = RwSignal::new(
        store
            .borrow()
            .active_session()
            .and_then(|session| {
                session
                    .config_options
                    .iter()
                    .find(|option| option.id == "goal")
                    .map(|option| option.current_value.clone())
            })
            .unwrap_or_default(),
    );

    modal(open, move || {
        let close = close.clone();
        let text = text.clone();
        let store = Rc::clone(&store);
        let commit = {
            let close = close.clone();
            let store = Rc::clone(&store);
            let text = text.clone();
            move || {
                let value = text.get().to_string();
                store.borrow_mut().set_option("goal", &value);
                close.set(false);
            }
        };
        let on_key = {
            let commit = commit.clone();
            move |event: &KeyEvent| {
                if event.pressed && event.key == Key::Enter {
                    commit();
                    return Handled::Yes;
                }
                Handled::No
            }
        };
        card(GOAL_W, GOAL_TITLE, "\u{2316}", ColorToken::ACCENT_TEXT)
            .child(
                label(
                    "The agent keeps working until the goal is met, checking it after each turn.",
                )
                .text_color(ColorToken::TEXT_MUTED),
            )
            .child(
                text_input(text.clone())
                    .placeholder(GOAL_PLACEHOLDER)
                    .on_key_first(on_key)
                    .grow(1.0),
            )
            .child(
                row()
                    .justify_content(Justify::End)
                    .gap(Size {
                        width: 8.0,
                        height: 0.0,
                    })
                    .child(button("Cancel").on_press(move || close.set(false)))
                    .child({
                        let commit = commit.clone();
                        button("Set goal").primary().on_press(move || commit())
                    }),
            )
    })
}

/// The swarm confirmation: a waypoints badge and Cancel/Enable.
#[must_use]
pub fn swarm_dialog(state: &AppState) -> impl IntoElement {
    let open = state.swarm_dialog_open.clone();
    let close = open.clone();
    let store = Rc::clone(&state.store);

    modal(open, move || {
        let close = close.clone();
        let store = Rc::clone(&store);
        card(
            SWARM_W,
            SWARM_TITLE,
            "\u{2b9d}",
            ColorToken::SUCCESS_SURFACE,
        )
        .child(label(
            "The agent will split work into many parallel sub-agents, one per item, and merge their results.",
        ))
        .child(
            row()
                .justify_content(Justify::End)
                .gap(Size {
                    width: 8.0,
                    height: 0.0,
                })
                .child(button("Cancel").on_press({
                    let close = close.clone();
                    move || close.set(false)
                }))
                .child({
                    let close = close.clone();
                    let store = Rc::clone(&store);
                    button("Enable")
                        .primary()
                        .on_press(move || {
                            store.borrow_mut().set_option("swarm", "on");
                            close.set(false);
                        })
                }),
        )
    })
}

/// The rewind confirmation: an undo badge, the quoted prompt, the count
/// chips and Cancel/Rewind.
#[must_use]
pub fn rewind_dialog(state: &AppState) -> impl IntoElement {
    let open = state.rewind_dialog_open.clone();
    let close = open.clone();
    let store = Rc::clone(&state.store);
    let index = state.rewind_index.clone();

    modal(open, move || {
        let close = close.clone();
        let store = Rc::clone(&store);
        let prompt = index.get();
        let data = store.borrow();
        let session = data.active_session();
        let quote = session
            .and_then(|session| session.prompt_ref(prompt))
            .and_then(|item| item.text.clone())
            .map(|text| rewind_quote(&text))
            .unwrap_or_default();
        let counts = session
            .map(|session| rewind_counts(&session.items, prompt))
            .unwrap_or_default();
        let chips = rewind_chips(counts.turns, counts.entries, counts.tools, counts.agents);
        let mut chip_row = row().gap(Size {
            width: 6.0,
            height: 0.0,
        });
        for chip in chips {
            chip_row = chip_row.child(
                panel()
                    .padding_xy(Size {
                        width: 8.0,
                        height: 2.0,
                    })
                    .background(ColorToken::SURFACE_HOVER)
                    .corner_radius(12.0)
                    .child(label(chip).text_size(11.0)),
            );
        }
        chip_row = chip_row.child(
            panel()
                .padding_xy(Size {
                    width: 8.0,
                    height: 2.0,
                })
                .background(if counts.files == 0 {
                    ColorToken::SURFACE_HOVER
                } else {
                    ColorToken::WARNING_SURFACE
                })
                .corner_radius(12.0)
                .child(label(rewind_file_chip(counts.files)).text_size(11.0)),
        );

        card(REWIND_W, REWIND_TITLE, "\u{21b6}", ColorToken::INFO_SURFACE)
            .child(
                panel()
                    .padding(px(10.0))
                    .background(ColorToken::SURFACE_HOVER)
                    .child(label(quote)),
            )
            .child(chip_row)
            .child(
                panel()
                    .padding(px(10.0))
                    .border(1.0)
                    .border_color(ColorToken::BORDER)
                    .corner_radius(10.0)
                    .child(label(FILES_NOTE))
                    .child(
                        label("Restoring them stays with the TUI rewind plugin.")
                            .text_size(11.0)
                            .text_color(ColorToken::TEXT_MUTED),
                    ),
            )
            .child(label(REWIND_NOTE).text_color(ColorToken::TEXT_MUTED))
            .child(
                row()
                    .justify_content(Justify::End)
                    .gap(Size {
                        width: 8.0,
                        height: 0.0,
                    })
                    .child(button("Cancel").on_press({
                        let close = close.clone();
                        move || close.set(false)
                    }))
                    .child({
                        let close = close.clone();
                        let store = Rc::clone(&store);
                        button("Rewind").primary().on_press(move || {
                            store.borrow_mut().rewind(prompt);
                            close.set(false);
                        })
                    }),
            )
    })
}

/// All three dialogs, mounted as one layer over the shell.
#[must_use]
pub fn dialogs(state: &AppState) -> impl IntoElement {
    column()
        .child(goal_dialog(state))
        .child(swarm_dialog(state))
        .child(rewind_dialog(state))
}
