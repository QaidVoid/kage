//! Headless layout and paint checks for the desktop session sidebar.

use std::rc::Rc;
use std::thread;
use std::time::{Duration, Instant};

use kage_client::{Frame, RequestId};
use kage_desktop::store::Store;
use kage_desktop::transport::State;
use kage_desktop::ui::bridge::AppState;
use kage_desktop::ui::overlays::Splash;
use kage_desktop::ui::{root_view, theme::theme_for};
use serde_json::json;
use smudge::core::app::{App, AppConfig, RepaintMode};
use smudge::core::input::{InputEvent, PointerButton};
use smudge::core::paint::{DisplayItem, PaintOp};
use smudge::core::semantics::Role;
use smudge::core::window::WindowState;
use smudge::prelude::*;

fn shell(sessions: usize, height: f32, dark: bool) -> (App, Rc<AppState>) {
    TextSystem::bundled_only().install();
    let mut store = Store::new("/workspace/list-project", false);
    store.set_connect(State::Connected);
    store.handshake(false);
    store.take_outgoing();
    store.absorb(Frame::Success {
        id: RequestId::Number(1),
        result: json!({"protocolVersion": 1, "agentCapabilities": {"steer": true, "sessionCapabilities": {"close": {}}, "listSessions": true}, "agentInfo": {"name": "kage", "version": "0.1.0"}}),
    });
    let id = store
        .take_outgoing()
        .into_iter()
        .find_map(|frame| match frame {
            Frame::Request { id, method, .. } if method == "session/list" => Some(id),
            _ => None,
        })
        .expect("the session directory is requested on connection");
    let listed: Vec<_> = (0..sessions)
        .map(|index| {
            json!({"sessionId": format!("s{index}"), "title": format!("Session {index}"), "cwd": "/workspace/list-project"})
        })
        .collect();
    store.absorb(Frame::Success {
        id,
        result: json!({"sessions": listed}),
    });
    let state = Rc::new(AppState::new(store));
    state.splash.set(Splash::Gone);
    let mounted = Rc::clone(&state);
    let size = Size::new(1200.0, height);
    let mut app = App::new(
        AppConfig {
            viewport: size,
            scale: 1.0,
            clear_color: Color::WHITE.into(),
            repaint: RepaintMode::Damage,
        },
        move || root_view(&mounted),
    );
    app.set_window_state(WindowState::default().with_size(size));
    theme_for(dark).install(&mut app);
    app.frame();
    app.frame();
    (app, state)
}

fn button_bounds(app: &App, name: &str) -> Rect {
    app.semantics_nodes()
        .into_iter()
        .find(|node| node.role == Role::Button && node.label.as_deref() == Some(name))
        .unwrap_or_else(|| panic!("missing button: {name}"))
        .bounds
}

#[test]
fn the_connection_footer_stays_at_the_bottom_while_sessions_scroll() {
    let height = 760.0;
    let (mut app, state) = shell(60, height, true);
    let before = button_bounds(&app, "Settings");
    let row_before = button_bounds(&app, "Session 10");
    app.handle_event(InputEvent::PointerMoved {
        pointer: smudge::core::input::Pointer::MOUSE,
        position: Point { x: 110.0, y: 320.0 },
    });
    app.handle_event(InputEvent::Wheel {
        delta: Point { x: 0.0, y: 288.0 },
    });
    app.frame();
    let after = button_bounds(&app, "Settings");
    let row_after = button_bounds(&app, "Session 10");
    assert!(
        before.y0 >= height - 52.0 && before.y1 <= height,
        "{before:?}"
    );
    assert_eq!(before, after);
    assert!(
        (row_before.y0 - row_after.y0 - 288.0).abs() < 1.0,
        "the wheel moves the row from {row_before:?} to {row_after:?}"
    );
    assert!(row_after.width() > 240.0, "{row_after:?}");
    click(&mut app, after);
    assert!(
        state.settings_open.get(),
        "the visible gear still receives clicks"
    );
}

fn center(rect: Rect) -> Point {
    Point {
        x: (rect.x0 + rect.x1) * 0.5,
        y: (rect.y0 + rect.y1) * 0.5,
    }
}

fn click(app: &mut App, rect: Rect) {
    let position = center(rect);
    app.handle_event(InputEvent::PointerMoved {
        pointer: smudge::core::input::Pointer::MOUSE,
        position,
    });
    app.handle_event(InputEvent::PointerDown {
        pointer: smudge::core::input::Pointer::MOUSE,
        position,
        button: PointerButton::Primary,
    });
    app.handle_event(InputEvent::PointerUp {
        pointer: smudge::core::input::Pointer::MOUSE,
        position,
        button: PointerButton::Primary,
    });
    app.frame();
}

#[test]
fn new_session_focuses_the_draft_even_when_already_on_welcome() {
    let (mut app, state) = shell(60, 760.0, true);
    assert!(state.welcome_open.get());
    let action = button_bounds(&app, "New session");
    click(&mut app, action);
    let input = app
        .semantics_nodes()
        .into_iter()
        .find(|node| matches!(node.role, Role::TextInput | Role::MultilineTextInput))
        .expect("welcome has a composer");
    assert!(
        input.bounds.y0 > 0.0 && input.bounds.y1 < 760.0,
        "{:?}",
        input.bounds
    );
    assert_eq!(app.focused(), Some(input.id));
}

#[test]
fn the_brand_preserves_the_cat_proportions_and_new_session_shows_the_square_pen() {
    let (mut app, _) = shell(2, 760.0, true);
    let new = button_bounds(&app, "New session");
    let deadline = Instant::now() + Duration::from_secs(2);
    let (mark, pen) = loop {
        let mut mark = None;
        let mut pen = None;
        for item in app.frame().list.items() {
            let DisplayItem::Op(PaintOp::Image {
                rect, image, tint, ..
            }) = item
            else {
                continue;
            };
            if rect.x0 < 32.0 && rect.y1 <= new.y0 && tint.is_none() {
                mark = Some(*rect);
            }
            if rect.x0 < 32.0 && rect.y0 >= new.y0 && rect.y1 <= new.y1 {
                pen = Some(image.clone());
            }
        }
        if let (Some(mark), Some(pen)) = (mark, pen) {
            break (mark, pen);
        }
        assert!(Instant::now() < deadline, "the sidebar images did not load");
        thread::sleep(Duration::from_millis(5));
    };
    assert!((mark.height() - 22.0).abs() < 0.5, "{mark:?}");
    assert!(
        (mark.width() - mark.height() * 240.0 / 228.0).abs() < 0.5,
        "{mark:?}"
    );
    assert_eq!(pen.width(), 16);
    assert_eq!(pen.height(), 16);
    let alpha = |x: usize, y: usize| pen.pixels()[(y * 16 + x) * 4 + 3];
    assert!(
        alpha(2, 7) > 128 && alpha(2, 9) > 128,
        "the square pen has a left frame beside the pen stroke"
    );
}

/// The color that fills `row`, whose items paint relative to the places and
/// offsets open around them.
fn session_fill(app: &mut App, row: Rect) -> Option<Color> {
    let mut origins = vec![Point::default()];
    app.frame().list.items().iter().find_map(|item| {
        let origin = *origins.last().expect("every pop follows its push");
        match item {
            DisplayItem::PushPlace(by) | DisplayItem::PushOffset(by) => origins.push(Point {
                x: origin.x + by.x,
                y: origin.y + by.y,
            }),
            DisplayItem::PopPlace | DisplayItem::PopOffset => {
                origins.pop();
            }
            DisplayItem::Op(PaintOp::FillRect { rect, brush, .. })
                if rect.translated(origin) == row =>
            {
                return brush.color();
            }
            _ => {}
        }
        None
    })
}

#[test]
fn the_session_list_paints_distinct_normal_hover_and_selected_states() {
    for (dark, hover, selected, selected_hover) in [
        (
            true,
            Color::rgba(232, 226, 245, 13),
            Color::rgba(232, 226, 245, 22),
            Color::rgba(232, 226, 245, 31),
        ),
        (
            false,
            Color::rgba(26, 20, 46, 11),
            Color::rgba(26, 20, 46, 18),
            Color::rgba(26, 20, 46, 26),
        ),
    ] {
        let (mut app, state) = shell(2, 760.0, dark);
        let first = button_bounds(&app, "Session 0");
        let second = button_bounds(&app, "Session 1");
        assert_eq!(
            session_fill(&mut app, first).unwrap_or(Color::TRANSPARENT),
            Color::TRANSPARENT,
            "idle rows show the sidebar background"
        );
        app.handle_event(InputEvent::PointerMoved {
            pointer: smudge::core::input::Pointer::MOUSE,
            position: center(first),
        });
        assert_eq!(session_fill(&mut app, first), Some(hover));
        click(&mut app, first);
        assert_eq!(state.store.borrow().active_id(), Some("s0"));
        assert_eq!(session_fill(&mut app, first), Some(selected_hover));
        app.handle_event(InputEvent::PointerMoved {
            pointer: smudge::core::input::Pointer::MOUSE,
            position: center(second),
        });
        assert_eq!(session_fill(&mut app, first), Some(selected));
        assert_eq!(session_fill(&mut app, second), Some(hover));
    }
}

#[test]
fn a_long_session_list_mounts_only_the_rows_in_view_and_scrolls_to_the_last() {
    let (mut app, _state) = shell(400, 760.0, true);
    let rows = |app: &App| {
        app.semantics_nodes()
            .into_iter()
            .filter(|node| {
                node.label
                    .as_deref()
                    .is_some_and(|label| label.starts_with("Session "))
            })
            .count()
    };
    assert!(rows(&app) < 60, "{} rows mounted", rows(&app));
    app.handle_event(InputEvent::PointerMoved {
        pointer: smudge::core::input::Pointer::MOUSE,
        position: Point { x: 110.0, y: 320.0 },
    });
    app.handle_event(InputEvent::Wheel {
        delta: Point {
            x: 0.0,
            y: 100_000.0,
        },
    });
    app.frame();
    app.frame();
    button_bounds(&app, "Session 399");
    assert!(rows(&app) < 60, "{} rows mounted", rows(&app));
}
