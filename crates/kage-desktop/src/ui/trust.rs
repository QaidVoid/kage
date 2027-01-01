//! The question whether to trust the project in view: a line over the
//! prompt while the project has settings or files that kage ignores, and
//! the review of them.

use std::cell::RefCell;
use std::rc::Rc;

use kage_client::wire::ProjectChange;
use smudge::core::style::Edges;
use smudge::prelude::*;

use super::bridge::AppState;
use super::composer::above_card;
use super::dialogs::{FOOT_GAP, card, dialog_badge, foot_button};
use super::draft::{action, held_line};
use super::edit_diff::{Changes, change_view, patch};
use super::kage_palette::{KAGE_MUTED, KAGE_SUBTLE, KAGE_WARN, KAGE_WARN_SOFT};
use crate::project_trust::TrustAsk;

/// The review's card width.
const TRUST_W: f32 = 620.0;
/// The review's title.
const TRUST_TITLE: &str = "Trust This Project?";
/// What trusting a project means.
const TRUST_NOTE: &str = "These come with the files of the project. They can start programs, change what kage may do without asking and tell it how to work. kage ignores them until you trust the project.";
/// What the review says when the project changed under it.
const MOVED_NOTE: &str =
    "The project changed while you were reading. This is what it asks for now.";

/// The line over the prompt that says what waits for trust.
pub(super) fn trust_line(state: &AppState) -> AnyElement {
    let ask = state.trust_ask.clone();
    let (store, open) = (Rc::clone(&state.store), state.trust_open.clone());
    let asked = ask.clone();
    let changed = move || {
        let waits = |ask: &TrustAsk| !ask.asks.changes.is_empty();
        ask.with(|ask| ask.as_ref().map(waits))
            .into_iter()
            .collect::<Vec<_>>()
    };
    for_each(
        changed,
        |changed| *changed,
        move |changed| {
            let says = if changed {
                "The settings of this project changed, so kage ignores them until you trust it again"
            } else {
                "This project has settings that kage ignores until you trust it"
            };
            let (open, store, asked) = (open.clone(), Rc::clone(&store), asked.clone());
            above_card(held_line(
                says,
                row()
                    .shrink(0.0)
                    .child(action("Review", move || open.set(true)))
                    .child(action("Not Now", move || {
                        if let Some(ask) = asked.read(Clone::clone) {
                            store.borrow_mut().put_off_trust(&ask);
                        }
                    })),
            ))
        },
    )
    .into_any()
}

/// The review of what the project asks for. What the user decides is about
/// what they see, even when the project changed since, and the review says
/// so once it shows something else than when it opened.
pub(super) fn trust_dialog(state: &AppState) -> impl IntoElement + use<> {
    let (ask, open) = (state.trust_ask.clone(), state.trust_open.clone());
    let store = Rc::clone(&state.store);
    let first = RefCell::new(None::<String>);
    for_each(
        move || {
            let Some(ask) = ask.get().filter(|_| open.get()) else {
                first.take();
                return Vec::new();
            };
            let digest = &ask.asks.digest;
            let moved = first.borrow_mut().get_or_insert_with(|| digest.clone()) != digest;
            vec![(ask, moved)]
        },
        |(ask, moved): &(TrustAsk, bool)| (ask.asks.digest.clone(), *moved),
        {
            let open = state.trust_open.clone();
            move |(ask, moved): (TrustAsk, bool)| {
                let store = Rc::clone(&store);
                let close = open.clone();
                modal(open.clone(), move || {
                    let (approve, later) = (Rc::clone(&store), Rc::clone(&store));
                    let (close, read, put_off) = (close.clone(), ask.clone(), ask.clone());
                    review(&ask, moved).child(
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
                            .child(foot_button("Not Now".to_owned(), false, move || {
                                later.borrow_mut().put_off_trust(&put_off);
                                close.set(false);
                            }))
                            .child(foot_button("Trust Project".to_owned(), true, move || {
                                approve.borrow_mut().approve_trust(&read);
                            })),
                    )
                })
            }
        },
    )
}

/// The card with everything `ask` holds: what changed since the user
/// trusted the project, else all of it. `moved` says that it is not what
/// the review opened with.
fn review(ask: &TrustAsk, moved: bool) -> Element<Panel> {
    let asks = &ask.asks;
    let gap = |height| Size { width: 0.0, height };
    let note = |text: &str| {
        label(text.to_owned())
            .font_size(13.0)
            .text_color(KAGE_MUTED)
    };
    let changes = (!asks.changes.is_empty()).then(|| {
        column()
            .width(pct(100.0))
            .gap(gap(8.0))
            .child(note("Changed since you trusted it:"))
            .children(asks.changes.iter().map(change))
    });
    let items = column()
        .width(pct(100.0))
        .gap(gap(4.0))
        .children(changes.is_some().then(|| note("All it asks for:")))
        .children(asks.items.iter().map(|item| line(item)));
    let list = column()
        .width(pct(100.0))
        .gap(gap(12.0))
        .children(moved.then(|| label(MOVED_NOTE).font_size(13.0).text_color(KAGE_WARN)))
        .child(line(&ask.cwd))
        .child(note(TRUST_NOTE))
        .child(
            column()
                .width(pct(100.0))
                .gap(gap(12.0))
                .padding(px(12.0))
                .border(1.0)
                .border_color(KAGE_SUBTLE)
                .corner_radius(12.0)
                .children(changes)
                .child(items),
        );
    card(
        TRUST_W,
        TRUST_TITLE,
        dialog_badge("shield-alert", KAGE_WARN, KAGE_WARN_SOFT),
    )
    .max_height(pct(92.0))
    .child(scroll(list).min_height(px(0.0)))
}

/// One setting or path, in the letters of code.
fn line(text: &str) -> Element<Label> {
    label(text.to_owned())
        .font_size(12.0)
        .font_family(FontFamily::Monospace)
}

/// One change with the diff of its file, when there is one.
fn change(change: &ProjectChange) -> Element<Panel> {
    let diff = change.diff.as_deref().map(|text| match patch(text) {
        Some(diff) => change_view(
            Changes::of_file(diff, ""),
            || 220.0,
            "",
            &RwSignal::new((String::new(), 0)),
        ),
        None => line(text).into_any(),
    });
    column()
        .width(pct(100.0))
        .gap(Size {
            width: 0.0,
            height: 4.0,
        })
        .child(line(&change.line))
        .children(diff)
}
