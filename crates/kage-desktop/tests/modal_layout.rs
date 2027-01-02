//! Headless layout and input regressions for settings, setup and dialogs.

use std::rc::Rc;

use kage_client::wire::FoldersResult;
use kage_client::{Frame, RequestId};
use kage_desktop::store::Store;
use kage_desktop::transport::State;
use kage_desktop::ui::bridge::AppState;
use kage_desktop::ui::detail::approval_card;
use kage_desktop::ui::dialogs::{rewind_dialog, swarm_dialog};
use kage_desktop::ui::overlays::{folder_browser, help_overlay, setup_screen};
use kage_desktop::ui::settings::{Section, settings_modal};
use kage_desktop::ui::theme::theme_for;
use serde_json::json;
use smudge::core::app::{App, AppConfig, RepaintMode};
use smudge::core::geometry::{Color, Point, Rect, Size};
use smudge::core::input::{InputEvent, Key, KeyEvent, Modifiers, PointerButton};
use smudge::core::window::WindowState;
use smudge::prelude::*;

fn mount(
    state: AppState,
    width: f32,
    height: f32,
    view: impl Fn(&Rc<AppState>) -> AnyElement + 'static,
) -> (App, Rc<AppState>) {
    TextSystem::bundled_only().install();
    let state = Rc::new(state);
    let build = Rc::clone(&state);
    let mut app = App::new(
        AppConfig {
            viewport: Size::new(width, height),
            scale: 1.0,
            clear_color: Color::WHITE.into(),
            repaint: RepaintMode::Damage,
        },
        move || {
            column()
                .width(pct(100.0))
                .height(pct(100.0))
                .child(view(&build))
        },
    );
    theme_for(true).install(&mut app);
    settle(&mut app);
    (app, state)
}

fn settle(app: &mut App) {
    for _ in 0..5 {
        app.frame();
    }
}

fn bounds(app: &App, text: &str) -> Rect {
    app.semantics_nodes()
        .into_iter()
        .find(|node| node.label.as_deref() == Some(text) || node.value.as_deref() == Some(text))
        .unwrap_or_else(|| panic!("missing {text:?}"))
        .bounds
}

fn point(x: f32, y: f32) -> Point {
    Point { x, y }
}

fn scroll_down(app: &mut App, position: Point) {
    app.handle_event(InputEvent::PointerMoved {
        pointer: smudge::core::input::Pointer::MOUSE,
        position,
    });
    app.handle_event(InputEvent::Wheel {
        delta: point(0.0, 10_000.0),
    });
    settle(app);
}

fn click(app: &mut App, rect: Rect) {
    let position = point((rect.x0 + rect.x1) / 2.0, (rect.y0 + rect.y1) / 2.0);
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
    settle(app);
}

#[test]
fn settings_uses_the_reference_desktop_proportions() {
    let state = AppState::new(Store::empty());
    state.settings_open.set(true);
    let (app, _) = mount(state, 1920.0, 1080.0, |state| {
        settings_modal(state).into_any()
    });
    let card = bounds(&app, "Settings");
    assert!((card.width() - 960.0).abs() < 1.0, "{card:?}");
    assert!((card.height() - 720.0).abs() < 1.0, "{card:?}");
    let general_tab = bounds(&app, "General");
    assert!((general_tab.width() - 203.0).abs() < 1.0, "{general_tab:?}");
    assert!((general_tab.height() - 36.0).abs() < 1.0, "{general_tab:?}");
    let close = bounds(&app, "Close");
    assert!((card.x1 - close.x1 - 13.0).abs() < 1.0, "{close:?}");
    assert!((close.y0 - card.y0 - 13.0).abs() < 1.0, "{close:?}");
    let appearance = bounds(&app, "Appearance");
    assert!(
        (appearance.x0 - card.x0 - 257.0).abs() < 1.0,
        "{appearance:?}"
    );
    let first_card = bounds(&app, "System");
    let fifth_card = bounds(&app, "Kimi light");
    assert!((first_card.width() - 150.0).abs() < 1.0, "{first_card:?}");
    assert!(fifth_card.y0 > first_card.y0, "the fifth card wraps");
}

#[test]
fn clicking_settings_tabs_replaces_the_page_for_all_ten_sections() {
    use smudge::core::semantics::Role;

    let state = AppState::new(Store::empty());
    state.settings_open.set(true);
    let (mut app, state) = mount(state, 1920.0, 1080.0, |state| {
        settings_modal(state).into_any()
    });
    let pages = [
        (Section::Agents, "Reading the engine's options\u{2026}"),
        (Section::Providers, "Add provider"),
        (Section::Mcp, "Reading the engine's configuration\u{2026}"),
        (
            Section::Permissions,
            "Open a session to see and change its permission mode.",
        ),
        (Section::Plugins, "Plugin directory"),
        (Section::Connection, "Connect with"),
        (Section::Keyboard, "Shortcuts"),
        (
            Section::Archived,
            "Nothing archived. Archive a session from its \u{2026} menu.",
        ),
        (Section::About, "Protocol"),
        (Section::General, "Appearance"),
    ];
    let mut previous = "Appearance";
    for (section, marker) in pages {
        let tab = app
            .semantics_nodes()
            .into_iter()
            .find(|node| {
                node.role == Role::Button && node.label.as_deref() == Some(section.label())
            })
            .unwrap_or_else(|| panic!("missing {section:?} tab"));
        click(&mut app, tab.bounds);
        assert_eq!(Section::at(state.settings_section.get()), section);
        assert!(
            state.settings_open.get(),
            "selecting {section:?} closed Settings"
        );
        let nodes = app.semantics_nodes();
        assert!(
            nodes
                .iter()
                .any(|node| node.label.as_deref() == Some(marker)
                    || node.value.as_deref() == Some(marker)),
            "clicking {section:?} did not replace the page with {marker:?}"
        );
        assert!(
            !nodes
                .iter()
                .any(|node| node.label.as_deref() == Some(previous)
                    || node.value.as_deref() == Some(previous)),
            "the previous page containing {previous:?} is still mounted"
        );
        assert!(nodes.iter().any(|node| {
            node.role == Role::Button
                && node.label.as_deref() == Some(section.label())
                && node.selected == Some(true)
        }));
        previous = marker;
    }
    let close = bounds(&app, "Close");
    click(&mut app, close);
    assert!(!state.settings_open.get());
}

#[test]
fn theme_previews_wrap_without_overlapping_on_a_narrow_settings_page() {
    let state = AppState::new(Store::empty());
    state.settings_open.set(true);
    let (app, _) = mount(state, 550.0, 700.0, |state| {
        settings_modal(state).into_any()
    });
    let card = bounds(&app, "Settings");
    let swatches = [
        "System",
        "kage shadow",
        "kage dawn",
        "Kimi dark",
        "Kimi light",
    ]
    .map(|name| bounds(&app, name));
    for swatch in &swatches {
        assert!(
            swatch.x0 >= card.x0 && swatch.x1 <= card.x1,
            "{swatch:?} outside {card:?}"
        );
        assert!(swatch.width() >= 100.0, "preview squeezed: {swatch:?}");
    }
    assert!(
        swatches[4].y0 > swatches[0].y0,
        "the last preview moves to another row"
    );
}

#[test]
fn system_theme_control_keeps_room_for_its_value_on_a_narrow_settings_page() {
    let state = AppState::new(Store::empty());
    state.settings_open.set(true);
    let (app, _) = mount(state, 550.0, 900.0, |state| {
        settings_modal(state).into_any()
    });
    let control = app
        .semantics_nodes()
        .into_iter()
        .find(|node| {
            node.role == smudge::core::semantics::Role::ComboBox
                && node.label.as_deref() == Some("System on a dark desktop")
        })
        .expect("the dark desktop theme picker is present")
        .bounds;
    assert!(
        control.width() >= 150.0,
        "theme picker squeezed: {control:?}"
    );
    assert!(
        control.x1 <= bounds(&app, "Settings").x1,
        "theme picker outside the card: {control:?}"
    );
}

#[test]
fn the_last_settings_section_is_reachable_on_a_short_window() {
    let state = AppState::new(Store::empty());
    state.settings_open.set(true);
    let (mut app, state) = mount(state, 620.0, 310.0, |state| {
        settings_modal(state).into_any()
    });
    let close = bounds(&app, "Close");
    let general = bounds(&app, "General");
    scroll_down(&mut app, point(general.x0 + 8.0, general.y0 + 8.0));
    let about = bounds(&app, "About");
    assert!(about.y1 < 310.0, "About below the window: {about:?}");
    click(&mut app, about);
    assert_eq!(Section::at(state.settings_section.get()), Section::About);
    assert_eq!(bounds(&app, "Close"), close);
}

#[test]
fn setup_keeps_the_form_at_a_readable_width_and_scrolls_to_retry() {
    let state = AppState::new(Store::empty());
    state.connect.set(State::Refused("fixture".to_owned()));
    let (mut app, _) = mount(state, 1200.0, 300.0, |state| setup_screen(state).into_any());
    let browse = bounds(&app, "Browse\u{2026}");
    let heading = bounds(&app, "kage is not installed or could not start");
    assert!(
        browse.x1 - heading.x0 <= 620.0,
        "setup spans the window: {browse:?} {heading:?}"
    );
    scroll_down(&mut app, point(600.0, 220.0));
    let retry = bounds(&app, "Check Again");
    assert!(
        retry.y0 >= 0.0 && retry.y1 <= 300.0,
        "retry clipped: {retry:?}"
    );
}

#[test]
fn setup_says_why_a_chosen_program_cannot_be_used() {
    let state = AppState::new(Store::empty());
    state.connect.set(State::Refused("fixture".to_owned()));
    state.setup_path.set("/missing/kage".to_owned());
    let (mut app, _) = mount(state, 1200.0, 800.0, |state| setup_screen(state).into_any());
    let using = bounds(&app, "Use");
    click(&mut app, using);
    let told = |app: &App| {
        app.semantics_nodes().into_iter().any(|node| {
            node.value
                .is_some_and(|text| text.contains("cannot run /missing/kage"))
        })
    };
    let start = std::time::Instant::now();
    while !told(&app) && start.elapsed().as_secs() < 10 {
        std::thread::sleep(std::time::Duration::from_millis(10));
        app.frame();
    }
    assert!(told(&app), "the screen never heard back");
}

#[test]
fn folder_browser_list_and_controls_fit_a_short_narrow_window() {
    let state = AppState::new(Store::empty());
    state.folder_browser_open.set(true);
    state.folder_browser_path.set("/project".to_owned());
    state.folder_browser_listing.set(Some(Ok(FoldersResult {
        path: "/project".to_owned(),
        folders: (0..24).map(|index| format!("child {index}")).collect(),
        ..FoldersResult::default()
    })));
    let (mut app, state) = mount(state, 310.0, 320.0, |state| {
        folder_browser(state).into_any()
    });
    let open = bounds(&app, "Open");
    let path = bounds(&app, "/project");
    assert!(path.width() > 140.0, "path field squeezed: {path:?}");
    assert!(open.x1 < 310.0 && open.y0 > 0.0, "Open clipped: {open:?}");
    let first = bounds(&app, "child 0");
    scroll_down(&mut app, point(first.x0 + 10.0, first.y0 + 10.0));
    let last = bounds(&app, "child 23");
    assert!(
        last.y0 >= 0.0 && last.y1 < 320.0,
        "last folder clipped: {last:?}"
    );
    click(&mut app, last);
    assert_eq!(state.folder_browser_path.get(), "/project/child 23");
}

#[test]
fn help_close_remains_visible_while_its_body_scrolls() {
    let state = AppState::new(Store::empty());
    state.help_open.set(true);
    let (mut app, state) = mount(state, 420.0, 240.0, |state| help_overlay(state).into_any());
    let close = bounds(&app, "Close");
    assert!(
        close.y0 >= 0.0 && close.y1 <= 240.0,
        "Close clipped: {close:?}"
    );
    let heading_before = bounds(&app, "Shortcuts");
    scroll_down(&mut app, point(210.0, 180.0));
    assert!(bounds(&app, "Shortcuts").y0 < heading_before.y0);
    assert_eq!(bounds(&app, "Close"), close);
    click(&mut app, close);
    assert!(!state.help_open.get());
}

fn connected_store() -> Store {
    let mut store = Store::new("/project", false);
    store.set_connect(State::Connected);
    store.handshake(false);
    store.new_session();
    store.take_outgoing();
    store.absorb(Frame::Success {
        id: RequestId::Number(2),
        result: json!({"sessionId": "s1"}),
    });
    store.take_outgoing();
    store.set_active("s1");
    store
}

#[test]
fn swarm_actions_fit_when_the_dialog_offers_a_permission_change() {
    let mut store = connected_store();
    store.absorb(Frame::Notification {
        method: "session/update".to_owned(),
        params: json!({"sessionId": "s1", "update": {
            "sessionUpdate": "config_option_update",
            "configOptions": [{
                "id": "mode", "name": "Mode", "category": "mode",
                "type": "select", "currentValue": "ask",
                "options": [{"value": "ask", "name": "Ask First"}, {"value": "accept-edits", "name": "Accept Edits"}]
            }]
        }}),
    });
    let state = AppState::new(store);
    state.swarm_dialog_open.set(true);
    let (mut app, state) = mount(state, 310.0, 350.0, |state| swarm_dialog(state).into_any());
    let cancel = bounds(&app, "Cancel");
    let with_default = bounds(&app, "Enable with Accept Edits");
    let enable = bounds(&app, "Enable swarm");
    for bounds in [cancel, with_default, enable] {
        assert!(
            bounds.x0 >= 0.0 && bounds.x1 <= 310.0,
            "action clipped: {bounds:?}"
        );
        assert!(
            bounds.y0 >= 0.0 && bounds.y1 <= 350.0,
            "action clipped: {bounds:?}"
        );
    }
    assert!(enable.y0 > cancel.y0, "the actions need more than one row");
    click(&mut app, cancel);
    assert!(!state.swarm_dialog_open.get());
}

#[test]
fn rewind_actions_stay_on_screen_with_many_changed_files() {
    let mut store = connected_store();
    store.absorb(Frame::Notification {
        method: "session/update".to_owned(),
        params: json!({"sessionId": "s1", "update": {
            "sessionUpdate": "user_message_chunk", "content": {"type": "text", "text": "Change the files"},
        }}),
    });
    for i in 0..40 {
        store.absorb(Frame::Notification {
            method: "session/update".to_owned(),
            params: json!({"sessionId": "s1", "update": {
                "sessionUpdate": "tool_call", "toolCallId": format!("c{i}"), "title": "edit", "kind": "edit", "status": "completed",
                "content": [{"type": "diff", "path": format!("src/file_{i:02}.rs"), "oldText": "a\n", "newText": "b\n"}],
            }}),
        });
    }
    let state = AppState::new(store);
    state.rewind_dialog_open.set(true);
    let (mut app, state) = mount(state, 360.0, 360.0, |state| rewind_dialog(state).into_any());
    let cancel = bounds(&app, "Cancel");
    assert!(
        cancel.y0 > 0.0 && cancel.y1 < 360.0,
        "Cancel clipped: {cancel:?}"
    );
    assert!(bounds(&app, "Change the files").y0 > 0.0, "prompt clipped");
    let first = bounds(&app, "src/file_00.rs");
    assert!(
        first.y0 < cancel.y0,
        "the file list starts above the actions"
    );
    scroll_down(&mut app, point(first.x0 + 10.0, first.y0 + 4.0));
    let last = bounds(&app, "src/file_39.rs");
    assert!(
        last.y0 > 0.0 && last.y1 < cancel.y0,
        "last file clipped: {last:?}"
    );
    assert_eq!(bounds(&app, "Cancel"), cancel);
    click(&mut app, cancel);
    assert!(!state.rewind_dialog_open.get());
}

#[test]
fn every_permission_choice_has_a_line_of_its_own() {
    let mut store = connected_store();
    store.absorb(Frame::Request {
        id: RequestId::Number(17),
        method: "session/request_permission".to_owned(),
        params: json!({
            "sessionId": "s1", "toolCall": {"toolCallId": "call", "title": "Write a file"},
            "options": (1..=10).map(|i| json!({"optionId": format!("option-{i}"), "name": format!("Choice {i}{}", " and more".repeat(if i == 3 { 12 } else { 0 })), "kind": "allow_once"})).collect::<Vec<_>>(),
        }),
    });
    let (app, _) = mount(AppState::new(store), 310.0, 360.0, |state| {
        approval_card(&state.store, &state.transcript_rows, &state.detail, true)
            .expect("the active permission ask draws a card")
    });
    let long = format!("3. Choice 3{}", " and more".repeat(12));
    let lines = [
        "1. Choice 1",
        "2. Choice 2",
        &long,
        "4. Choice 4",
        "Choice 10",
    ]
    .map(|choice| bounds(&app, choice));
    assert!(
        lines.is_sorted_by(|one, next| one.y1 <= next.y0),
        "{lines:?}"
    );
    assert!(
        lines
            .iter()
            .all(|line| line.x0 == lines[0].x0 && line.x1 == lines[0].x1),
        "{lines:?}"
    );
    assert!(lines[0].x1 <= 310.0, "{lines:?}");
    assert!(
        lines[2].height() > lines[1].height(),
        "the long name is cut"
    );
}

#[test]
fn an_ask_of_kage_reads_as_a_question_and_fills_the_column() {
    let mut store = connected_store();
    store.absorb(Frame::Request {
        id: RequestId::Number(17),
        method: "session/request_permission".to_owned(),
        params: json!({
            "sessionId": "s1",
            "toolCall": {
                "toolCallId": "call", "title": "write",
                "rawInput": {"path": "a.txt", "content": "two\n", "overwrite": true},
                "_meta": {"kage": {
                    "approval": {},
                    "diff": "--- a/a.txt\n+++ b/a.txt\n@@ -1 +1 @@\n-one\n+two\n",
                }},
            },
            "options": [{"optionId": "yes", "name": "Yes", "kind": "allow_once"}],
        }),
    });
    let (app, _) = mount(AppState::new(store), 600.0, 400.0, |state| {
        let card = approval_card(&state.store, &state.transcript_rows, &state.detail, true)
            .expect("the active permission ask draws a card");
        column()
            .width(pct(100.0))
            .align_items(smudge::prelude::Align::Center)
            .child(card)
            .into_any()
    });
    let title = bounds(&app, "Replace a.txt?");
    assert!(
        title.x0 < 20.0,
        "the card is as narrow as its content: {title:?}"
    );
    let labels: Vec<_> = app
        .semantics_nodes()
        .iter()
        .filter_map(|it| it.label.clone())
        .collect();
    assert!(
        !labels.contains(&"a.txt".to_owned()),
        "named twice: {labels:?}"
    );
    assert!(labels.contains(&"Removed line 1".to_owned()), "{labels:?}");
}

/// A connected store whose `_kage/options/list` answer reaches the bridge.
fn store_with_options() -> Store {
    let mut store = Store::new("/workspace/home", false);
    store.set_connect(State::Connected);
    store.handshake(false);
    store.take_outgoing();
    store.absorb(Frame::Success {
        id: RequestId::Number(1),
        result: json!({"protocolVersion": 1, "agentInfo": {"name": "kage", "version": "0.1.0"}}),
    });
    store.ask_engine_options();
    let id = store
        .take_outgoing()
        .into_iter()
        .find_map(|frame| match frame {
            Frame::Request { id, method, .. } if method == "_kage/options/list" => Some(id),
            _ => None,
        })
        .expect("the fixture asks for the engine options");
    store.absorb(Frame::Success {
        id,
        result: json!({"options": [
            {"name": "compaction_threshold", "toml": "loop.compaction_threshold", "doc": "Fraction of the context window that triggers automatic compaction.", "kind": "fraction", "default": 0.8, "value": 0.8, "configured": true},
            {"name": "agent_max_depth", "toml": "agents.max_depth", "doc": "How deep agents may nest. 0 turns the agent tool off.", "kind": "int", "min": 0, "max": 3, "default": 1, "value": 1}
        ]}),
    });
    store
}

/// A connected store whose config snapshot holds no tool rules.
fn store_with_rules() -> Store {
    let mut store = Store::new("/workspace/home", false);
    store.set_connect(State::Connected);
    store.handshake(false);
    store.take_outgoing();
    store.absorb(Frame::Success {
        id: RequestId::Number(1),
        result: json!({"protocolVersion": 1, "agentInfo": {"name": "kage", "version": "0.1.0"}}),
    });
    store.take_outgoing();
    store.ask_config();
    let id = store
        .take_outgoing()
        .into_iter()
        .find_map(|frame| match frame {
            Frame::Request { id, method, .. } if method == "_kage/config/get" => Some(id),
            _ => None,
        })
        .expect("the fixture asks for the config");
    store.absorb(Frame::Success {
        id,
        result: json!({"permissions": {"tools": {}}}),
    });
    store
}

/// The button labelled `label` inside the row whose first label is `row`.
fn button_in_row(app: &App, row: &str, label: &str) -> Rect {
    let band = bounds(app, row);
    app.semantics_nodes()
        .into_iter()
        .filter(|node| node.label.as_deref() == Some(label))
        .filter(|node| node.bounds.y0 >= band.y0 && node.bounds.y0 <= band.y0 + 70.0)
        .map(|node| node.bounds)
        .max_by(|a, b| a.x1.total_cmp(&b.x1))
        .unwrap_or_else(|| panic!("the {row} row's {label} button"))
}

/// The settings dialog mounted over a shell, with its pages filled from
/// `store`.
fn settings(state: AppState) -> (App, Rc<AppState>) {
    state.settings_open.set(true);
    let (app, state) = mount(state, 1920.0, 1080.0, |state| {
        settings_modal(state).into_any()
    });
    (app, state)
}

#[test]
fn a_stepper_press_shows_the_value_it_wrote() {
    let state = AppState::new(store_with_options());
    state.settings_section.set(Section::Agents as usize);
    state.refresh_settings();
    let (mut app, _) = settings(state);

    let more = button_in_row(&app, "Compact at", "More");
    click(&mut app, more);
    let shown = app
        .semantics_nodes()
        .into_iter()
        .find(|node| node.role == smudge::core::semantics::Role::SpinButton)
        .and_then(|node| node.value)
        .unwrap_or_default();
    assert_eq!(shown, "85%", "the stepper still reads the old value");
}

#[test]
fn adding_a_rule_rebuilds_its_table_without_reopening_the_page() {
    for (add, rule, permissions) in [
        (
            "Add rule",
            "shell",
            json!({"tools": {"shell": {"default": "ask"}}}),
        ),
        (
            "Add command",
            "cargo test",
            json!({"commands": {"cargo test": "ask"}}),
        ),
    ] {
        adds_a_rule(add, rule, &permissions);
    }
}

/// Presses `add`, types `rule` and expects to see it once the config holds
/// `permissions`.
fn adds_a_rule(add: &str, rule: &str, permissions: &serde_json::Value) {
    let state = AppState::new(store_with_rules());
    state.settings_section.set(Section::Permissions as usize);
    state.refresh_settings();
    let (mut app, state) = settings(state);

    let add = bounds(&app, add);
    click(&mut app, add);
    let field = app
        .semantics_nodes()
        .into_iter()
        .find(|node| {
            matches!(
                node.role,
                smudge::core::semantics::Role::TextInput
                    | smudge::core::semantics::Role::MultilineTextInput
            )
        })
        .expect("the rule field opens");
    click(&mut app, field.bounds);
    app.handle_event(InputEvent::ImeCommit {
        text: rule.to_owned(),
    });
    app.handle_event(InputEvent::Key(KeyEvent {
        key: Key::Enter,
        pressed: true,
        repeat: false,
        modifiers: Modifiers::default(),
        text: None,
    }));
    settle(&mut app);

    let pending = state.store.borrow_mut().take_outgoing();
    let write_id = pending
        .iter()
        .find_map(|frame| match frame {
            Frame::Request { id, method, .. } if method == "_kage/config/set" => Some(id.clone()),
            _ => None,
        })
        .unwrap_or_else(|| panic!("no config write: {pending:?}"));
    state.store.borrow_mut().absorb(Frame::Success {
        id: write_id,
        result: json!({"permissions": permissions}),
    });
    state.refresh_settings();
    settle(&mut app);

    let labels: Vec<String> = app
        .semantics_nodes()
        .into_iter()
        .filter_map(|node| node.label.clone().or(node.value.clone()))
        .collect();
    assert!(
        labels.iter().any(|text| text == rule),
        "the new rule is invisible until the page is reopened: {labels:?}"
    );
}

#[test]
fn restoring_an_archived_session_clears_its_row() {
    let mut store = Store::new("/workspace/home", false);
    store.update_prefs(|prefs| {
        prefs.archived.insert("s1".to_owned());
    });
    let state = AppState::new(store);
    state.settings_section.set(Section::Archived as usize);
    let (mut app, state) = settings(state);

    let restore = bounds(&app, "Restore");
    click(&mut app, restore);
    // A preference write wakes the engine tick the pump bumps.
    state
        .engine_tick
        .update(|tick| *tick = tick.wrapping_add(1));
    settle(&mut app);

    let labels: Vec<String> = app
        .semantics_nodes()
        .into_iter()
        .filter_map(|node| node.label.clone().or(node.value.clone()))
        .collect();
    assert!(
        !labels.iter().any(|text| text == "Restore"),
        "the restored session is still listed: {labels:?}"
    );
}

/// Types `text` into the field whose hint is `placeholder`.
fn fill(app: &mut App, placeholder: &str, text: &str) {
    let field = bounds(app, placeholder);
    click(app, field);
    app.handle_event(InputEvent::ImeCommit {
        text: text.to_owned(),
    });
    settle(app);
}

#[test]
fn saving_a_provider_closes_the_form_once_the_write_lands() {
    let state = AppState::new(store_with_options());
    state.settings_section.set(Section::Providers as usize);
    state.refresh_settings();
    let (mut app, state) = settings(state);

    let add = bounds(&app, "Add provider");
    click(&mut app, add);
    let custom = bounds(&app, "Custom");
    click(&mut app, custom);
    for (field, text) in [
        ("https://", "http://lab:8080"),
        ("provider-name", "lab"),
        ("id | name | context", "small"),
    ] {
        fill(&mut app, field, text);
    }

    let save = bounds(&app, "Save");
    click(&mut app, save);
    let pending = state.store.borrow_mut().take_outgoing();
    let write_id = pending
        .iter()
        .find_map(|frame| match frame {
            Frame::Request { id, method, .. } if method == "_kage/config/set" => Some(id.clone()),
            _ => None,
        })
        .unwrap_or_else(|| panic!("no config write: {pending:?}"));
    let labels: Vec<String> = app
        .semantics_nodes()
        .into_iter()
        .filter_map(|node| node.label.clone().or(node.value.clone()))
        .collect();
    assert!(
        labels.iter().any(|text| text == "Save"),
        "the form closed before the engine answered: {labels:?}"
    );

    state.store.borrow_mut().absorb(Frame::Success {
        id: write_id,
        result: json!({"providers": {"custom": {"lab": {"base_url": "http://lab:8080", "api_key_env": "LAB_KEY"}}}}),
    });
    state.refresh_settings();
    settle(&mut app);

    let labels: Vec<String> = app
        .semantics_nodes()
        .into_iter()
        .filter_map(|node| node.label.clone().or(node.value.clone()))
        .collect();
    assert!(
        !labels.iter().any(|text| text == "Save"),
        "the saved form stayed open: {labels:?}"
    );
    assert!(
        labels.iter().any(|text| text == "Add provider"),
        "the provider list did not return: {labels:?}"
    );
}

#[test]
fn saving_an_mcp_server_closes_the_form_once_the_write_lands() {
    let state = AppState::new(store_with_rules());
    state.settings_section.set(Section::Mcp as usize);
    state.refresh_settings();
    let (mut app, state) = settings(state);

    let add = bounds(&app, "Add server");
    click(&mut app, add);
    for (field, text) in [("server-name", "lab"), ("command", "lab-server")] {
        fill(&mut app, field, text);
    }

    let save = bounds(&app, "Save");
    click(&mut app, save);
    let pending = state.store.borrow_mut().take_outgoing();
    let write_id = pending
        .iter()
        .find_map(|frame| match frame {
            Frame::Request { id, method, .. } if method == "_kage/config/set" => Some(id.clone()),
            _ => None,
        })
        .unwrap_or_else(|| panic!("no config write: {pending:?}"));
    let labels: Vec<String> = app
        .semantics_nodes()
        .into_iter()
        .filter_map(|node| node.label.clone().or(node.value.clone()))
        .collect();
    assert!(
        labels.iter().any(|text| text == "Save"),
        "the form closed before the engine answered: {labels:?}"
    );

    state.store.borrow_mut().absorb(Frame::Success {
        id: write_id,
        result: json!({"mcp": {"servers": {"lab": {"command": "lab-server"}}}}),
    });
    state.refresh_settings();
    settle(&mut app);

    let labels: Vec<String> = app
        .semantics_nodes()
        .into_iter()
        .filter_map(|node| node.label.clone().or(node.value.clone()))
        .collect();
    assert!(
        !labels.iter().any(|text| text == "Save"),
        "the saved form stayed open: {labels:?}"
    );
    assert!(
        labels.iter().any(|text| text == "lab"),
        "the server list did not return: {labels:?}"
    );
}

#[test]
fn the_updates_card_keeps_its_hint_readable_on_a_narrow_window() {
    let state = AppState::new(Store::empty());
    state.settings_open.set(true);
    state.settings_section.set(Section::About as usize);
    let (app, _) = mount(state, 700.0, 640.0, |state| {
        settings_modal(state).into_any()
    });
    let hint = bounds(&app, "The public releases, checked at most once a day");
    let releases = bounds(&app, "Releases");
    assert!(
        hint.y1 - hint.y0 < 24.0,
        "the hint wraps to one word a line: {hint:?}"
    );
    assert!(
        releases.y0 >= hint.y1,
        "the buttons sit below the hint, not beside it: {hint:?} {releases:?}"
    );
    assert!(
        releases.x1 <= 700.0,
        "the buttons stay in the window: {releases:?}"
    );
}

#[test]
fn a_narrow_window_keeps_every_engine_option_within_reach() {
    let size = Size::new(420.0, 800.0);
    let state = AppState::new(store_with_options());
    state.refresh_settings();
    state.settings_open.set(true);
    state.settings_section.set(Section::Agents as usize);
    let (mut app, _) = mount(state, size.width, size.height, |state| {
        settings_modal(state).into_any()
    });
    app.set_window_state(WindowState::default().with_size(size));
    settle(&mut app);

    let card = bounds(&app, "Settings");
    let steps: Vec<Rect> = app
        .semantics_nodes()
        .into_iter()
        .filter(|node| matches!(node.label.as_deref(), Some("More" | "Less")))
        .map(|node| node.bounds)
        .collect();
    assert_eq!(steps.len(), 4);
    for step in steps {
        assert!(
            step.x0 > card.x0 && step.x1 < card.x1,
            "{step:?} in {card:?}"
        );
    }
    let section = bounds(&app, "Archived Sessions");
    click(&mut app, section);
    bounds(
        &app,
        "Nothing archived. Archive a session from its \u{2026} menu.",
    );
}
