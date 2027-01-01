//! Exercise the actual shell through changes to window size and pane state.

use std::rc::Rc;

use kage_desktop::store::Store;
use kage_desktop::ui::{bridge::AppState, root_view, theme::theme_for};
use smudge::core::app::{App, AppConfig, RepaintMode};
use smudge::core::semantics::Role;
use smudge::core::window::WindowState;
use smudge::prelude::*;

#[test]
fn workbench_docks_once_and_survives_a_resize_with_sidebar_closed() {
    TextSystem::bundled_only().install();
    let state = Rc::new(AppState::new(Store::empty()));
    let mounted = Rc::clone(&state);
    let mut app = App::new(
        AppConfig {
            viewport: Size::new(1400.0, 760.0),
            scale: 1.0,
            clear_color: Color::rgb(15, 14, 19).into(),
            repaint: RepaintMode::Damage,
        },
        move || root_view(&mounted),
    );
    theme_for(true).install(&mut app);
    for (width, sidebar) in [
        (1400.0, true),
        (1400.0, false),
        (1000.0, false),
        (1400.0, false),
    ] {
        let size = Size::new(width, 760.0);
        app.set_viewport(size, 1.0);
        app.set_window_state(WindowState::default().with_size(size));
        state.sidebar_open.set(sidebar);
        state.workbench_open.set(true);
        state.workbench_tab.set(1);
        app.frame();
        assert!(state.workbench_open.get());
        let nodes = app.semantics_nodes();
        let changes: Vec<_> = nodes
            .iter()
            .filter(|node| node.role == Role::Tab && node.label.as_deref() == Some("Changes"))
            .collect();
        assert_eq!(changes.len(), 1, "width={width}, sidebar={sidebar}");
        assert_eq!(changes[0].selected, Some(false));
        assert!(changes[0].bounds.width() > 0.0);
        let files = nodes
            .iter()
            .find(|node| node.role == Role::Tab && node.label.as_deref() == Some("Files"))
            .expect("the Files tab is visible");
        assert_eq!(files.selected, Some(true));
        assert!(
            files.bounds.origin().x >= 0.0
                && files.bounds.origin().x + files.bounds.width() <= width
        );
    }
}

#[test]
fn a_narrow_window_lays_the_sidebar_over_the_conversation_for_a_while() {
    TextSystem::bundled_only().install();
    let state = Rc::new(AppState::new(Store::empty()));
    let mounted = Rc::clone(&state);
    let size = Size::new(1280.0, 800.0);
    let mut app = App::new(
        AppConfig {
            viewport: size,
            scale: 1.0,
            clear_color: Color::WHITE.into(),
            repaint: RepaintMode::Damage,
        },
        move || root_view(&mounted),
    );
    theme_for(true).install(&mut app);
    let resize = |app: &mut App, width: f32| {
        let size = Size::new(width, 800.0);
        app.set_viewport(size, 1.0);
        app.set_window_state(WindowState::default().with_size(size));
        app.frame();
        app.frame();
    };
    let prompt = |app: &App| {
        let nodes = app.semantics_nodes().into_iter();
        let mut fields = nodes.filter(|node| node.role == Role::MultilineTextInput);
        fields.next().expect("the prompt shows").bounds
    };
    resize(&mut app, 1280.0);
    let wide = prompt(&app);
    resize(&mut app, 420.0);
    assert!(!state.sidebar_open.get(), "no room for it");
    let narrow = prompt(&app);
    assert!(narrow.x0 >= 0.0 && narrow.x1 <= 420.0, "{narrow:?}");

    state.sidebar_open.set(true);
    app.frame();
    app.frame();
    assert_eq!(prompt(&app), narrow, "the sidebar pushes nothing away");
    let new = app.semantics_nodes();
    let new = new
        .iter()
        .find(|node| node.label.as_deref() == Some("New session"));
    assert!(new.is_some_and(|node| node.bounds.x1 > 200.0));

    resize(&mut app, 1280.0);
    assert!(state.sidebar_open.get());
    assert_eq!(prompt(&app), wide, "every pane has its width back");
}

#[test]
fn welcome_composer_is_centered_in_the_wide_conversation() {
    TextSystem::bundled_only().install();
    let state = Rc::new(AppState::new(Store::empty()));
    state.splash.set(kage_desktop::ui::overlays::Splash::Gone);
    let size = Size::new(1920.0, 1080.0);
    let mut app = App::new(
        AppConfig {
            viewport: size,
            scale: 1.0,
            clear_color: Color::WHITE.into(),
            repaint: RepaintMode::Damage,
        },
        move || root_view(&state),
    );
    app.set_window_state(WindowState::default().with_size(size));
    theme_for(true).install(&mut app);
    app.frame();
    let nodes = app.semantics_nodes();
    let sidebar = nodes
        .iter()
        .find(|node| node.role == Role::Splitter)
        .expect("sidebar divider");
    assert!(
        (sidebar.bounds.x0 - 270.0).abs() < 1.0,
        "{:?}",
        sidebar.bounds
    );
    let input = nodes
        .iter()
        .find(|node| matches!(node.role, Role::TextInput | Role::MultilineTextInput))
        .expect("visible composer field");
    let center = (input.bounds.x0 + input.bounds.x1) / 2.0;
    assert!((center - 1098.0).abs() < 20.0, "{:?}", input.bounds);
    assert!(
        input.bounds.y0 > 300.0 && input.bounds.y1 < 680.0,
        "{:?}",
        input.bounds
    );
}
