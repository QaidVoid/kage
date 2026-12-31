//! Every clickable control shows a pointer when the mouse rests on it.

use std::rc::Rc;

use kage_desktop::store::Store;
use kage_desktop::ui::bridge::AppState;
use kage_desktop::ui::overlays::Splash;
use kage_desktop::ui::{root_view, theme::theme_for};
use smudge::core::app::{App, AppConfig, RepaintMode};
use smudge::core::input::InputEvent;
use smudge::core::semantics::Role;
use smudge::core::window::{Cursor, WindowState};
use smudge::prelude::*;

const CLICKABLE: [Role; 6] = [
    Role::Button,
    Role::MenuItem,
    Role::Tab,
    Role::CheckBox,
    Role::RadioButton,
    Role::ListItem,
];

fn shell(size: Size) -> (App, Rc<AppState>) {
    TextSystem::bundled_only().install();
    let mut store = Store::new("/workspace/default", false);
    store.set_active("");
    store.take_outgoing();
    let state = Rc::new(AppState::new(store));
    state.refresh();
    state.splash.set(Splash::Gone);
    let mounted = Rc::clone(&state);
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
    theme_for(true).install(&mut app);
    app.frame();
    (app, state)
}

/// Moves the pointer over every clickable node and returns the controls
/// that still show the default arrow.
fn arrowed(app: &mut App, size: Size) -> Vec<String> {
    let nodes: Vec<(Role, Option<String>, Rect)> = app
        .semantics_nodes()
        .into_iter()
        .map(|node| (node.role, node.label, node.bounds))
        .collect();
    let mut missed = Vec::new();
    for (role, label, bounds) in nodes {
        if !CLICKABLE.contains(&role) || bounds.width() <= 0.0 || bounds.height() <= 0.0 {
            continue;
        }
        let position = Point {
            x: bounds.x0 + bounds.width() / 2.0,
            y: bounds.y0 + bounds.height() / 2.0,
        };
        if position.x < 0.0
            || position.y < 0.0
            || position.x >= size.width
            || position.y >= size.height
        {
            continue;
        }
        app.handle_event(InputEvent::PointerMoved {
            pointer: smudge::core::input::Pointer::MOUSE,
            position,
        });
        app.frame();
        if app.cursor() != Cursor::Pointer {
            missed.push(format!(
                "{role:?} {label:?} at {position:?} shows {:?}",
                app.cursor()
            ));
        }
    }
    missed
}

#[test]
fn clickable_controls_show_a_pointer() {
    let size = Size::new(1920.0, 1080.0);
    for (screen, prepare) in [
        ("welcome", None::<fn(&mut App, &Rc<AppState>)>),
        (
            "settings",
            Some(|app: &mut App, state: &Rc<AppState>| {
                state.settings_open.set(true);
                app.frame();
            }),
        ),
    ] {
        let (mut app, state) = shell(size);
        if let Some(prepare) = prepare {
            prepare(&mut app, &state);
        }
        let missed = arrowed(&mut app, size);
        assert!(missed.is_empty(), "{screen}: {}", missed.join("; "));
    }
}
