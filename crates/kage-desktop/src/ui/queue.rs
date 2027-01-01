//! The prompts that wait for the run in flight, listed over the composer
//! with what can be done about each one: those its next step reads, then
//! those sent when it ends.

use std::rc::Rc;

use kage_client::Draft;
use smudge::core::element::FocusTarget;
use smudge::core::semantics::Role;
use smudge::prelude::*;

use super::StoreCell;
use super::kage_palette::{KAGE_FAINT, KAGE_HOVER, KAGE_INK, KAGE_LINE, KAGE_MUTED, KAGE_WELL};
use super::reading::Reading;

/// The height of one waiting prompt.
const ROW_H: f32 = 30.0;
/// How many waiting prompts show before the list scrolls.
const ROWS_SHOWN: f32 = 4.5;

/// One waiting prompt as its row shows it.
#[derive(Clone, PartialEq, Eq, Hash)]
struct Waiting {
    text: String,
    place: Place,
}

/// Where a waiting prompt is held.
#[derive(Clone, PartialEq, Eq, Hash)]
enum Place {
    /// With the host, for the next step of the run.
    Steer {
        /// Whether it is the newest one, which the host gives back first.
        newest: bool,
    },
    /// With this client, until the run ends.
    Queue {
        index: usize,
        /// Whether the run in flight can take the prompt right away.
        steers: bool,
    },
}

fn waiting(store: &StoreCell) -> Vec<Waiting> {
    let data = store.borrow();
    let Some(session) = data.active_session() else {
        return Vec::new();
    };
    let steers =
        session.running && data.state().steer_available() && data.active_external_agent().is_none();
    let newest = session.steers.len().saturating_sub(1);
    let steered = session.steers.iter().enumerate().map(|(index, steer)| {
        let newest = index == newest;
        (&steer.prompt, Place::Steer { newest })
    });
    let queued = session.queue.iter().enumerate();
    let queued = queued.map(|(index, queued)| (&queued.prompt, Place::Queue { index, steers }));
    steered
        .chain(queued)
        .map(|(prompt, place)| {
            let text = Draft::from_blocks(prompt).text;
            Waiting {
                text: text.split_whitespace().collect::<Vec<_>>().join(" "),
                place,
            }
        })
        .collect()
}

/// The list of waiting prompts, or nothing while none wait. `tick` moves
/// whenever the store does, `composer` takes the keyboard when a prompt
/// goes back to it, and `reading` shows one that is sent right away.
pub(super) fn queue_view(
    store: &Rc<StoreCell>,
    tick: RwSignal<u64>,
    composer: &FocusTarget,
    reading: &Reading,
) -> impl IntoElement + use<> {
    let (composer, reading) = (composer.clone(), reading.clone());
    let (any_store, any_tick) = (Rc::clone(store), tick.clone());
    let store = Rc::clone(store);
    show(
        move || {
            any_tick.get();
            any_store
                .borrow()
                .active_session()
                .is_some_and(|session| !session.queue.is_empty() || !session.steers.is_empty())
        },
        move || {
            let (list_store, row_store) = (Rc::clone(&store), Rc::clone(&store));
            let (tick, composer) = (tick.clone(), composer.clone());
            let reading = reading.clone();
            let rows = for_each(
                move || {
                    tick.get();
                    waiting(&list_store)
                },
                Waiting::clone,
                move |prompt| waiting_row(&row_store, &composer, &reading, &prompt),
            )
            .column()
            .width(pct(100.0));
            column()
                .width(pct(100.0))
                .padding_edges(smudge::core::style::Edges {
                    top: 0.0,
                    right: 0.0,
                    bottom: 6.0,
                    left: 0.0,
                })
                .child(
                    column()
                        .width(pct(100.0))
                        .background(KAGE_WELL)
                        .border(1.0)
                        .border_color(KAGE_LINE)
                        .corner_radius(10.0)
                        .padding_xy(Size {
                            width: 0.0,
                            height: 4.0,
                        })
                        .child(
                            label("Waiting")
                                .font_size(11.0)
                                .text_color(KAGE_FAINT)
                                .padding_xy(Size {
                                    width: 12.0,
                                    height: 4.0,
                                }),
                        )
                        .child(
                            scroll(rows)
                                .width(pct(100.0))
                                .max_height(px(ROW_H * ROWS_SHOWN)),
                        ),
                )
        },
    )
    .width(pct(100.0))
}

fn waiting_row(
    store: &Rc<StoreCell>,
    composer: &FocusTarget,
    reading: &Reading,
    prompt: &Waiting,
) -> Element<Panel> {
    let when = match prompt.place {
        Place::Steer { .. } => "Read at the next step",
        Place::Queue { .. } => "Sent when this run ends",
    };
    let mut line = row()
        .width(pct(100.0))
        .height(px(ROW_H))
        .padding_xy(Size {
            width: 12.0,
            height: 0.0,
        })
        .gap(Size {
            width: 4.0,
            height: 0.0,
        })
        .align_items(Align::Center)
        .child(
            label(prompt.text.clone())
                .font_size(13.0)
                .text_color(KAGE_INK)
                .max_lines(Some(1))
                .min_width(px(0.0))
                .grow(1.0)
                .shrink(1.0),
        )
        .child(
            label(when)
                .font_size(11.0)
                .text_color(KAGE_FAINT)
                .max_lines(Some(1))
                .shrink(0.0),
        );
    let composer = composer.clone();
    match prompt.place {
        Place::Steer { newest: false } => line,
        Place::Steer { newest: true } => line.child(action("Edit", store, move |store| {
            store.edit_steer();
            composer.request_focus(None);
        })),
        Place::Queue { index, steers } => {
            if steers {
                let reading = reading.clone();
                line = line.child(action("Send now", store, move |store| {
                    if store.steer_queued(index).is_ok() {
                        reading.show_end();
                    }
                }));
            }
            line.child(action("Edit", store, move |store| {
                store.edit_queued(index);
                composer.request_focus(None);
            }))
            .child(action("Remove", store, move |store| {
                store.withdraw_queued(index);
            }))
        }
    }
}

fn action(
    name: &'static str,
    store: &Rc<StoreCell>,
    act: impl Fn(&mut crate::store::Store) + 'static,
) -> Element<Panel> {
    let store = Rc::clone(store);
    panel()
        .shrink(0.0)
        .padding_xy(Size {
            width: 6.0,
            height: 2.0,
        })
        .corner_radius(6.0)
        .hover(|patch| patch.background(KAGE_HOVER))
        .role(Role::Button)
        .accessible_label(name)
        .activate_on_keys()
        .cursor(smudge::core::window::Cursor::Pointer)
        .on_press(move || act(&mut store.borrow_mut()))
        .child(label(name).font_size(12.0).text_color(KAGE_MUTED))
}
