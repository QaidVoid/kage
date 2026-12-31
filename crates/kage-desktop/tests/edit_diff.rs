//! Headless checks of the change of an edit: what it shows from the data a
//! call carries, at a narrow and a wide size, and how the keyboard moves
//! through it.

use kage_client::wire::{ToolCallStatus, ToolCallUpdate, ToolKind};
use kage_client::{PermissionAsk, RequestId, ToolCallItem};
use kage_core::diff::{EditDiff, hunks_between};
use kage_desktop::ui::edit_diff::{
    Changes, SPLIT_WIDTH, ask_change, call_change, change_view, has_change,
};
use kage_desktop::ui::theme::theme_for;
use serde_json::{Value, json};
use smudge::core::app::{App, AppConfig, RepaintMode};
use smudge::core::input::{InputEvent, Key, KeyEvent, Modifiers};
use smudge::core::semantics::Role;
use smudge::prelude::*;

const HEIGHT: f32 = 400.0;
const MAX_HEIGHT: f32 = 320.0;
const NARROW: f32 = 700.0;

fn file(lines: usize) -> String {
    (1..=lines).fold(String::new(), |text, n| text + &format!("line {n}\n"))
}

fn between(old: &str, new: &str) -> EditDiff {
    EditDiff::from_hunks(hunks_between(old, new))
}

fn edit_call(input: Value, output: Option<Value>) -> ToolCallItem {
    ToolCallItem {
        tool_call_id: "call".to_owned(),
        title: "edit".to_owned(),
        name: None,
        locations: None,
        kind: ToolKind::Edit,
        status: ToolCallStatus::Completed,
        input: Some(input),
        swarm: None,
        content: Vec::new(),
        raw_output: output,
        took_ms: None,
    }
}

fn mount(diff: EditDiff, width: f32) -> App {
    TextSystem::bundled_only().install();
    let mut app = App::new(
        AppConfig {
            viewport: Size::new(width, HEIGHT),
            scale: 1.0,
            clear_color: Color::WHITE.into(),
            repaint: RepaintMode::Damage,
        },
        move || {
            let page = RwSignal::new((String::new(), 0));
            change_view(
                Changes::of_file(diff, "src/main.rs"),
                MAX_HEIGHT,
                "call",
                &page,
            )
        },
    );
    theme_for(true).install(&mut app);
    settle(&mut app);
    app
}

fn settle(app: &mut App) {
    for _ in 0..5 {
        app.frame();
    }
}

fn rows(app: &App) -> Vec<String> {
    let nodes = app.semantics_nodes().into_iter();
    nodes
        .filter(|node| node.role == Role::Group)
        .filter_map(|node| node.label)
        .filter(|name| name.starts_with("Line") || name.contains(" line"))
        .collect()
}

fn shows(app: &App, text: &str) -> bool {
    let mut nodes = app.semantics_nodes().into_iter();
    nodes.any(|node| node.value.as_deref() == Some(text))
}

fn press(app: &mut App, key: Key) {
    app.handle_event(InputEvent::Key(KeyEvent {
        key,
        pressed: true,
        repeat: false,
        modifiers: Modifiers::default(),
        text: None,
    }));
    settle(app);
}

#[test]
fn an_edit_shows_the_line_numbers_its_result_reports() {
    let old = file(20);
    let new = old.replace("line 12\n", "twelve\n");
    let result = json!({"diff": between(&old, &new).unified("a.txt")});
    let input = json!({"path": "a.txt", "old_str": "line 12", "new_str": "twelve"});
    let call = edit_call(input, Some(result));
    assert!(has_change(&call));
    let change = call_change(&call).unwrap();
    let app = mount(change, NARROW);
    assert_eq!(
        rows(&app),
        [
            "Line 9",
            "Line 10",
            "Line 11",
            "Removed line 12",
            "Added line 12",
            "Line 13",
            "Line 14",
            "Line 15"
        ]
    );
}

#[test]
fn an_edit_without_a_result_shows_its_texts_without_numbers() {
    let input = json!({"path": "a.txt", "changes": [{"old_str": "a\nb", "new_str": "a\nc"}]});
    let change = call_change(&edit_call(input, None)).unwrap();
    assert_eq!(
        rows(&mount(change, NARROW)),
        ["Line", "Removed line", "Added line"]
    );
}

#[test]
fn a_failed_edit_shows_no_change() {
    let mut call = edit_call(json!({"old_str": "a", "new_str": "b"}), None);
    call.status = ToolCallStatus::Failed;
    assert_eq!(call_change(&call), None);
}

#[test]
fn a_wide_diff_shows_both_sides_in_one_row() {
    let change = between("a\nb\n", "a\nc\n");
    assert_eq!(
        rows(&mount(change.clone(), SPLIT_WIDTH)),
        ["Line 1, Line 1", "Removed line 2, Added line 2"]
    );
    assert_eq!(rows(&mount(change, SPLIT_WIDTH - 1.0)).len(), 3);
}

#[test]
fn the_keyboard_scrolls_a_diff_and_turns_its_pages() {
    let mut app = mount(between("", &file(3000)), NARROW);
    assert!(shows(&app, "Lines 1 to 500 of 3,000"));
    assert!(rows(&app).len() < 60, "only the rows in view are mounted");

    press(&mut app, Key::Tab);
    press(&mut app, Key::End);
    assert!(rows(&app).contains(&"Added line 500".to_owned()));
    press(&mut app, Key::Home);
    assert!(rows(&app).contains(&"Added line 1".to_owned()));

    press(&mut app, Key::Tab);
    press(&mut app, Key::Tab);
    press(&mut app, Key::Enter);
    assert!(shows(&app, "Lines 501 to 1,000 of 3,000"));
    assert!(rows(&app).contains(&"Added line 501".to_owned()));
}

#[test]
fn an_ask_shows_the_change_to_the_file_the_host_sent() {
    let input = json!({"path": "a.txt", "old_str": "line 12", "new_str": "twelve"});
    let ask = |meta: Value| PermissionAsk {
        request_id: RequestId::Number(1),
        tool_call: serde_json::from_value::<ToolCallUpdate>(json!({
            "toolCallId": "call", "title": "edit", "rawInput": input, "_meta": meta,
        }))
        .unwrap(),
        options: Vec::new(),
        plan: None,
        question: None,
    };
    let old = file(20);
    let change = between(&old, &old.replace("line 12\n", "twelve\n"));
    let sent = ask(json!({"kage": {"diff": change.unified("a.txt")}}));
    assert_eq!(ask_change(&sent), Some(change));

    let without = ask_change(&ask(json!({}))).unwrap();
    assert_eq!((without.added, without.removed), (1, 1));
    assert_eq!(without.hunks[0].new_start, 0);
}

/// Release build, median of 15 first paints of an added file, measured over
/// five runs: 0.93 ms for 1,000 lines and 1.27 ms for 1,000,000 lines, a
/// ratio of 1.36. Only the larger one draws the buttons that turn pages.
#[test]
#[ignore = "a timing that only means something in a release build"]
fn the_first_paint_does_not_grow_with_the_diff() {
    let paint = |lines: usize| {
        let diff = between("", &file(lines));
        let mut times: Vec<_> = (0..15)
            .map(|_| {
                let diff = diff.clone();
                let start = std::time::Instant::now();
                let app = mount(diff, NARROW);
                let took = start.elapsed();
                assert!((10..60).contains(&rows(&app).len()));
                took
            })
            .collect();
        times.sort();
        times[7]
    };
    let (small, large) = (paint(1000), paint(1_000_000));
    println!("1,000 lines: {small:?}, 1,000,000 lines: {large:?}");
    assert!(large.as_secs_f64() <= small.as_secs_f64() * 1.5);
}
