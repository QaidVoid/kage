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
use super::workbench::{ChangeEntry, change_entries};

/// The goal dialog's card width.
pub const GOAL_W: f32 = 480.0;
/// The swarm confirmation's card width.
pub const SWARM_W: f32 = 460.0;
/// The permission mode that asks before every tool call.
pub const ASK_MODE: &str = "ask";
/// The permission mode the swarm dialog suggests instead of ask.
pub const DEFAULT_MODE: &str = "default";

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

/// Counts the items a rewind to before `prompt` drops, with no subagent
/// map and no child sessions to fold in.
///
/// A missing prompt, or one after the end of the session, yields zeros, so
/// a dialog opened on a stale index shows no turns instead of a stale lie.
#[must_use]
pub fn rewind_counts(items: &[TranscriptItem], prompt: usize) -> RewindCounts {
    rewind_plan(items, prompt, &std::collections::BTreeMap::new(), |_| None).0
}

/// Counts what a rewind to before `prompt` drops, and lists the files it
/// leaves changed.
///
/// `agents` is the active session's subagent map and `child_items` reads a
/// child session's transcript items by id, which the store keeps outside
/// the parent. A dropped call that started a subagent takes the child's
/// changed files with it, and a file both changed counts once with both
/// line totals.
#[must_use]
pub fn rewind_plan<F>(
    items: &[TranscriptItem],
    prompt: usize,
    agents: &std::collections::BTreeMap<String, kage_client::Subagent>,
    child_items: F,
) -> (RewindCounts, Vec<ChangeEntry>)
where
    F: Fn(&str) -> Option<Vec<TranscriptItem>>,
{
    let Some(gone) = items.get(prompt..) else {
        return (RewindCounts::default(), Vec::new());
    };
    let calls: Vec<&str> = gone
        .iter()
        .filter_map(|item| match item {
            TranscriptItem::ToolCall(call) => Some(call.tool_call_id.as_str()),
            _ => None,
        })
        .collect();
    let started = started_agents(agents, &calls);
    let mut files = change_entries(gone);
    for (id, agent) in &started {
        let Some(child) = child_items(id) else {
            continue;
        };
        for mut entry in change_entries(&child) {
            if let Some(known) = files.iter_mut().find(|known| known.path == entry.path) {
                known.add += entry.add;
                known.del += entry.del;
                continue;
            }
            entry.by = agent.name.clone();
            files.push(entry);
        }
    }
    let counts = RewindCounts {
        turns: gone
            .iter()
            .filter(|item| matches!(item, TranscriptItem::User { .. }))
            .count(),
        entries: gone
            .iter()
            .filter(|item| !matches!(item, TranscriptItem::TurnEnd { .. }))
            .count(),
        tools: calls.len(),
        agents: started.len(),
        files: files.len(),
    };
    (counts, files)
}

/// The subagents among `agents` that a call in `calls` started, in id
/// order.
///
/// Only a subagent whose announcing call is in the dropped range goes
/// with the rewind; a tool call that started no subagent is not an agent.
#[must_use]
pub fn started_agents<'a>(
    agents: &'a std::collections::BTreeMap<String, kage_client::Subagent>,
    calls: &[&str],
) -> Vec<(&'a String, &'a kage_client::Subagent)> {
    agents
        .iter()
        .filter(|(_, agent)| {
            agent
                .tool_call_id
                .as_deref()
                .is_some_and(|call| calls.contains(&call))
        })
        .collect()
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
                        button("Set goal").primary().on_press(commit)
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
        // In ask mode every worker edit would stop for approval, so the
        // dialog says so and offers to relax the mode first.
        let data = store.borrow();
        let asks_always = data.permission_mode().as_deref() == Some(ASK_MODE);
        let default_name = data
            .composer_option("mode")
            .and_then(|option| {
                option
                    .options
                    .iter()
                    .find(|choice| choice.value == DEFAULT_MODE)
                    .map(|choice| choice.name.clone())
            })
            .unwrap_or_else(|| DEFAULT_MODE.to_owned());
        let ask_name = data
            .composer_option("mode")
            .and_then(|option| {
                option
                    .options
                    .iter()
                    .find(|choice| choice.value == ASK_MODE)
                    .map(|choice| choice.name.clone())
            })
            .unwrap_or_else(|| ASK_MODE.to_owned());
        drop(data);

        let mut body = card(
            SWARM_W,
            SWARM_TITLE,
            "\u{2b9d}",
            ColorToken::SUCCESS_SURFACE,
        )
        .child(label(
            "The agent will split work into many parallel sub-agents, one per item, and merge their results.",
        ));
        if asks_always {
            body = body.child(
                label(format!(
                    "You are in {ask_name}. Every worker edit would stop for approval, so swarms work best with {default_name}."
                ))
                .text_color(ColorToken::TEXT_MUTED),
            );
        }
        body.child(
            row()
                .wrap(true)
                .justify_content(Justify::End)
                .gap(Size {
                    width: 8.0,
                    height: 8.0,
                })
                .child(button("Cancel").on_press({
                    let close = close.clone();
                    move || close.set(false)
                }))
                .child(show(move || asks_always, {
                    let close = close.clone();
                    let store = Rc::clone(&store);
                    let name = default_name.clone();
                    move || {
                        let close = close.clone();
                        let store = Rc::clone(&store);
                        let name = name.clone();
                        button(format!("Enable with {name}"))
                            .max_width(pct(100.0))
                            .on_press(move || {
                                let mut data = store.borrow_mut();
                                data.set_permission(DEFAULT_MODE);
                                data.set_option("swarm", "on");
                                close.set(false);
                            })
                    }
                }))
                .child({
                    let close = close.clone();
                    let store = Rc::clone(&store);
                    button("Enable swarm").primary().on_press(move || {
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
    let toasts = state.toasts.clone();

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
        let (counts, files) = match session {
            Some(session) => {
                let agents = &session.agents;
                let read = Rc::clone(&store);
                rewind_plan(&session.items, prompt, agents, move |id| {
                    read.borrow()
                        .state()
                        .session(id)
                        .map(|child| child.items.clone())
                })
            }
            None => (RewindCounts::default(), Vec::new()),
        };
        let chips = rewind_chips(counts.turns, counts.entries, counts.tools, counts.agents);
        let mut chip_row = row().wrap(true).gap(Size {
            width: 6.0,
            height: 6.0,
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

        let preview = column()
            .gap(Size {
                width: 0.0,
                height: 12.0,
            })
            .child(
                panel()
                    .padding(px(10.0))
                    .background(ColorToken::SURFACE_HOVER)
                    .child(scroll(label(quote)).max_height(px(96.0))),
            )
            .child(chip_row)
            .child({
                let mut box_col = column().gap(Size {
                    width: 0.0,
                    height: 4.0,
                });
                box_col = box_col.child(label(FILES_NOTE)).child(
                    label("restoring them stays with the TUI rewind plugin")
                        .text_size(11.0)
                        .text_color(ColorToken::TEXT_MUTED),
                );
                for file in files {
                    box_col = box_col.child(
                        row()
                            .gap(Size {
                                width: 8.0,
                                height: 0.0,
                            })
                            .align_items(Align::Center)
                            .child(label(if file.created { "\u{2b9a}" } else { "\u{25a4}" }))
                            .child(
                                label(file.path.clone())
                                    .text_size(12.0)
                                    .text_color(ColorToken::TEXT)
                                    .grow(1.0)
                                    .min_width(px(0.0)),
                            )
                            .child(
                                label(format!("-{}", file.del))
                                    .text_size(11.0)
                                    .text_color(ColorToken::ERROR),
                            )
                            .child(
                                label(format!("+{}", file.add))
                                    .text_size(11.0)
                                    .text_color(ColorToken::SUCCESS),
                            ),
                    );
                }
                panel()
                    .padding(px(10.0))
                    .border(1.0)
                    .border_color(ColorToken::BORDER)
                    .corner_radius(10.0)
                    .child(box_col)
            })
            .child(label(REWIND_NOTE).text_color(ColorToken::TEXT_MUTED));
        card(REWIND_W, REWIND_TITLE, "\u{21b6}", ColorToken::INFO_SURFACE)
            .max_height(pct(92.0))
            .child(scroll(preview).min_height(px(0.0)))
            .child(
                row()
                    .shrink(0.0)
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
                        let toasts = toasts.clone();
                        button("Rewind").primary().on_press(move || {
                            let running = {
                                let data = store.borrow();
                                data.active_session()
                                    .is_some_and(|session| session.running || session.in_turn)
                            };
                            if running {
                                toasts.show_toast(
                                    smudge::widgets::Toast::new(
                                        "Interrupt the running turn before rewinding",
                                    )
                                    .kind(smudge::widgets::ToastKind::Warning),
                                );
                                return;
                            }
                            if store.borrow_mut().rewind(prompt) {
                                close.set(false);
                            }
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
