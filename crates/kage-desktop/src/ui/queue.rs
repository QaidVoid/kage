//! The prompts waiting for the run in flight to end, listed over the
//! composer with what can be done about each one.

use std::rc::Rc;

use kage_client::Draft;
use smudge::core::element::FocusTarget;
use smudge::core::semantics::Role;
use smudge::prelude::*;

use super::StoreCell;
use super::kage_palette::{KAGE_FAINT, KAGE_HOVER, KAGE_INK, KAGE_LINE, KAGE_MUTED, KAGE_WELL};

/// The height of one waiting prompt.
const ROW_H: f32 = 30.0;
/// How many waiting prompts show before the list scrolls.
const ROWS_SHOWN: f32 = 4.5;

/// One waiting prompt as its row shows it.
#[derive(Clone, PartialEq, Eq, Hash)]
struct Waiting {
    index: usize,
    text: String,
    /// Whether the run in flight can take the prompt right away.
    steers: bool,
}

fn waiting(store: &StoreCell) -> Vec<Waiting> {
    let data = store.borrow();
    let Some(session) = data.active_session() else {
        return Vec::new();
    };
    let steers =
        session.running && data.state().steer_available() && data.active_external_agent().is_none();
    session
        .queue
        .iter()
        .enumerate()
        .map(|(index, queued)| {
            let text = Draft::from_blocks(&queued.prompt).text;
            Waiting {
                index,
                text: text.split_whitespace().collect::<Vec<_>>().join(" "),
                steers,
            }
        })
        .collect()
}

/// The list of waiting prompts, or nothing while none wait. `tick` moves
/// whenever the store does, and `composer`
/// takes the keyboard when a prompt goes back to it.
pub(super) fn queue_view(
    store: &Rc<StoreCell>,
    tick: RwSignal<u64>,
    composer: &FocusTarget,
) -> impl IntoElement + use<> {
    let composer = composer.clone();
    let (any_store, any_tick) = (Rc::clone(store), tick.clone());
    let store = Rc::clone(store);
    show(
        move || {
            any_tick.get();
            any_store
                .borrow()
                .active_session()
                .is_some_and(|session| !session.queue.is_empty())
        },
        move || {
            let (list_store, row_store) = (Rc::clone(&store), Rc::clone(&store));
            let (tick, composer) = (tick.clone(), composer.clone());
            let rows = for_each(
                move || {
                    tick.get();
                    waiting(&list_store)
                },
                Waiting::clone,
                move |prompt| waiting_row(&row_store, &composer, &prompt),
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
                            label("Queued, sent when the run ends")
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

fn waiting_row(store: &Rc<StoreCell>, composer: &FocusTarget, prompt: &Waiting) -> Element<Panel> {
    let index = prompt.index;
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
        );
    if prompt.steers {
        line = line.child(action("Send now", store, move |store| {
            let _ = store.steer_queued(index);
        }));
    }
    line.child(action("Edit", store, {
        let composer = composer.clone();
        move |store| {
            store.edit_queued(index);
            composer.request_focus(None);
        }
    }))
    .child(action("Remove", store, move |store| {
        store.withdraw_queued(index);
    }))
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
