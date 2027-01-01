//! The shell's modal dialogs in smudge: setting a goal, confirming swarm
//! mode, rewinding a session and what package commands ask.
//!
//! Each of the shell's own dialogs reads one `RwSignal<bool>` from [`AppState`] and writes the
//! store inside its action handler. Smudge's `modal` owns the backdrop, the
//! focus trap and Escape, so closing a dialog is just writing `false` to its
//! signal. The bodies and the labels are pure helpers, so a headless test can
//! pin the words the dialogs say without a window.

use std::path::Path;
use std::rc::Rc;

use kage_client::wire::{ChangedFiles, RewindWhat};
use kage_client::{TranscriptItem, unquote_and_trim};
use kage_core::permissions::PermissionMode;
use smudge::core::geometry::Corners;
use smudge::core::input::{Handled, Key, KeyEvent};
use smudge::core::style::Edges;
use smudge::core::window::Cursor;
use smudge::prelude::*;
use smudge::text::text_area;
use smudge::widgets::Toasts;

use super::StoreCell;
use super::bridge::AppState;
use super::kage_palette::{
    KAGE_ACCENT, KAGE_ACCENT_SOFT, KAGE_BG, KAGE_DONE, KAGE_DONE_SOFT, KAGE_FAINT, KAGE_FILL,
    KAGE_INK_STRONG, KAGE_MUTED, KAGE_SUBTLE, KAGE_SURFACE, KAGE_WARN, KAGE_WARN_SOFT,
};
use super::pickers::choice_picker;
use super::workbench::{ChangeEntry, add_change, change_entries};
use crate::package_dialog::{DialogBody, PackageDialog};
use crate::store::RewindAsk;

/// The goal dialog's card width.
pub const GOAL_W: f32 = 480.0;
/// The swarm confirmation's card width.
pub const SWARM_W: f32 = 460.0;
/// The permission mode that asks before every edit.
pub const ASK_MODE: PermissionMode = PermissionMode::Ask;
/// The permission mode the swarm dialog suggests instead of ask.
pub const DEFAULT_MODE: PermissionMode = PermissionMode::AcceptEdits;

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
/// The note over the files a rewind can put back.
pub const FILES_BACK: &str = "These files can go back to how they were before this message";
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

/// Counts what a rewind to before `prompt` drops, and lists the files its
/// calls changed.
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
            entry.by = agent.name.clone();
            add_change(&mut files, entry);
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

/// The height of a dialog card's badge tile.
const BADGE_D: f32 = 28.0;
/// The height of a dialog footer button.
const FOOT_BUTTON_H: f32 = 26.0;
/// The space above a dialog's footer row, as the reference stacks them.
const FOOT_GAP: f32 = 20.0;

fn dialog_icon(name: &'static str, tint: ColorToken) -> impl IntoElement {
    let source: Rc<std::cell::RefCell<Option<smudge::image::ImageSource>>> =
        Rc::new(std::cell::RefCell::new(None));
    let make = {
        let source = Rc::clone(&source);
        move || {
            let mut slot = source.borrow_mut();
            let image_source = slot
                .get_or_insert_with(|| super::brand::icon_image(name))
                .clone();
            image(move || image_source.image())
                .tint(tint)
                .width(px(14.0))
                .height(px(14.0))
        }
    };
    row()
        .width(px(14.0))
        .height(px(14.0))
        .align_items(Align::Center)
        .justify_content(Justify::Center)
        .child(make())
}

/// A dialog card's badge tile: the tinted square with the glyph in it.
fn dialog_badge(icon_name: &'static str, fg: ColorToken, bg: ColorToken) -> Element<Panel> {
    panel()
        .width(px(BADGE_D))
        .height(px(BADGE_D))
        .align_items(Align::Center)
        .justify_content(Justify::Center)
        .background(bg)
        .corner_radius(8.0)
        .child(dialog_icon(icon_name, fg))
}

/// A dialog footer button: 26px tall with a 12px medium label, plain or
/// primary.
fn foot_button(label_text: String, primary: bool, on_press: impl Fn() + 'static) -> Element<Panel> {
    let ink = if primary {
        ColorToken::ACCENT_TEXT
    } else {
        ColorToken::TEXT
    };
    let mut press = button("")
        .height(px(FOOT_BUTTON_H))
        .padding_xy(Size {
            width: 10.0,
            height: 4.0,
        })
        .corner_radius(8.0)
        .accessible_label(label_text.clone())
        .child(
            label(label_text)
                .font_size(12.0)
                .font_weight(500)
                .text_color(ink),
        );
    if primary {
        press = press.primary();
    }
    press.cursor(Cursor::Pointer).on_press(on_press)
}

fn card(width: f32, title: impl Into<String>, badge: Element<Panel>) -> Element<Panel> {
    let title = title.into();
    column()
        .width(px(width))
        .max_width(pct(94.0))
        .padding_xy(Size {
            width: 18.0,
            height: 16.0,
        })
        .gap(Size {
            width: 0.0,
            height: 0.0,
        })
        .background(KAGE_BG)
        .border(1.0)
        .border_color(ColorToken::BORDER)
        .corner_radius(12.0)
        .accessible_label(title.clone())
        .child(
            row()
                .gap(Size {
                    width: 10.0,
                    height: 0.0,
                })
                .align_items(Align::Center)
                .padding_edges(Edges {
                    top: 0.0,
                    right: 0.0,
                    bottom: 16.0,
                    left: 0.0,
                })
                .child(badge)
                .child(
                    label(title)
                        .font_size(16.0)
                        .font_weight(600)
                        .text_color(KAGE_INK_STRONG),
                ),
        )
}

/// A count chip of the rewind preview: the label on its soft fill.
fn count_chip(text: String, fg: ColorToken, bg: ColorToken) -> Element<Panel> {
    panel()
        .padding_xy(Size {
            width: 8.0,
            height: 2.0,
        })
        .background(bg)
        .corner_radius(999.0)
        .child(label(text).font_size(12.0).text_color(fg))
}

/// The goal dialog: a target badge, a text field and Cancel/Set goal.
#[must_use]
pub fn goal_dialog(state: &AppState) -> impl IntoElement {
    let open = state.goal_dialog_open.clone();
    let close = open.clone();
    let store = Rc::clone(&state.store);

    modal(open, move || {
        let close = close.clone();
        let store = Rc::clone(&store);
        let goal = store.borrow().goal();
        let set = goal.is_some();
        let (clear_store, clear_close) = (Rc::clone(&store), close.clone());
        let text = RwSignal::new(goal.unwrap_or_default());
        let commit = {
            let close = close.clone();
            let store = Rc::clone(&store);
            let text = text.clone();
            move || {
                let value = text.get().to_string();
                store.borrow_mut().set_goal(Some(&value));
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
        card(
            GOAL_W,
            GOAL_TITLE,
            dialog_badge("target", KAGE_ACCENT, KAGE_ACCENT_SOFT),
        )
        .font_size(13.0)
        .child(
            label("The agent keeps working until the goal is met, checking it after each turn.")
                .font_size(13.0)
                .text_color(KAGE_MUTED)
                .padding_edges(Edges {
                    top: 0.0,
                    right: 0.0,
                    bottom: 10.0,
                    left: 0.0,
                }),
        )
        .child(
            text_input(text.clone())
                .placeholder(GOAL_PLACEHOLDER)
                .on_key_first(on_key)
                .padding_xy(Size {
                    width: 6.0,
                    height: 5.0,
                }),
        )
        .child(
            row()
                .justify_content(Justify::End)
                .gap(Size {
                    width: 8.0,
                    height: 0.0,
                })
                .padding_edges(Edges {
                    top: FOOT_GAP,
                    right: 0.0,
                    bottom: 0.0,
                    left: 0.0,
                })
                .child(show(
                    move || set,
                    move || {
                        let store = Rc::clone(&clear_store);
                        let close = clear_close.clone();
                        foot_button("Clear goal".to_owned(), false, move || {
                            store.borrow_mut().set_goal(None);
                            close.set(false);
                        })
                    },
                ))
                .child(foot_button("Cancel".to_owned(), false, move || {
                    close.set(false)
                }))
                .child({
                    let commit = commit.clone();
                    foot_button("Set goal".to_owned(), true, commit)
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
        let asks_edits = data.permission_mode().as_deref() == Some(ASK_MODE.id());
        drop(data);

        let mut body = card(
            SWARM_W,
            SWARM_TITLE,
            dialog_badge("waypoints", KAGE_DONE, KAGE_DONE_SOFT),
        )
        .child(
            label(
                "The agent will split work into many parallel sub-agents, one per item, and merge their results.",
            )
            .font_size(13.0),
        );
        if asks_edits {
            body = body.child(
                label(format!(
                    "You are in {}. Every worker edit would stop for approval, so swarms work best with {}.",
                    ASK_MODE.label(),
                    DEFAULT_MODE.label()
                ))
                .font_size(13.0)
                .text_color(KAGE_MUTED)
                .padding_edges(Edges {
                    top: 10.0,
                    right: 0.0,
                    bottom: 0.0,
                    left: 0.0,
                }),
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
                .padding_edges(Edges {
                    top: FOOT_GAP,
                    right: 0.0,
                    bottom: 0.0,
                    left: 0.0,
                })
                .child(foot_button("Cancel".to_owned(), false, {
                    let close = close.clone();
                    move || close.set(false)
                }))
                .child(show(move || asks_edits, {
                    let close = close.clone();
                    let store = Rc::clone(&store);
                    move || {
                        let close = close.clone();
                        let store = Rc::clone(&store);
                        foot_button(
                            format!("Enable with {}", DEFAULT_MODE.label()),
                            false,
                            move || {
                                let mut data = store.borrow_mut();
                                data.set_permission(DEFAULT_MODE.id());
                                data.set_option("swarm", "on");
                                close.set(false);
                            },
                        )
                        .max_width(pct(100.0))
                    }
                }))
                .child({
                    let close = close.clone();
                    let store = Rc::clone(&store);
                    foot_button("Enable swarm".to_owned(), true, move || {
                        store.borrow_mut().set_option("swarm", "on");
                        close.set(false);
                    })
                    .autofocus()
                }),
        )
    })
}

/// The rewind confirmation: an undo badge, the quoted prompt, the count
/// chips, the files and what can go back. It is built again when the host
/// says which files it can put back.
#[must_use]
pub fn rewind_dialog(state: &AppState) -> impl IntoElement + use<> {
    let rev = state.rewind_rev.clone();
    let open = state.rewind_dialog_open.clone();
    let store = Rc::clone(&state.store);
    let index = state.rewind_index.clone();
    let toasts = state.toasts.clone();
    for_each(
        move || vec![rev.get()],
        |rev| *rev,
        move |_| {
            rewind_modal(
                open.clone(),
                Rc::clone(&store),
                index.clone(),
                toasts.clone(),
            )
        },
    )
}

fn rewind_modal(
    open: RwSignal<bool>,
    store: Rc<StoreCell>,
    index: RwSignal<usize>,
    toasts: Toasts,
) -> impl IntoElement {
    let close = open.clone();

    modal(open, move || {
        let close = close.clone();
        let store = Rc::clone(&store);
        let prompt = index.get();
        let data = store.borrow();
        let ask = data.rewind_ask().cloned();
        let session = data.active_session();
        let quote = session
            .and_then(|session| session.prompt_ref(prompt))
            .and_then(|item| item.text.clone())
            .map(|text| rewind_quote(&text))
            .unwrap_or_default();
        let (mut counts, mut files) = match session {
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
        for path in ask.iter().flat_map(|ask| &ask.files) {
            if !files
                .iter()
                .any(|file| Path::new(&file.path).ends_with(path))
            {
                files.push(ChangeEntry {
                    path: path.clone(),
                    ..ChangeEntry::default()
                });
            }
        }
        counts.files = files.len();
        let chips = rewind_chips(counts.turns, counts.entries, counts.tools, counts.agents);
        let mut chip_row = row().wrap(true).gap(Size {
            width: 6.0,
            height: 6.0,
        });
        for (index, chip) in chips.iter().enumerate() {
            // The agent chip follows the turn, entry and tool chips when
            // the preview found one, and paints in the done tone.
            let (fg, bg) = if index == 3 && chips.len() > 4 {
                (KAGE_DONE, KAGE_DONE_SOFT)
            } else {
                (KAGE_MUTED, KAGE_FILL)
            };
            chip_row = chip_row.child(count_chip(chip.clone(), fg, bg));
        }
        chip_row = chip_row.child(count_chip(
            rewind_file_chip(counts.files),
            if counts.files == 0 {
                KAGE_MUTED
            } else {
                KAGE_WARN
            },
            if counts.files == 0 {
                KAGE_FILL
            } else {
                KAGE_WARN_SOFT
            },
        ));

        let quote = panel()
            .row()
            .width(pct(100.0))
            .background(KAGE_SURFACE)
            .corner_radii(Corners {
                top_left: 0.0,
                top_right: 8.0,
                bottom_right: 8.0,
                bottom_left: 0.0,
            })
            .child(panel().width(px(3.0)).background(KAGE_ACCENT))
            .child(
                column()
                    .width(pct(100.0))
                    .padding_edges(Edges {
                        left: 12.0,
                        right: 12.0,
                        top: 10.0,
                        bottom: 0.0,
                    })
                    .child(
                        scroll(label(quote).font_size(13.0).text_color(KAGE_INK_STRONG))
                            .max_height(px(86.0)),
                    ),
            );

        let has_files = !files.is_empty();
        let mut box_col = column().gap(Size {
            width: 0.0,
            height: 4.0,
        });
        let (note, choices) = rewind_choices(ask.as_ref());
        let files_only = choices
            .iter()
            .all(|(_, what, _)| *what == RewindWhat::Files);
        box_col = box_col.child(label(note).font_size(12.0).text_color(KAGE_MUTED));
        for file in files {
            box_col = box_col.child(
                row()
                    .gap(Size {
                        width: 8.0,
                        height: 0.0,
                    })
                    .align_items(Align::Center)
                    .child(dialog_icon(
                        if file.created { "file-plus" } else { "file" },
                        KAGE_FAINT,
                    ))
                    .child(
                        label(file.path.clone())
                            .font_size(12.0)
                            .font_family(FontFamily::Monospace)
                            .grow(1.0)
                            .min_width(px(0.0)),
                    )
                    .children(
                        [
                            (format!("-{}", file.del), ColorToken::ERROR),
                            (format!("+{}", file.add), ColorToken::SUCCESS),
                        ]
                        .into_iter()
                        .filter(|_| file.del + file.add > 0)
                        .map(|(text, color)| label(text).font_size(11.0).text_color(color)),
                    ),
            );
        }
        let preview = column()
            .gap(Size {
                width: 0.0,
                height: 12.0,
            })
            .child(quote)
            .child(chip_row)
            .children(has_files.then(|| {
                panel()
                    .padding(px(12.0))
                    .border(1.0)
                    .border_color(KAGE_SUBTLE)
                    .corner_radius(12.0)
                    .child(box_col)
            }))
            .children(
                (!files_only).then(|| label(REWIND_NOTE).font_size(13.0).text_color(KAGE_MUTED)),
            );
        let press = {
            let close = close.clone();
            let store = Rc::clone(&store);
            let toasts = toasts.clone();
            move |what: RewindWhat, changed: ChangedFiles| {
                let running = {
                    let data = store.borrow();
                    data.active_session()
                        .is_some_and(|session| session.in_flight())
                };
                if running {
                    toasts.show_toast(
                        smudge::widgets::Toast::new("Interrupt the running turn before rewinding")
                            .kind(smudge::widgets::ToastKind::Warning),
                    );
                    return;
                }
                if store.borrow_mut().rewind(prompt, what, changed) {
                    close.set(false);
                }
            }
        };
        let last = choices.len().saturating_sub(1);
        let buttons = choices.into_iter().enumerate().map(|(at, choice)| {
            let press = press.clone();
            let (text, what, changed) = choice;
            foot_button(text.to_owned(), at == last, move || press(what, changed)).into_any()
        });
        card(
            REWIND_W,
            REWIND_TITLE,
            dialog_badge("undo-2", KAGE_ACCENT, KAGE_ACCENT_SOFT),
        )
        .max_height(pct(92.0))
        .child(scroll(preview).min_height(px(0.0)))
        .child(
            row()
                .wrap(true)
                .shrink(0.0)
                .justify_content(Justify::End)
                .gap(Size {
                    width: 8.0,
                    height: 0.0,
                })
                .padding_edges(Edges {
                    top: FOOT_GAP,
                    right: 0.0,
                    bottom: 0.0,
                    left: 0.0,
                })
                .child(foot_button("Cancel".to_owned(), false, {
                    let close = close.clone();
                    move || close.set(false)
                }))
                .children(buttons),
        )
    })
}

/// The note over a rewind's file list and the buttons under it, the
/// suggested one last. Without files the host can put back there is one
/// button, and files that changed since bring their own two.
fn rewind_choices(
    ask: Option<&RewindAsk>,
) -> (String, Vec<(&'static str, RewindWhat, ChangedFiles)>) {
    use {ChangedFiles as Changed, RewindWhat as What};
    match ask {
        Some(ask) if !ask.changed.is_empty() => (
            format!("Changed since that message: {}", ask.changed.join(", ")),
            vec![
                ("Overwrite These Changes", ask.what, Changed::Overwrite),
                ("Keep These Changes", ask.what, Changed::Keep),
            ],
        ),
        Some(ask) if !ask.files.is_empty() => (
            FILES_BACK.to_owned(),
            vec![
                ("Files Only", What::Files, Changed::Ask),
                ("Conversation Only", What::Conversation, Changed::Ask),
                ("Conversation and Files", What::Both, Changed::Ask),
            ],
        ),
        _ => (
            FILES_NOTE.to_owned(),
            vec![("Rewind", What::Conversation, Changed::Ask)],
        ),
    }
}

/// The width of a package dialog's card.
const PACKAGE_W: f32 = 480.0;
/// The height of the text field in a package's editor dialog.
const PACKAGE_EDITOR_H: f32 = 260.0;

/// The dialog of a package command, one at a time. Closing it without an
/// answer dismisses it.
fn package_dialog(state: &AppState) -> impl IntoElement + use<> {
    let shown = state.package_dialog.clone();
    let store = Rc::clone(&state.store);
    for_each(
        move || shown.get().into_iter().collect::<Vec<_>>(),
        |dialog: &PackageDialog| dialog.id.clone(),
        move |dialog| {
            let answer = {
                let store = Rc::clone(&store);
                let id = dialog.id.clone();
                move |answer: serde_json::Value| {
                    store.borrow_mut().answer_dialog(id.clone(), answer);
                }
            };
            let open = RwSignal::new(true);
            let closed = open.clone();
            let dismiss = answer.clone();
            RenderEffect::new(move || {
                if !closed.get() {
                    dismiss(serde_json::Value::Null);
                }
            });
            modal(open, move || package_card(&dialog, answer.clone()))
        },
    )
}

/// The card `dialog` shows, which hands what the user chose to `answer`.
fn package_card(
    dialog: &PackageDialog,
    answer: impl Fn(serde_json::Value) + Clone + 'static,
) -> Element<Panel> {
    let title = dialog.title.as_str();
    let badge = |icon| dialog_badge(icon, KAGE_ACCENT, KAGE_ACCENT_SOFT);
    let buttons = |cancel: Element<Panel>, accept: Element<Panel>| {
        row()
            .shrink(0.0)
            .justify_content(Justify::End)
            .gap(Size {
                width: 8.0,
                height: 0.0,
            })
            .padding_edges(Edges {
                top: FOOT_GAP,
                right: 0.0,
                bottom: 0.0,
                left: 0.0,
            })
            .child(cancel)
            .child(accept)
    };
    let dismiss = {
        let answer = answer.clone();
        move || answer(serde_json::Value::Null)
    };
    match &dialog.body {
        DialogBody::Select(choices) => choice_picker(title, choices.clone(), answer),
        DialogBody::Confirm { message } => {
            let refuse = answer.clone();
            card(PACKAGE_W, title, badge("info"))
                .font_size(13.0)
                .max_height(pct(92.0))
                .child(
                    scroll(
                        label(message.clone())
                            .font_size(13.0)
                            .text_color(KAGE_MUTED),
                    )
                    .min_height(px(0.0)),
                )
                .child(buttons(
                    foot_button("No".to_owned(), false, move || refuse(false.into())),
                    foot_button("Yes".to_owned(), true, move || answer(true.into())),
                ))
        }
        DialogBody::Input { placeholder } => {
            let text = RwSignal::new(String::new());
            let accept = {
                let text = text.clone();
                move || answer(text.get().into())
            };
            let enter = accept.clone();
            card(PACKAGE_W, title, badge("pen-line"))
                .font_size(13.0)
                .child(
                    text_input(text)
                        .placeholder(placeholder.clone())
                        .padding_xy(Size {
                            width: 6.0,
                            height: 5.0,
                        })
                        .on_key_first(move |event| {
                            if event.pressed && !event.repeat && event.key == Key::Enter {
                                enter();
                                return Handled::Yes;
                            }
                            Handled::No
                        }),
                )
                .child(buttons(
                    foot_button("Cancel".to_owned(), false, dismiss),
                    foot_button("OK".to_owned(), true, accept),
                ))
        }
        DialogBody::Editor { text } => {
            let text = RwSignal::new(text.clone());
            let accept = {
                let text = text.clone();
                move || answer(text.get().into())
            };
            let enter = accept.clone();
            card(PACKAGE_W, title, badge("pen-line"))
                .font_size(13.0)
                .child(
                    text_area(text)
                        .height(px(PACKAGE_EDITOR_H))
                        .padding_xy(Size {
                            width: 6.0,
                            height: 5.0,
                        })
                        .on_key_first(move |event| {
                            let modifiers = event.modifiers;
                            if event.pressed
                                && !event.repeat
                                && event.key == Key::Enter
                                && (modifiers.control || modifiers.meta)
                            {
                                enter();
                                return Handled::Yes;
                            }
                            Handled::No
                        }),
                )
                .child(buttons(
                    foot_button("Cancel".to_owned(), false, dismiss),
                    foot_button("Save".to_owned(), true, accept),
                ))
        }
    }
}

/// The question what becomes of the preferences this client had before the
/// host kept them. Closing it asks again on the next start.
fn share_dialog(state: &AppState) -> impl IntoElement + use<> {
    let shown = state.share_offer.clone();
    let store = Rc::clone(&state.store);
    for_each(
        move || {
            let offer = shown.get();
            if offer.is_empty() {
                Vec::new()
            } else {
                vec![offer]
            }
        },
        String::clone,
        move |offer| {
            let answer = {
                let store = Rc::clone(&store);
                move |share: Option<bool>| store.borrow_mut().answer_share(share)
            };
            let open = RwSignal::new(true);
            let closed = open.clone();
            let later = answer.clone();
            RenderEffect::new(move || {
                if !closed.get() {
                    later(None);
                }
            });
            modal(open, move || {
                let (drop, share) = (answer.clone(), answer.clone());
                card(
                    PACKAGE_W,
                    "Share these preferences?",
                    dialog_badge("info", KAGE_ACCENT, KAGE_ACCENT_SOFT),
                )
                .child(
                    label(format!(
                        "kage now keeps preferences in one place, so all your desktop and browser windows show the same. Only this one has {offer}. Share adds them for all windows. Discard removes them here."
                    ))
                    .font_size(13.0)
                    .text_color(KAGE_MUTED),
                )
                .child(
                    row()
                        .justify_content(Justify::End)
                        .gap(Size {
                            width: 8.0,
                            height: 0.0,
                        })
                        .padding_edges(Edges {
                            top: FOOT_GAP,
                            right: 0.0,
                            bottom: 0.0,
                            left: 0.0,
                        })
                        .child(foot_button("Discard".to_owned(), false, move || {
                            drop(Some(false));
                        }))
                        .child(foot_button("Share".to_owned(), true, move || {
                            share(Some(true));
                        })),
                )
            })
        },
    )
}

/// Every dialog, mounted as one layer over the shell.
#[must_use]
pub fn dialogs(state: &AppState) -> impl IntoElement {
    column()
        .child(goal_dialog(state))
        .child(swarm_dialog(state))
        .child(rewind_dialog(state))
        .child(package_dialog(state))
        .child(share_dialog(state))
}
