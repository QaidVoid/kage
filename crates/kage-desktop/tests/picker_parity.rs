//! Headless parity checks for the pickers, the command palette and the
//! dialogs: the reference's card widths, row heights and the keys and
//! clicks each surface answers.
//!
//! The bounds pin what the egui pickers drew, so a styling drift fails
//! here. The behavior checks keep every picker usable: typing narrows,
//! the arrows step, Enter picks, Escape closes and a click selects.

use std::cell::RefMut;
use std::rc::Rc;

use kage_client::Frame;
use kage_desktop::store::Store;
use kage_desktop::transport::Event;
use kage_desktop::ui::bridge::AppState;
use kage_desktop::ui::dialogs::{goal_dialog, rewind_dialog, swarm_dialog};
use kage_desktop::ui::palette::palette;
use kage_desktop::ui::pickers::{PICKER_MODE, PICKER_MODEL, PICKER_PLUS};
use kage_desktop::ui::root_view;
use kage_desktop::ui::theme::theme_for;
use serde_json::json;
use smudge::core::app::{App, AppConfig, RepaintMode};
use smudge::core::geometry::{Color, Point, Rect, Size};
use smudge::core::input::{InputEvent, Key, KeyEvent, Modifiers, PointerButton};
use smudge::core::semantics::Role;
use smudge::prelude::*;

/// The card width the egui command palette drew.
const PALETTE_W: f32 = 620.0;
/// The card width the egui mode picker drew.
const MODE_W: f32 = 440.0;
/// The card width the egui model picker drew.
const MODEL_W: f32 = 380.0;
/// The card width the egui plus menu drew.
const PLUS_W: f32 = 440.0;
/// The goal dialog card's width.
const GOAL_W: f32 = 480.0;
/// The swarm confirmation card's width.
const SWARM_W: f32 = 460.0;
/// The rewind confirmation card's width.
const REWIND_W: f32 = 560.0;
/// A permission mode row's height, as the egui row drew it.
const MODE_ROW_H: f32 = 53.6;
/// A model row's height.
const MODEL_ROW_H: f32 = 50.0;
/// A plus row's height.
const PLUS_ROW_H: f32 = 52.0;
/// A palette row's height without a detail line.
const PALETTE_ROW_H: f32 = 35.0;
/// A dialog footer button's height.
const FOOT_BUTTON_H: f32 = 26.0;

/// A store whose session advertises the mode and model options.
fn configured_store() -> Store {
    let mut store = Store::empty();
    store.new_session();
    let request = store
        .take_outgoing()
        .into_iter()
        .find_map(|frame| match frame {
            Frame::Request { id, method, .. } if method == "session/new" => Some(id),
            _ => None,
        });
    store.absorb(Frame::Success {
        id: request.expect("the fixture opens a session"),
        result: json!({
            "sessionId": "test",
            "configOptions": [
                {
                    "id": "mode", "name": "Mode", "type": "select", "currentValue": "accept-edits",
                    "options": [
                        {"value": "ask", "name": "Ask First"},
                        {"value": "accept-edits", "name": "Accept Edits"},
                        {"value": "plan", "name": "Plan"},
                        {"value": "dont-ask", "name": "Don't Ask"},
                        {"value": "bypass", "name": "Bypass Permissions"}
                    ]
                },
                {
                    "id": "model", "name": "Model", "type": "select", "currentValue": "a",
                    "options": [
                        {"value": "a", "name": "Alpha"},
                        {"value": "b", "name": "Beta"}
                    ]
                }
            ]
        }),
    });
    assert_eq!(store.active_id(), Some("test"));
    store
}

/// Mounts `view` over `state` in a headless frame of `width` by `height`.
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
            clear_color: Color::rgb(15, 14, 19).into(),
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

/// The full shell, the way the pickers mount over the composer.
fn shell(width: f32, height: f32) -> (App, Rc<AppState>) {
    let state = AppState::new(configured_store());
    mount(state, width, height, |state| root_view(state).into_any())
}

fn settle(app: &mut App) {
    for _ in 0..5 {
        app.frame();
    }
}

/// The bounds of the biggest node named `text`, which is the surface
/// itself rather than a text label inside it.
fn surface_bounds(app: &App, text: &str) -> Rect {
    app.semantics_nodes()
        .into_iter()
        .filter(|node| node.label.as_deref() == Some(text) || node.value.as_deref() == Some(text))
        .map(|node| (node.bounds.width() * node.bounds.height(), node.bounds))
        .max_by(|a, b| a.0.total_cmp(&b.0))
        .map(|(_, bounds)| bounds)
        .unwrap_or_else(|| panic!("missing {text:?}"))
}

fn bounds(app: &App, text: &str) -> Rect {
    app.semantics_nodes()
        .into_iter()
        .find(|node| node.label.as_deref() == Some(text) || node.value.as_deref() == Some(text))
        .unwrap_or_else(|| panic!("missing {text:?}"))
        .bounds
}

fn press(app: &mut App, key: Key) {
    app.handle_event(InputEvent::Key(KeyEvent {
        key,
        pressed: true,
        repeat: false,
        modifiers: Modifiers::default(),
        text: None,
    }));
    app.frame();
}

fn type_key(app: &mut App, text: &str) {
    for character in text.chars() {
        press(app, Key::Character(character.to_string()));
    }
}

fn click(app: &mut App, rect: Rect) {
    let position = Point {
        x: (rect.x0 + rect.x1) / 2.0,
        y: (rect.y0 + rect.y1) / 2.0,
    };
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

fn outgoing_contains(mut store: RefMut<'_, Store>, needle: impl Fn(&Frame) -> bool + Copy) -> bool {
    store.take_outgoing().iter().any(needle)
}

#[test]
fn the_palette_card_keeps_the_reference_bounds() {
    let state = AppState::new(Store::empty());
    state.palette_open.set(true);
    let (app, _) = mount(state, 1280.0, 800.0, |state| palette(state).into_any());
    let card = surface_bounds(&app, "Command palette");
    assert!((card.width() - PALETTE_W).abs() < 1.0, "{card:?}");
    assert!(card.height() <= 520.0, "{card:?}");
    assert!(
        (card.y0 - 800.0 * 0.12).abs() < 3.0,
        "the card hangs near the top: {card:?}"
    );
    // A command row: 35px tall, its section label 15px in from the card.
    let row = surface_bounds(&app, "Toggle sidebar");
    assert!((row.height() - PALETTE_ROW_H).abs() < 1.0, "{row:?}");
    let section = bounds(&app, "COMMANDS");
    assert!((section.x0 - card.x0 - 21.0).abs() < 2.0, "{section:?}");
    // A footer key cap and its word stay inside the 34px footer.
    let word = bounds(&app, "move");
    assert!(word.y1 <= card.y1, "{word:?}");
}

#[test]
fn the_palette_narrows_runs_and_closes_from_the_keyboard() {
    let state = AppState::new(Store::empty());
    state.palette_open.set(true);
    let (mut app, state) = mount(state, 1280.0, 800.0, |state| palette(state).into_any());
    type_key(&mut app, "th");
    let nodes = app.semantics_nodes();
    assert!(
        nodes
            .iter()
            .any(|node| node.label.as_deref() == Some("Change theme")),
        "the query did not narrow to the theme row"
    );
    assert!(
        !nodes
            .iter()
            .any(|node| node.label.as_deref() == Some("Toggle sidebar")),
        "the query left unrelated rows mounted"
    );
    press(&mut app, Key::Enter);
    assert!(!state.palette_open.get(), "Enter did not run the row");
    assert!(state.settings_open.get(), "the theme row opens settings");
    assert_eq!(state.settings_section.get(), 0);

    state.palette_open.set(true);
    settle(&mut app);
    press(&mut app, Key::ArrowUp);
    press(&mut app, Key::Enter);
    // ArrowUp from the first row wraps to the last: Change theme.
    assert!(state.settings_open.get());
    assert_eq!(state.settings_section.get(), 0);

    state.palette_open.set(true);
    settle(&mut app);
    press(&mut app, Key::Escape);
    assert!(
        !state.palette_open.get(),
        "Escape did not close the palette"
    );
}

#[test]
fn the_palette_shows_an_empty_note_and_a_click_runs_a_row() {
    let state = AppState::new(Store::empty());
    state.palette_open.set(true);
    state.palette_query.set("zzzz".to_owned());
    let (app, _) = mount(state, 1280.0, 800.0, |state| palette(state).into_any());
    assert!(
        app.semantics_nodes().iter().any(|node| {
            node.label.as_deref() == Some("Nothing matches")
                || node.value.as_deref() == Some("Nothing matches")
        }),
        "the empty note is missing"
    );

    let state = AppState::new(Store::empty());
    let sidebar_before = state.sidebar_open.get();
    state.palette_open.set(true);
    let (mut app, state) = mount(state, 1280.0, 800.0, |state| palette(state).into_any());
    let rect = surface_bounds(&app, "Toggle sidebar");
    click(&mut app, rect);
    assert!(
        !state.palette_open.get(),
        "the click did not close the palette"
    );
    assert_ne!(
        state.sidebar_open.get(),
        sidebar_before,
        "the click did not run the row"
    );
}

#[test]
fn the_mode_picker_keeps_the_reference_bounds_and_keys() {
    let (mut app, state) = shell(1100.0, 760.0);
    state.picker_open.set(Some(PICKER_MODE));
    settle(&mut app);
    let card = surface_bounds(&app, "Permission mode");
    assert!((card.width() - MODE_W).abs() < 1.0, "{card:?}");
    let row = surface_bounds(&app, "Accept Edits");
    assert!((row.height() - MODE_ROW_H).abs() < 1.0, "{row:?}");
    // A query that matches nothing leaves the empty note up.
    state.picker_query.set("zzz".to_owned());
    settle(&mut app);
    bounds(&app, "No modes match");
    state.picker_query.set(String::new());
    settle(&mut app);

    // Typing narrows the rows without dropping the field's keyboard.
    type_key(&mut app, "ask first");
    let nodes = app.semantics_nodes();
    assert!(
        !nodes
            .iter()
            .any(|node| node.label.as_deref() == Some("Accept Edits")),
        "the query left Accept Edits mounted"
    );
    press(&mut app, Key::Enter);
    assert_eq!(state.picker_open.get(), None, "Enter did not close");
    let frames = state.store.borrow_mut().take_outgoing();
    for frame in &frames {
        println!("narrow frame={frame:?}");
    }
    assert!(
        frames.iter().any(|frame| matches!(frame,
            Frame::Request { method, params, .. }
            if method == "session/set_config_option" && params["value"] == "ask")),
        "Enter did not apply the narrowed mode"
    );

    // The arrows step from the active mode and clamp at the last row.
    state.picker_open.set(Some(PICKER_MODE));
    settle(&mut app);
    for _ in 0..5 {
        press(&mut app, Key::ArrowDown);
    }
    press(&mut app, Key::Enter);
    assert!(
        outgoing_contains(state.store.borrow_mut(), |frame| matches!(frame,
            Frame::Request { method, params, .. }
            if method == "session/set_config_option" && params["value"] == "bypass")),
        "the arrows did not reach the last row"
    );

    state.picker_open.set(Some(PICKER_MODE));
    settle(&mut app);
    press(&mut app, Key::Escape);
    assert_eq!(state.picker_open.get(), None, "Escape did not close");
}

#[test]
fn the_mode_picker_click_applies_the_clicked_row() {
    let (mut app, state) = shell(1100.0, 760.0);
    state.picker_open.set(Some(PICKER_MODE));
    settle(&mut app);
    let rect = surface_bounds(&app, "Bypass Permissions");
    click(&mut app, rect);
    assert_eq!(state.picker_open.get(), None, "the click did not close");
    assert!(
        outgoing_contains(state.store.borrow_mut(), |frame| matches!(frame,
            Frame::Request { method, params, .. }
            if method == "session/set_config_option" && params["value"] == "bypass")),
        "the click did not apply the mode"
    );
}

#[test]
fn the_model_picker_keeps_the_reference_bounds_and_keys() {
    let (mut app, state) = shell(1100.0, 760.0);
    state.picker_open.set(Some(PICKER_MODEL));
    settle(&mut app);
    let card = surface_bounds(&app, "Models");
    assert!((card.width() - MODEL_W).abs() < 1.0, "{card:?}");
    let row = surface_bounds(&app, "Alpha");
    assert!((row.height() - MODEL_ROW_H).abs() < 1.0, "{row:?}");

    type_key(&mut app, "bet");
    let nodes = app.semantics_nodes();
    assert!(
        !nodes
            .iter()
            .any(|node| node.label.as_deref() == Some("Alpha")),
        "the query left Alpha mounted"
    );
    press(&mut app, Key::Enter);
    assert!(
        outgoing_contains(state.store.borrow_mut(), |frame| matches!(frame,
            Frame::Request { method, params, .. }
            if method == "session/set_config_option" && params["value"] == "b")),
        "Enter did not pick the narrowed model"
    );

    state.picker_open.set(Some(PICKER_MODEL));
    settle(&mut app);
    press(&mut app, Key::ArrowDown);
    press(&mut app, Key::Enter);
    assert!(
        outgoing_contains(state.store.borrow_mut(), |frame| matches!(frame,
            Frame::Request { method, params, .. }
            if method == "session/set_config_option" && params["value"] == "b")),
        "the arrows did not step the highlight"
    );

    state.picker_open.set(Some(PICKER_MODEL));
    settle(&mut app);
    let rect = bounds(&app, "Star Beta");
    click(&mut app, rect);
    settle(&mut app);
    assert!(
        state
            .store
            .borrow()
            .prefs()
            .starred_models
            .iter()
            .any(|star| star == "b"),
        "the star click did not stick"
    );
}

#[test]
fn the_plus_menu_keeps_the_reference_bounds_and_toggles_plan() {
    let (mut app, state) = shell(1100.0, 760.0);
    state.picker_open.set(Some(PICKER_PLUS));
    settle(&mut app);
    let card = surface_bounds(&app, "Attach");
    assert!((card.width() - PLUS_W).abs() < 1.0, "{card:?}");
    let row = surface_bounds(&app, "Files");
    assert!((row.height() - PLUS_ROW_H).abs() < 1.0, "{row:?}");
    assert!(
        app.semantics_nodes().iter().any(
            |node| node.value.as_deref() == Some("off") || node.label.as_deref() == Some("off")
        ),
        "the mode toggles show no off chip"
    );

    let rect = surface_bounds(&app, "Plan");
    click(&mut app, rect);
    assert_eq!(state.picker_open.get(), None, "the click did not close");
    assert!(
        state.store.borrow().plan_on(),
        "the click did not turn plan on"
    );

    state.picker_open.set(Some(PICKER_PLUS));
    settle(&mut app);
    let rect = surface_bounds(&app, "Mention");
    click(&mut app, rect);
    settle(&mut app);
    assert!(
        state.composer_text.get().to_string().ends_with('@'),
        "the mention row did not seed the draft"
    );
}

#[test]
fn the_goal_dialog_keeps_the_reference_bounds_and_commits() {
    let state = AppState::new(configured_store());
    state.goal_dialog_open.set(true);
    let (mut app, state) = mount(state, 900.0, 600.0, |state| goal_dialog(state).into_any());
    let card = surface_bounds(&app, "Set a goal");
    assert!((card.width() - GOAL_W).abs() < 1.0, "{card:?}");
    let cancel = surface_bounds(&app, "Cancel");
    assert!((cancel.height() - FOOT_BUTTON_H).abs() < 1.0, "{cancel:?}");

    type_key(&mut app, "ship it");
    press(&mut app, Key::Enter);
    assert!(!state.goal_dialog_open.get(), "Enter did not close");
    assert!(
        outgoing_contains(state.store.borrow_mut(), |frame| matches!(frame,
            Frame::Request { method, params, .. }
            if method == "session/set_config_option" && params["value"] == "ship it")),
        "Enter did not save the goal"
    );

    state.goal_dialog_open.set(true);
    settle(&mut app);
    press(&mut app, Key::Escape);
    assert!(!state.goal_dialog_open.get(), "Escape did not close");

    state.goal_dialog_open.set(true);
    settle(&mut app);
    let cancel = surface_bounds(&app, "Cancel");
    click(&mut app, cancel);
    assert!(!state.goal_dialog_open.get(), "Cancel did not close");
}

#[test]
fn enter_takes_the_highlighted_button_of_the_swarm_dialog() {
    let state = AppState::new(configured_store());
    state.swarm_dialog_open.set(true);
    let (mut app, state) = mount(state, 900.0, 600.0, |state| swarm_dialog(state).into_any());
    press(&mut app, Key::Enter);
    assert!(!state.swarm_dialog_open.get());
    let sent = state.store.borrow_mut().take_outgoing();
    assert!(sent.iter().any(|frame| {
        matches!(frame, Frame::Request { method, params, .. }
            if method == "session/set_config_option" && params["value"] == "on")
    }));
}

#[test]
fn the_swarm_and_rewind_dialogs_keep_the_reference_widths() {
    let state = AppState::new(configured_store());
    state.swarm_dialog_open.set(true);
    let (mut app, state) = mount(state, 900.0, 600.0, |state| swarm_dialog(state).into_any());
    let card = surface_bounds(&app, "Enable swarm mode?");
    assert!((card.width() - SWARM_W).abs() < 1.0, "{card:?}");
    let cancel = bounds(&app, "Cancel");
    click(&mut app, cancel);
    assert!(!state.swarm_dialog_open.get());

    let mut store = configured_store();
    store.absorb(Frame::Notification {
        method: "session/update".to_owned(),
        params: json!({"sessionId": "test", "update": {
            "sessionUpdate": "user_message_chunk", "content": {"type": "text", "text": "Change the files"},
        }}),
    });
    store.absorb(Frame::Notification {
        method: "session/update".to_owned(),
        params: json!({"sessionId": "test", "update": {
            "sessionUpdate": "tool_call", "toolCallId": "c1", "title": "edit", "kind": "edit", "status": "completed",
            "content": [{"type": "diff", "path": "src/file.rs", "oldText": "a\n", "newText": "b\n"}],
        }}),
    });
    let state = AppState::new(store);
    state.rewind_dialog_open.set(true);
    let (mut app, state) = mount(state, 900.0, 700.0, |state| rewind_dialog(state).into_any());
    let card = surface_bounds(&app, "Rewind to this message?");
    assert!((card.width() - REWIND_W).abs() < 1.0, "{card:?}");
    let named = |text: &str| {
        app.semantics_nodes()
            .iter()
            .any(|node| node.label.as_deref() == Some(text) || node.value.as_deref() == Some(text))
    };
    assert!(named("1 turn"), "the rewind chips are missing");
    assert!(named("src/file.rs"), "the changed file is missing");
    let cancel = bounds(&app, "Cancel");
    click(&mut app, cancel);
    assert!(!state.rewind_dialog_open.get());
}

#[test]
fn the_rewind_dialog_offers_the_files_the_host_can_put_back() {
    let mut store = configured_store();
    store.absorb(Frame::Notification {
        method: "session/update".to_owned(),
        params: json!({"sessionId": "test", "update": {
            "sessionUpdate": "user_message_chunk", "content": {"type": "text", "text": "Run the script"},
        }}),
    });
    store.take_outgoing();
    store.ask_rewind(0);
    let asked = store.take_outgoing();
    let Some(Frame::Request { id, .. }) = asked.first() else {
        panic!("the host is asked for the files: {asked:?}");
    };
    let answer = |id: &kage_client::RequestId, result| {
        Event::Frame(Frame::Success {
            id: id.clone(),
            result,
        })
    };
    let listed = answer(
        id,
        json!({"prompts": [{
            "at": "1", "prompt": [{"type": "text", "text": "Run the script"}], "files": ["out/report.csv"],
        }]}),
    );
    let state = AppState::new(store);
    state.rewind_dialog_open.set(true);
    let (mut app, state) = mount(state, 900.0, 700.0, |state| rewind_dialog(state).into_any());
    state.apply_event(&listed);
    settle(&mut app);
    bounds(&app, "out/report.csv");
    bounds(&app, "Conversation Only");
    bounds(&app, "Files Only");
    let both = bounds(&app, "Conversation and Files");
    click(&mut app, both);
    assert!(!state.rewind_dialog_open.get());

    let sent = state.store.borrow_mut().take_outgoing();
    let Some(Frame::Request { id, params, .. }) = sent.first() else {
        panic!("the rewind is asked for: {sent:?}");
    };
    assert_eq!(params["what"], "both");
    state.apply_event(&answer(id, json!({"changed": ["out/report.csv"]})));
    settle(&mut app);
    assert!(
        state.rewind_dialog_open.get(),
        "it asks about the changed file"
    );
    bounds(&app, "Overwrite These Changes");
    bounds(&app, "Keep These Changes");
}

#[test]
fn the_permission_row_reports_its_button_role() {
    let (mut app, state) = shell(1100.0, 760.0);
    state.picker_open.set(Some(PICKER_MODE));
    settle(&mut app);
    let row = app
        .semantics_nodes()
        .into_iter()
        .find(|node| node.role == Role::Button && node.label.as_deref() == Some("Accept Edits"))
        .expect("the mode row is not a button");
    assert!(row.bounds.height() > 40.0, "{:?}", row.bounds);
}
