//! Headless checks for the smudge app bridge: events, titles, shortcuts and
//! the theme. None of these need a window or a reactive runtime.

use kage_client::Frame;
use kage_desktop::smudge_app::bridge::{
    apply_event_to_store, command_for_shortcut, session_titles_from_store, shortcut_for_event,
    snapshot_from_event, transcript_lines_from_store,
};
use kage_desktop::smudge_app::theme::{SURFACE_KAGE, theme_for};
use kage_desktop::smudge_app::{parse_args, run_commands};
use kage_desktop::store::Store;
use kage_desktop::transport::{Event, State};
use smudge::core::input::{Key, KeyEvent, Modifiers};
use smudge::core::theme::{ColorToken, Theme};
use std::time::Duration;

#[test]
fn a_state_event_reports_its_label_as_status_and_row() {
    let snapshot = snapshot_from_event(&Event::State(State::Connected));
    assert_eq!(snapshot.connection, "connected");
    assert_eq!(snapshot.row, "connected");
}

#[test]
fn a_reconnect_event_reports_its_attempt_and_delay() {
    let event = Event::State(State::Reconnecting {
        attempt: 3,
        delay: Duration::from_secs(4),
    });
    let snapshot = snapshot_from_event(&event);
    assert_eq!(snapshot.connection, "reconnecting, attempt 3 in 4s");
    assert_eq!(snapshot.row, snapshot.connection);
}

#[test]
fn a_frame_event_reports_its_method_without_a_connection() {
    let event = Event::Frame(kage_client::Frame::Notification {
        method: "session/update".to_owned(),
        params: serde_json::json!({}),
    });
    let snapshot = snapshot_from_event(&event);
    assert_eq!(snapshot.row, "session/update");
    assert!(snapshot.connection.is_empty());
}

#[test]
fn an_empty_store_has_no_titles_or_transcript() {
    let store = Store::empty();
    assert!(session_titles_from_store(&store).is_empty());
    assert!(transcript_lines_from_store(&store).is_empty());
}

#[test]
fn a_new_session_queues_an_open_before_any_title_exists() {
    let mut store = Store::new("/workspace", false);
    assert!(session_titles_from_store(&store).is_empty());
    store.new_session();
    assert!(
        store.take_outgoing().iter().any(|frame| matches!(
            frame,
            kage_client::Frame::Request { method, .. } if method == "session/new"
        )),
        "the open goes out as a request"
    );
    assert!(
        session_titles_from_store(&store).is_empty(),
        "no title exists until the engine answers"
    );
}

#[test]
fn the_four_shortcuts_map_to_their_commands() {
    assert_eq!(command_for_shortcut("Ctrl+N", false), Some("new"));
    assert_eq!(command_for_shortcut("Ctrl+F", false), Some("find"));
    assert_eq!(command_for_shortcut("Ctrl+,", false), Some("settings"));
    assert_eq!(command_for_shortcut("Escape", true), Some("close"));
}

#[test]
fn escape_without_settings_and_unknown_keys_do_nothing() {
    assert_eq!(command_for_shortcut("Escape", false), None);
    // Ctrl+Q quits, as the egui shell's binding did.
    assert_eq!(command_for_shortcut("Ctrl+Q", true), Some("quit"));
    assert_eq!(
        command_for_shortcut("Ctrl+Shift+Tab", true),
        Some("cycle-mode")
    );
    assert_eq!(command_for_shortcut("", false), None);
}

#[test]
fn both_themes_define_the_kage_and_builtin_tokens() {
    for dark in [true, false] {
        let theme: Theme = theme_for(dark);
        // The surface is solid; ink and lines keep the design's alpha.
        assert!(theme.color(ColorToken::SURFACE).is_opaque());
        assert!(theme.color(ColorToken::TEXT).a > 0);
        assert!(theme.color(ColorToken::ACCENT).is_opaque());
        assert!(theme.color(ColorToken::BORDER).a > 0);
        assert!(theme.colors.contains_key(SURFACE_KAGE));
        assert_eq!(
            theme.colors.get(SURFACE_KAGE),
            Some(&theme.color(ColorToken::SURFACE))
        );
    }
}

#[test]
fn dark_and_light_themes_differ() {
    assert_ne!(
        theme_for(true).color(ColorToken::SURFACE),
        theme_for(false).color(ColorToken::SURFACE)
    );
}

#[test]
fn flags_choose_the_transport_and_report_bad_pairs() {
    let replay = parse_args(["--replay".to_owned()].into_iter());
    assert!(replay.is_replay());
    assert_eq!(replay.error(), None);

    let ws = parse_args(
        [
            "--ws".to_owned(),
            "ws://127.0.0.1:1234".to_owned(),
            "--token".to_owned(),
            "secret".to_owned(),
        ]
        .into_iter(),
    );
    assert!(ws.is_ws());
    assert_eq!(ws.ws(), Some(("ws://127.0.0.1:1234", "secret")));

    let missing_token = parse_args(["--ws".to_owned(), "ws://host".to_owned()].into_iter());
    assert!(missing_token.error().is_some());

    let unknown = parse_args(["--nope".to_owned()].into_iter());
    assert!(unknown.error().is_some());
}

#[test]
fn a_state_event_reaches_the_store() {
    let mut store = Store::empty();
    assert!(!store.connect().is_connected());
    apply_event_to_store(&mut store, &Event::State(State::Connected));
    assert!(store.connect().is_connected());
}

#[test]
fn a_key_event_maps_to_a_shortcut() {
    let event = KeyEvent {
        key: Key::Character("N".to_owned()),
        pressed: true,
        repeat: false,
        modifiers: Modifiers {
            control: true,
            ..Modifiers::default()
        },
        text: None,
    };
    assert_eq!(shortcut_for_event(&event, false, false), Some("new"));

    let escape = KeyEvent {
        key: Key::Escape,
        pressed: true,
        repeat: false,
        modifiers: Modifiers::default(),
        text: None,
    };
    assert_eq!(shortcut_for_event(&escape, true, false), Some("close"));
    assert_eq!(shortcut_for_event(&escape, false, true), Some("close"));
    assert_eq!(shortcut_for_event(&escape, false, false), None);
}

#[test]
fn connecting_queues_a_handshake_command() {
    let mut store = Store::new("/workspace", false);
    store.set_connect(State::Connected);
    assert!(
        matches!(
            store.take_commands().as_slice(),
            [kage_desktop::store::Command::Handshake { .. }]
        ),
        "the first connection queues one handshake"
    );
}

#[test]
fn the_handshake_command_sends_initialize() {
    let mut store = Store::new("/workspace", false);
    store.set_connect(State::Connected);
    run_commands(&mut store);
    assert!(
        store.take_outgoing().iter().any(|frame| matches!(
            frame,
            Frame::Request { method, .. } if method == "initialize"
        )),
        "the handshake sends initialize to the engine"
    );
}

/// Mounts the whole shell headlessly and runs frames through both the
/// welcome branch and the transcript branch.
///
/// This is the reactive guard: a binding that writes a signal it reads
/// (a highlight clamped to a value it already holds, say) cycles until the
/// runtime gives up, and the panic fails this test. Individual views have
/// their own mounts; only the assembled shell catches a cycle that needs
/// two of them.
#[test]
fn the_whole_shell_boots_and_runs_frames() {
    use kage_desktop::smudge_app::bridge::AppState;
    use kage_desktop::smudge_app::root_view;
    use kage_desktop::smudge_app::theme::theme_for;
    use kage_desktop::store::Store;
    use smudge::core::app::{App, AppConfig, RepaintMode};
    use smudge::core::reactive::prelude::*;
    use smudge::prelude::{Color, IntoElement, Size, TextSystem};

    TextSystem::bundled_only().install();
    for welcome in [true, false] {
        let state = std::rc::Rc::new(AppState::new(Store::empty()));
        state.welcome_open.set(welcome);
        let build_state = std::rc::Rc::clone(&state);
        let mut app = App::new(
            AppConfig {
                viewport: Size::new(1100.0, 760.0),
                scale: 1.0,
                clear_color: Color::rgb(15, 14, 19),
                repaint: RepaintMode::Damage,
            },
            move || root_view(&build_state).into_any(),
        );
        app.set_theme(theme_for(true));
        for _ in 0..5 {
            app.frame();
        }
    }
}

/// A pinned full-window wrapper over the tree must not take presses while
/// its content is hidden.
///
/// The splash and setup screens mount as absolute wrappers pinned to every
/// window edge. When they were left pinned and empty after their content
/// went away, every press landed on the empty wrapper and the shell under
/// it became dead. The second half proves the harness can fail: the same
/// wrapper without `hidden` does take the press.
#[test]
fn a_pinned_overlay_swallows_presses_only_while_it_shows() {
    use std::cell::Cell;

    use smudge::core::app::{App, AppConfig, RepaintMode};
    use smudge::core::geometry::{Color, Point, Size};
    use smudge::core::input::{InputEvent, PointerButton};
    use smudge::core::style::{Edges, Length};
    use smudge::prelude::*;

    TextSystem::bundled_only().install();
    let press = |hidden: bool| -> bool {
        let pressed = std::rc::Rc::new(Cell::new(false));
        let flag = std::rc::Rc::clone(&pressed);
        let mut app = App::new(
            AppConfig {
                viewport: Size::new(200.0, 100.0),
                scale: 1.0,
                clear_color: Color::WHITE,
                repaint: RepaintMode::Damage,
            },
            move || {
                let flag = std::rc::Rc::clone(&flag);
                column()
                    .width(pct(100.0))
                    .height(pct(100.0))
                    .child(
                        panel()
                            .width(px(100.0))
                            .height(px(40.0))
                            .focusable()
                            .on_press(move || flag.set(true))
                            .child(label("Press")),
                    )
                    .child(
                        show(|| false, || panel().width(pct(100.0)).height(pct(100.0)))
                            .absolute()
                            .inset(Edges::all(Length::Px(0.0)))
                            .hidden(move || hidden),
                    )
            },
        );
        app.frame();
        for event in [
            InputEvent::PointerMoved {
                position: Point { x: 10.0, y: 10.0 },
            },
            InputEvent::PointerDown {
                position: Point { x: 10.0, y: 10.0 },
                button: PointerButton::Primary,
            },
            InputEvent::PointerUp {
                position: Point { x: 10.0, y: 10.0 },
                button: PointerButton::Primary,
            },
        ] {
            app.handle_event(event);
        }
        app.frame();
        pressed.get()
    };
    assert!(
        press(true),
        "a hidden pinned wrapper lets the press through"
    );
    assert!(
        !press(false),
        "an empty pinned wrapper takes the press, which is why it must hide"
    );
}
