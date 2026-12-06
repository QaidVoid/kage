//! Drive the branded progress indicator on Smudge's virtual clock.

use std::rc::Rc;
use std::thread;
use std::time::Duration;

use kage_client::Frame;
use kage_desktop::smudge_app::brand::working_mark;
use kage_desktop::smudge_app::bridge::AppState;
use kage_desktop::smudge_app::overlays::{Splash, splash_overlay};
use kage_desktop::smudge_app::theme::theme_for;
use kage_desktop::smudge_app::transcript::transcript;
use kage_desktop::store::Store;
use kage_desktop::transport::{Event, State};
use serde_json::json;
use smudge::core::app::{App, AppConfig, RepaintMode};
use smudge::core::image::Image;
use smudge::core::paint::{DisplayItem, DisplayList, PaintOp};
use smudge::core::timer::VirtualClock;
use smudge::prelude::*;
use web_time::Instant;

fn mount<E: IntoElement>(build: impl FnOnce() -> E) -> (App, VirtualClock) {
    TextSystem::bundled_only().install();
    let clock = VirtualClock::new(Instant::now());
    let mut app = App::with_clock(
        AppConfig {
            viewport: Size::new(640.0, 360.0),
            scale: 1.0,
            clear_color: Color::WHITE,
            repaint: RepaintMode::Damage,
        },
        clock.clone().into(),
        build,
    );
    app.set_theme(theme_for(true));
    (app, clock)
}

fn cat(list: &DisplayList) -> Option<Image> {
    list.items().iter().find_map(|item| match item {
        DisplayItem::Op(PaintOp::Image { image, .. }) if image.natural_size() == (88, 84) => {
            Some(image.clone())
        }
        _ => None,
    })
}

fn loaded_cat(app: &mut App) -> Image {
    let timeout = Instant::now() + Duration::from_secs(3);
    loop {
        if let Some(image) = cat(app.frame().list) {
            return image;
        }
        assert!(Instant::now() < timeout, "the worker decoded the cat");
        thread::sleep(Duration::from_millis(1));
    }
}

fn next_tick(app: &mut App, clock: &VirtualClock) -> Image {
    let at = app
        .next_deadline()
        .expect("the mounted cat schedules a tick");
    clock.advance(at.duration_since(clock.now()));
    cat(app.frame().list).expect("the cat stays mounted on its tick")
}

fn has_label(app: &App, label: &str) -> bool {
    app.semantics_nodes()
        .iter()
        .any(|node| node.label.as_deref() == Some(label) || node.value.as_deref() == Some(label))
}

#[test]
fn the_lantern_revolves_then_holds_still_under_reduced_motion() {
    let (mut app, clock) = mount(|| working_mark(44.0));
    let start = loaded_cat(&mut app);
    for _ in 0..32 {
        next_tick(&mut app, &clock);
    }
    let opposite = next_tick(&mut app, &clock);
    let probe = |image: &Image, x: usize, y: usize| image.pixels().as_chunks::<4>().0[y * 88 + x];
    assert_ne!(start.pixels(), opposite.pixels());
    assert_eq!(probe(&start, 44, 57), probe(&opposite, 44, 57));
    assert!(probe(&start, 44, 20)[3] > probe(&opposite, 44, 20)[3]);
    assert!(probe(&start, 44, 80)[3] < probe(&opposite, 44, 80)[3]);

    app.set_reduced_motion(true);
    assert_eq!(
        cat(app.frame().list).expect("the still remains").pixels(),
        start.pixels()
    );
    assert_eq!(app.next_deadline(), None);
    clock.advance(Duration::from_secs(5));
    assert!(app.frame().damage.is_empty());

    app.set_reduced_motion(false);
    let resumed = cat(app.frame().list).expect("the cat resumes");
    assert_ne!(next_tick(&mut app, &clock).pixels(), resumed.pixels());
}

#[test]
fn the_splash_cat_moves_while_connecting_and_stops_when_discarded() {
    let state = AppState::new(Store::empty());
    let (mut app, clock) = mount(|| splash_overlay(&state));
    let start = loaded_cat(&mut app);
    assert!(has_label(&app, "Connecting\u{2026}"));
    assert_ne!(next_tick(&mut app, &clock).pixels(), start.pixels());

    state.apply_event(&Event::State(State::Refused("bad token".to_owned())));
    assert!(cat(app.frame().list).is_none());
    assert_eq!(state.splash.get(), Splash::Gone);
    assert!(!has_label(&app, "Connecting\u{2026}"));
    assert_eq!(app.next_deadline(), None);
    clock.advance(Duration::from_secs(5));
    assert!(app.frame().damage.is_empty());
}

#[test]
fn only_a_live_tail_thought_animates_and_new_chunks_keep_its_orbit() {
    let mut store = Store::empty();
    store.new_session();
    let id = store
        .take_outgoing()
        .into_iter()
        .find_map(|frame| match frame {
            Frame::Request { id, method, .. } if method == "session/new" => Some(id),
            _ => None,
        })
        .expect("a new session request");
    store.absorb(Frame::Success {
        id,
        result: json!({"sessionId": "test"}),
    });
    let state = Rc::new(AppState::new(store));
    let update = |kind, text| {
        state.apply_event(&Event::Frame(Frame::Notification {
            method: "session/update".to_owned(),
            params: json!({"sessionId": "test", "update": {"sessionUpdate": kind,
                "content": {"type": "text", "text": text}}}),
        }));
    };

    update("agent_thought_chunk", "History without a server duration");
    let build = Rc::clone(&state);
    let (mut app, clock) = mount(move || transcript(&build).into_any());
    assert!(cat(app.frame().list).is_none());
    assert!(has_label(&app, "Thought for 1s"));
    assert_eq!(app.next_deadline(), None);

    assert!(state.store.borrow_mut().prompt("Continue"));
    update("agent_thought_chunk", "A new live thought");
    let start = loaded_cat(&mut app);
    assert!(has_label(&app, "Thinking"));
    let moved = next_tick(&mut app, &clock);
    assert_ne!(moved.pixels(), start.pixels());

    update("agent_thought_chunk", " adds text");
    assert_eq!(
        cat(app.frame().list).expect("the same live cat").pixels(),
        moved.pixels()
    );

    update("agent_message_chunk", "The answer");
    assert!(cat(app.frame().list).is_none());
    assert!(has_label(&app, "The answer"));
    assert!(!has_label(&app, "Thinking"));
    assert_eq!(app.next_deadline(), None);
}
