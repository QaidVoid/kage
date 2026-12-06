//! Exercise the actual shell through changes to window size and pane state.

use std::rc::Rc;

use kage_desktop::smudge_app::{bridge::AppState, root_view, theme::theme_for};
use kage_desktop::store::Store;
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
            clear_color: Color::rgb(15, 14, 19),
            repaint: RepaintMode::Damage,
        },
        move || root_view(&mounted),
    );
    app.set_theme(theme_for(true));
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
fn welcome_composer_is_centered_in_the_wide_conversation() {
    TextSystem::bundled_only().install();
    let state = Rc::new(AppState::new(Store::empty()));
    state
        .splash
        .set(kage_desktop::smudge_app::overlays::Splash::Gone);
    let size = Size::new(1920.0, 1080.0);
    let mut app = App::new(
        AppConfig {
            viewport: size,
            scale: 1.0,
            clear_color: Color::WHITE,
            repaint: RepaintMode::Damage,
        },
        move || root_view(&state),
    );
    app.set_window_state(WindowState::default().with_size(size));
    app.set_theme(theme_for(true));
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
