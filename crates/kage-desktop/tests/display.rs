//! Headless checks of the native view of typed displays: its semantics tree
//! and the pixels the CPU renderer paints, in both themes and at a narrow
//! and a wide size.

use std::thread;
use std::time::Duration;

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use kage_client::display::encode;
use kage_client::wire::display::{Offer, VERSION};
use kage_client::wire::{ClientCapabilities, ClientMeta, KageClientCapabilities};
use kage_client::{Client, Frame, TranscriptItem};
use kage_core::ToolMedia;
use kage_core::display::{
    Body, Details, Display, Exit, Facts, FileDiff, Hunk, KeyValue, LineChange, ListItem, Target,
    Tone, TreeRow,
};
use kage_desktop::ui::display::display_view;
use kage_desktop::ui::kage_palette::roles;
use kage_desktop::ui::theme::theme_for;
use serde_json::{Value, json};
use smudge::core::app::{App, AppConfig, RepaintMode};
use smudge::core::input::InputEvent;
use smudge::core::semantics::{Role, SemanticsNode};
use smudge::prelude::*;
use smudge_cpu::CpuRenderer;

const NARROW: f32 = 340.0;
const WIDE: f32 = 840.0;
const HEIGHT: f32 = 640.0;

/// A 4 by 4 opaque red PNG of 75 bytes.
const PNG: &str = "iVBORw0KGgoAAAANSUhEUgAAAAQAAAAECAYAAACp8Z5+AAAAEklEQVR4nGM4ISf3HxkzkC4AAEG4IDH7NXtmAAAAAElFTkSuQmCC";

/// A mounted display with the surface it paints to.
struct Scene {
    app: App,
    renderer: CpuRenderer,
    width: f32,
    dark: bool,
}

impl Scene {
    fn new(display: &Display, dark: bool, width: f32) -> Self {
        TextSystem::bundled_only().install();
        let display = display.clone();
        let mut app = App::new(
            AppConfig {
                viewport: Size::new(width, HEIGHT),
                scale: 1.0,
                clear_color: Color::WHITE.into(),
                repaint: RepaintMode::Damage,
            },
            move || {
                column()
                    .width(pct(100.0))
                    .child(display_view(&display))
                    .into_any()
            },
        );
        theme_for(dark).install(&mut app);
        let mut scene = Self {
            app,
            renderer: CpuRenderer::new(width as u32, HEIGHT as u32),
            width,
            dark,
        };
        scene.settle();
        scene
    }

    fn settle(&mut self) {
        for _ in 0..4 {
            let frame = self.app.frame();
            self.renderer.render(&frame);
        }
    }

    /// Runs frames until a label starts with `text`, since an image loads on
    /// a worker.
    fn wait_for(&mut self, text: &str) {
        for _ in 0..400 {
            if self.texts().iter().any(|shown| shown.starts_with(text)) {
                self.settle();
                return;
            }
            thread::sleep(Duration::from_millis(5));
            self.settle();
        }
        panic!("missing {text:?} in {:?}", self.texts());
    }

    fn scroll(&mut self, position: Point, delta: Point) {
        self.app.handle_event(InputEvent::PointerMoved {
            pointer: smudge::core::input::Pointer::MOUSE,
            position,
        });
        self.app.handle_event(InputEvent::Wheel { delta });
        self.settle();
    }

    /// Turns the wheel until the end shows. Rows are measured as they come
    /// into view, so one turn may stop short of it.
    fn scroll_to_end(&mut self) {
        for _ in 0..10 {
            self.scroll(Point { x: 100.0, y: 100.0 }, Point { x: 0.0, y: 1.0e6 });
        }
    }

    fn nodes(&self) -> Vec<SemanticsNode> {
        self.app.semantics_nodes()
    }

    fn of(&self, role: Role) -> Vec<SemanticsNode> {
        let mut nodes = self.nodes();
        nodes.retain(|node| node.role == role);
        nodes
    }

    fn named(&self, role: Role, name: &str) -> SemanticsNode {
        self.of(role)
            .into_iter()
            .find(|node| node.label.as_deref() == Some(name))
            .unwrap_or_else(|| panic!("no {role:?} is named {name:?}"))
    }

    /// The label that shows exactly `text`.
    fn text(&self, text: &str) -> SemanticsNode {
        self.of(Role::Label)
            .into_iter()
            .find(|node| node.value.as_deref() == Some(text))
            .unwrap_or_else(|| panic!("missing {text:?} in {:?}", self.texts()))
    }

    /// The words of every label and heading, from top to bottom.
    fn texts(&self) -> Vec<String> {
        self.nodes()
            .into_iter()
            .filter_map(|node| match node.role {
                Role::Label => node.value,
                Role::Heading => node.label,
                _ => None,
            })
            .collect()
    }

    /// The words of every label inside `node`.
    fn texts_in(&self, node: &SemanticsNode) -> Vec<String> {
        let nodes = self.nodes();
        let mut open = vec![node];
        let mut texts = Vec::new();
        while let Some(node) = open.pop() {
            if node.role == Role::Label {
                texts.extend(node.value.clone());
            }
            for id in node.children.iter().rev() {
                open.extend(nodes.iter().find(|node| node.id == *id));
            }
        }
        texts
    }

    fn pixel(&self, x: f32, y: f32) -> [u8; 3] {
        let at = (y as usize * self.width as usize + x as usize) * 4;
        let pixels = self.renderer.pixels();
        [pixels[at], pixels[at + 1], pixels[at + 2]]
    }

    /// The color of the theme role `name` over the body of a display.
    fn over_body(&self, name: &str) -> [u8; 3] {
        let theme = if self.dark {
            "kage-shadow"
        } else {
            "kage-dawn"
        };
        let role = |name: &str| {
            let (_, color) = roles(theme)
                .iter()
                .find(|(role, _)| *role == name)
                .expect("the role is in the palette");
            *color
        };
        let (top, under) = (role(name), role("kage_deep"));
        let alpha = f32::from(top[3]) / 255.0;
        [0, 1, 2].map(|at| {
            let mixed = f32::from(top[at]) * alpha + f32::from(under[at]) * (1.0 - alpha);
            mixed.round() as u8
        })
    }

    /// Whether anything stands out from the pixel at the top left of `node`.
    fn has_ink(&self, node: &SemanticsNode) -> bool {
        let bounds = node.bounds;
        let ground = self.pixel(bounds.x0, bounds.y0);
        let (left, right) = (bounds.x0 as usize, bounds.x1 as usize);
        let (top, bottom) = (bounds.y0 as usize, bounds.y1 as usize);
        (top..bottom).any(|y| {
            (left..right.min(self.width as usize))
                .any(|x| distance(self.pixel(x as f32, y as f32), ground) > 60)
        })
    }
}

/// The largest difference between two colors on one channel.
fn distance(one: [u8; 3], other: [u8; 3]) -> u8 {
    let channels = one.iter().zip(other);
    channels
        .map(|(one, other)| one.abs_diff(other))
        .max()
        .unwrap_or(0)
}

fn display(text: &str, facts: Facts, body: Body) -> Display {
    Display {
        text: text.to_owned(),
        details: Some(Details { facts, body }),
    }
}

fn bare(text: &str, body: Body) -> Display {
    display(text, Facts::default(), body)
}

/// A result that is only text.
fn output(text: &str) -> Display {
    Display {
        text: text.to_owned(),
        details: None,
    }
}

/// A new file of one line.
fn added(text: &str) -> Body {
    Body::Diff {
        files: vec![FileDiff {
            path: "new.txt".to_owned(),
            old_path: None,
            hunks: vec![Hunk {
                old_start: 0,
                new_start: 1,
                lines: vec![kage_core::display::DiffLine {
                    change: LineChange::Added,
                    text: text.to_owned(),
                }],
            }],
        }],
    }
}

fn path(path: &str, line: Option<u32>) -> Target {
    Target::Path {
        path: path.to_owned(),
        line,
    }
}

fn strings(words: &[&str]) -> Vec<String> {
    words.iter().map(|word| (*word).to_owned()).collect()
}

fn item(text: &str, target: Option<Target>) -> ListItem {
    ListItem {
        text: text.to_owned(),
        target,
    }
}

fn branch(depth: u32, text: &str) -> TreeRow {
    TreeRow {
        depth,
        text: text.to_owned(),
        target: None,
    }
}

fn picture(data: &str) -> Display {
    let media = ToolMedia {
        mime: "image/png".to_owned(),
        data: data.to_owned(),
    };
    bare("A red square", Body::Image(media))
}

fn changes() -> Display {
    let line = |change, text: &str| kage_core::display::DiffLine {
        change,
        text: text.to_owned(),
    };
    bare(
        "changed",
        Body::Diff {
            files: vec![FileDiff {
                path: "new.rs".to_owned(),
                old_path: Some("old.rs".to_owned()),
                hunks: vec![Hunk {
                    old_start: 4,
                    new_start: 7,
                    lines: vec![
                        line(LineChange::Context, "same"),
                        line(LineChange::Removed, "gone"),
                        line(LineChange::Added, "fresh"),
                        line(LineChange::Context, "after"),
                    ],
                }],
            }],
        },
    )
}

fn command(output: &str) -> Display {
    display(
        output,
        Facts {
            exit: Some(Exit::Exited { code: 1 }),
            ..Facts::default()
        },
        Body::Run {
            command: "cargo test".to_owned(),
            cwd: Some("/work".to_owned()),
        },
    )
}

fn matches() -> Display {
    bare(
        "found",
        Body::List {
            items: vec![
                item("fn main() {", Some(path("src/main.rs", Some(3)))),
                item("notes.md", Some(path("notes.md", None))),
            ],
        },
    )
}

fn services() -> Display {
    bare(
        "services",
        Body::Table {
            columns: strings(&["Name", "State"]),
            rows: vec![strings(&["web", "up"]), strings(&["db", "down"])],
        },
    )
}

fn folders() -> Display {
    bare(
        "folders",
        Body::Tree {
            rows: vec![branch(0, "src"), branch(1, "ui"), branch(2, "mod.rs")],
        },
    )
}

fn settings() -> Display {
    bare(
        "settings",
        Body::KeyValue {
            entries: vec![
                KeyValue::new("agent", "explore"),
                KeyValue::new("report", "Two lines.\nCaf\u{e9} \u{3b1}."),
            ],
        },
    )
}

#[test]
fn every_kind_shows_its_words_in_both_themes_at_both_widths() {
    let cases: [(&str, Display, &[&str]); 8] = [
        (
            "Text",
            Display::prose("plain\n  words", Some("rust"), Facts::titled("Notes")),
            &["Notes", "rust", "plain\n  words"],
        ),
        ("Diff", changes(), &["old.rs -> new.rs", "gone", "fresh"]),
        (
            "Command",
            command("1 failed"),
            &["cargo test", "/work", "1 failed", "error: exit 1"],
        ),
        ("List", matches(), &["fn main() {", "src/main.rs:3"]),
        ("Table", services(), &["Name", "State", "db", "down"]),
        ("Tree", folders(), &["src", "ui", "mod.rs"]),
        ("Image", picture(PNG), &["A red square"]),
        (
            "Details",
            settings(),
            &["agent", "explore", "Two lines.\nCaf\u{e9} \u{3b1}."],
        ),
    ];
    for (kind, display, words) in cases {
        for dark in [true, false] {
            for width in [NARROW, WIDE] {
                let scene = Scene::new(&display, dark, width);
                let frame = scene.named(Role::Group, kind);
                assert!(frame.bounds.x1 <= width, "{kind} at {width}");
                let texts = scene.texts();
                for word in words {
                    assert!(texts.iter().any(|text| text == word), "{word:?}: {texts:?}");
                }
                for node in scene.nodes() {
                    assert!(!node.pressable, "{kind} has something to press");
                    if matches!(node.role, Role::Label | Role::Heading) {
                        assert!(node.bounds.x1 <= width + 0.5, "{node:?} at {width}");
                        assert!(scene.has_ink(&node), "{node:?} is blank, dark {dark}");
                    }
                }
            }
        }
    }
}

#[test]
fn facts_say_their_meaning_without_color() {
    let facts = Facts {
        target: Some(path("src/lib.rs", Some(7))),
        exit: Some(Exit::TimedOut),
        ..Facts::titled("Search")
    }
    .badge("partial", Tone::Warning)
    .badge("cached", Tone::Neutral)
    .badge("done", Tone::Success)
    .count("matches", 12);
    let scene = Scene::new(&Display::prose("x", Some("lua"), facts), true, NARROW);

    scene.named(Role::Heading, "Search");
    for (text, name) in [
        ("error: timed out", "Error"),
        ("! partial", "Warning"),
        ("cached", "Badge"),
        ("ok: done", "Success"),
        ("12 matches", "Count"),
        ("lua", "Language"),
        ("src/lib.rs:7", "Path"),
    ] {
        assert_eq!(scene.text(text).label.as_deref(), Some(name), "{text}");
    }
    assert_eq!(
        scene.text("error: timed out").description.as_deref(),
        Some("Exit status")
    );
}

#[test]
fn facts_keep_their_order_when_some_are_long() {
    let (badge, count) = ("A".repeat(81), "C".repeat(90));
    let facts = Facts::default()
        .badge(badge.as_str(), Tone::Neutral)
        .badge("B", Tone::Neutral)
        .count(count.as_str(), 1)
        .count("D", 2);
    let scene = Scene::new(&Display::prose("x", None, facts), true, NARROW);
    let long_count = format!("1 {count}");
    let expected = [badge.as_str(), "B", long_count.as_str(), "2 D", "x"];
    assert_eq!(scene.texts(), expected);
    for (text, name) in [
        (badge.as_str(), "Badge"),
        ("B", "Badge"),
        (long_count.as_str(), "Count"),
        ("2 D", "Count"),
    ] {
        assert_eq!(scene.text(text).label.as_deref(), Some(name), "{text}");
    }
    let tops: Vec<f32> = expected
        .iter()
        .map(|text| scene.text(text).bounds.y0)
        .collect();
    assert!(tops.is_sorted(), "{tops:?}");
}

#[test]
fn diff_lines_have_a_name_a_number_and_a_fill_for_their_change() {
    for dark in [true, false] {
        let scene = Scene::new(&changes(), dark, WIDE);
        scene.named(Role::Heading, "old.rs -> new.rs");
        for (name, words, fill) in [
            ("Line 7", ["  7  ", "same"], "kage_deep"),
            ("Removed line 5", ["  5 -", "gone"], "kage_diff_del_bg"),
            ("Added line 8", ["  8 +", "fresh"], "kage_diff_add_bg"),
            ("Line 9", ["  9  ", "after"], "kage_deep"),
        ] {
            let line = scene.named(Role::Group, name);
            assert_eq!(scene.texts_in(&line), words);
            let middle = f32::midpoint(line.bounds.y0, line.bounds.y1);
            let painted = scene.pixel(line.bounds.x1 - 30.0, middle);
            let expected = scene.over_body(fill);
            assert!(
                distance(painted, expected) <= 2,
                "{name}, dark {dark}: {painted:?} is not {expected:?}"
            );
        }
    }
}

#[test]
fn every_file_of_a_diff_has_its_title_even_without_changed_lines() {
    let Body::Diff { files: one } = added("fresh") else {
        unreachable!("the fixture is a diff");
    };
    let renamed = FileDiff {
        path: "b.txt".to_owned(),
        old_path: Some("a.txt".to_owned()),
        hunks: Vec::new(),
    };
    let files = vec![renamed.clone(), one[0].clone(), renamed];
    let scene = Scene::new(&bare("changed", Body::Diff { files }), true, WIDE);
    assert_eq!(
        scene.texts(),
        [
            "a.txt -> b.txt",
            "new.txt",
            "  1 +",
            "fresh",
            "a.txt -> b.txt"
        ]
    );
}

#[test]
fn a_command_names_its_parts_and_says_when_it_printed_nothing() {
    let scene = Scene::new(&command("1 failed"), true, NARROW);
    let line = scene.text("cargo test");
    assert_eq!(line.label.as_deref(), Some("Command"));
    let cwd = scene.text("/work");
    assert_eq!(cwd.label.as_deref(), Some("Working directory"));
    let output = scene.text("1 failed");
    assert!(line.bounds.y1 <= cwd.bounds.y0 && cwd.bounds.y1 <= output.bounds.y0);

    for (output, shown) in [("", "No output"), ("\n", "\n")] {
        let quiet = Scene::new(&command(output), true, NARROW);
        quiet.text("cargo test");
        quiet.text(shown);
    }
}

#[test]
fn a_list_item_shows_a_target_that_repeats_its_text_once() {
    let scene = Scene::new(&matches(), true, NARROW);
    assert_eq!(scene.of(Role::List)[0].set_size, Some(2));
    let items = scene.of(Role::ListItem);
    let positions: Vec<_> = items.iter().map(|item| item.position).collect();
    assert_eq!(positions, [Some(0), Some(1)]);
    assert_eq!(scene.texts_in(&items[0]), ["fn main() {", "src/main.rs:3"]);
    assert_eq!(scene.texts_in(&items[1]), ["notes.md"]);
    assert_eq!(scene.text("src/main.rs:3").label.as_deref(), Some("Path"));
}

#[test]
fn a_target_that_repeats_its_text_keeps_its_own_name() {
    let url = "https://example.invalid/page";
    let link = Target::Url {
        url: url.to_owned(),
    };
    for (text, target, name) in [
        ("notes.md", path("notes.md", None), "Path"),
        ("notes.md:3", path("notes.md", Some(3)), "Path"),
        (url, link, "Web address"),
    ] {
        let in_list = Body::List {
            items: vec![item(text, Some(target.clone()))],
        };
        let in_tree = Body::Tree {
            rows: vec![TreeRow {
                target: Some(target),
                ..branch(0, text)
            }],
        };
        for body in [in_list, in_tree] {
            let scene = Scene::new(&bare("x", body), true, NARROW);
            assert_eq!(scene.texts(), [text]);
            let label = scene.text(text);
            assert_eq!(label.label.as_deref(), Some(name));
            assert!(!label.pressable);
        }
    }
}

#[test]
fn table_cells_line_up_under_their_column() {
    for width in [NARROW, WIDE] {
        let scene = Scene::new(&services(), false, width);
        let table = scene.of(Role::Table).remove(0);
        assert_eq!((table.row_count, table.column_count), (Some(2), Some(2)));
        let headers = scene.of(Role::ColumnHeader);
        let cells = scene.of(Role::Cell);
        assert_eq!((headers.len(), cells.len()), (2, 4));
        for (cell, (row, column, text)) in
            cells
                .iter()
                .zip([(0, 0, "web"), (0, 1, "up"), (1, 0, "db"), (1, 1, "down")])
        {
            assert_eq!(
                (cell.row_index, cell.column_index),
                (Some(row), Some(column))
            );
            assert_eq!(scene.texts_in(cell), [text]);
            let header = &headers[column];
            assert_eq!(header.column_index, Some(column));
            assert!((cell.bounds.x0 - header.bounds.x0).abs() < 0.5);
            assert!((cell.bounds.x1 - header.bounds.x1).abs() < 0.5);
        }
        assert!(
            (headers[1].bounds.x1 - width).abs() < 3.0,
            "it fills {width}"
        );
    }
}

#[test]
fn a_table_wider_than_the_view_scrolls_sideways() {
    let names: Vec<String> = (0..8).map(|at| format!("a column named {at}")).collect();
    let table = Body::Table {
        rows: vec![names.iter().map(|name| format!("under {name}")).collect()],
        columns: names,
    };
    let mut scene = Scene::new(&bare("wide", table), true, NARROW);
    let last = "under a column named 7";
    assert!(scene.text(last).bounds.x0 > NARROW);
    let over = scene.text("under a column named 0").bounds;
    scene.scroll(
        Point {
            x: over.x0 + 2.0,
            y: over.y0 + 2.0,
        },
        Point {
            x: 10_000.0,
            y: 0.0,
        },
    );
    let shown = scene.text(last).bounds;
    assert!(shown.x0 > 0.0 && shown.x1 <= NARROW, "{shown:?}");
}

#[test]
fn a_table_with_too_many_columns_names_every_value() {
    let mut columns: Vec<String> = (0..20).map(|at| format!("c{at}")).collect();
    columns[1] = "long ".repeat(40);
    let rows = vec![
        (0..20).map(|at| format!("first {at}")).collect(),
        (0..20).map(|at| format!("second {at}")).collect(),
    ];
    let scene = Scene::new(&bare("many", Body::Table { columns, rows }), true, NARROW);
    let table = scene.of(Role::Table).remove(0);
    assert_eq!((table.row_count, table.column_count), (Some(2), Some(20)));
    scene.named(Role::Heading, "Row 2 of 2");
    assert!(
        scene
            .texts()
            .contains(&format!("Column 2: {}", "long ".repeat(40)))
    );
    let cells = scene.of(Role::Cell);
    assert_eq!(cells.len(), 40);
    let named = cells.iter().find(|cell| {
        cell.label.as_deref() == Some("Column 2")
            && (cell.row_index, cell.column_index) == (Some(1), Some(1))
    });
    let named = named.expect("the long name is given by its number");
    assert_eq!(scene.texts_in(named), ["Column 2", "second 1"]);
}

#[test]
fn a_row_of_named_values_holds_its_cells() {
    let table = Body::Table {
        columns: (0..17).map(|at| format!("c{at}")).collect(),
        rows: vec![(0..17).map(|at| format!("v{at}")).collect()],
    };
    let scene = Scene::new(&bare("wide", table), true, NARROW);
    let table = scene.of(Role::Table).remove(0);
    assert_eq!((table.row_count, table.column_count), (Some(1), Some(17)));
    let rows = scene.of(Role::Row);
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].row_index, Some(0));
    let mut cells = scene.of(Role::Cell);
    cells.retain(|cell| rows[0].children.contains(&cell.id));
    assert_eq!(cells.len(), 17);
    for (at, cell) in cells.iter().enumerate() {
        assert_eq!((cell.row_index, cell.column_index), (Some(0), Some(at)));
        assert_eq!(scene.texts_in(cell), [format!("c{at}"), format!("v{at}")]);
    }
}

#[test]
fn rows_under_a_tall_column_name_are_in_reach() {
    let tall = "x\n".repeat(100) + "end";
    let long = "word ".repeat(100);
    for (name, shown) in [
        (tall.clone(), format!("Column 1: {tall}")),
        (long.clone(), format!("Column 1: {long}")),
        ("\t".repeat(40) + "x", " ".repeat(160) + "x"),
        ("\u{1b}".repeat(60), "\\u{1b}".repeat(60)),
    ] {
        let table = Body::Table {
            columns: vec![name],
            rows: vec![strings(&["result"])],
        };
        let mut scene = Scene::new(&bare("x", table), true, NARROW);
        scene.text(&shown);
        scene.scroll_to_end();
        let result = scene.text("result");
        let frame = scene.named(Role::Group, "Table").bounds;
        assert!(frame.y1 <= HEIGHT, "{frame:?}");
        assert!(
            result.bounds.y0 >= frame.y0 && result.bounds.y1 <= frame.y1,
            "{:?} is outside {frame:?}",
            result.bounds
        );
        assert!(scene.has_ink(&result));
    }
}

#[test]
fn a_table_past_its_limits_shows_the_canonical_text() {
    let table = |columns: usize, rows: usize| Body::Table {
        columns: vec!["c".to_owned(); columns],
        rows: vec![vec!["v".to_owned(); columns]; rows],
    };
    for (columns, rows) in [(128, 128), (65, 1), (2, 4097)] {
        let scene = Scene::new(&bare("all of it", table(columns, rows)), true, WIDE);
        assert!(scene.of(Role::Table).is_empty(), "{columns} by {rows}");
        assert_eq!(scene.texts(), ["all of it"]);
    }

    let scene = Scene::new(&bare("all of it", table(64, 128)), true, WIDE);
    let shown = scene.of(Role::Table).remove(0);
    assert_eq!((shown.row_count, shown.column_count), (Some(128), Some(64)));
    let mounted = scene.of(Role::Cell).len();
    assert!((64..2048).contains(&mounted), "{mounted} cells are mounted");
}

#[test]
fn tree_rows_have_a_level_and_an_indentation() {
    let mut rows: Vec<TreeRow> = (0..12).map(|depth| branch(depth, "node")).collect();
    rows[2].text = "leaf".to_owned();
    let scene = Scene::new(&bare("tree", Body::Tree { rows }), true, NARROW);
    assert_eq!(scene.of(Role::Tree).len(), 1);
    let items = scene.of(Role::TreeItem);
    let levels: Vec<_> = items.iter().filter_map(|item| item.level).collect();
    assert_eq!(levels, (1..=12).collect::<Vec<_>>());
    assert_eq!(scene.texts_in(&items[2]), ["leaf"]);
    assert_eq!(scene.texts_in(&items[11]), ["(depth 11)", "node"]);

    let scene = Scene::new(&folders(), true, NARROW);
    let left = |text: &str| scene.text(text).bounds.x0;
    assert!(left("src") < left("ui") && left("ui") < left("mod.rs"));
}

#[test]
fn values_sit_beside_their_name_or_under_it_when_space_is_short() {
    let wide = Scene::new(&settings(), true, WIDE);
    let entry = wide.named(Role::ListItem, "agent");
    assert_eq!(wide.texts_in(&entry), ["agent", "explore"]);
    let (name, value) = (wide.text("agent").bounds, wide.text("explore").bounds);
    assert!((name.y0 - value.y0).abs() < 0.5 && name.x1 < value.x0);

    let narrow = Scene::new(&settings(), true, NARROW);
    let (name, value) = (narrow.text("agent").bounds, narrow.text("explore").bounds);
    assert!(name.y1 <= value.y0 + 0.5, "{name:?} {value:?}");
    assert!((name.x0 - value.x0).abs() < 0.5);
}

#[test]
fn an_image_shows_its_pixels_from_both_base64_alphabets() {
    let url_safe = PNG.replace('+', "-").replace('/', "_");
    assert_ne!(url_safe, PNG);
    for (data, dark) in [(PNG, true), (url_safe.as_str(), false)] {
        let mut scene = Scene::new(&picture(data), dark, NARROW);
        scene.wait_for("image/png, 75 B, 4 x 4 pixels");
        let image = scene.named(Role::Image, "A red square");
        assert_eq!(image.description.as_deref(), Some("image/png, 75 B"));
        let size = image.bounds.size();
        assert_eq!((size.width.round(), size.height.round()), (4.0, 4.0));
        let middle = scene.pixel(image.bounds.x0 + 2.0, image.bounds.y0 + 2.0);
        assert_eq!(middle, [200, 30, 30]);
        scene.text("A red square");
    }
}

#[test]
fn an_icon_shows_its_pixels() {
    let header: [u8; 22] = [
        0, 0, 1, 0, 1, 0, 4, 4, 0, 0, 1, 0, 32, 0, 75, 0, 0, 0, 22, 0, 0, 0,
    ];
    let mut bytes = header.to_vec();
    bytes.extend(STANDARD.decode(PNG).expect("the picture is base64"));
    let icon = STANDARD.encode(&bytes);
    let mut scene = Scene::new(&picture(&icon), true, NARROW);
    scene.wait_for("image/x-icon, 97 B, 4 x 4 pixels");
    scene.text("A red square");
    let image = scene.named(Role::Image, "A red square");
    assert_eq!(image.description.as_deref(), Some("image/x-icon, 97 B"));
    let middle = scene.pixel(image.bounds.x0 + 2.0, image.bounds.y0 + 2.0);
    assert_eq!(middle, [200, 30, 30]);

    let broken = STANDARD.encode(header);
    let mut scene = Scene::new(&picture(&broken), true, NARROW);
    scene.wait_for("Image not shown: ");
    scene.text("A red square");
    assert!(scene.of(Role::Image).is_empty());
}

#[test]
fn an_unusable_image_leaves_the_text_and_a_reason() {
    let svg = STANDARD.encode("<svg xmlns=\"http://www.w3.org/2000/svg\"/>");
    let large = "A".repeat(15 * 1024 * 1024);
    for (data, reason) in [
        ("", "it has no data"),
        ("not base64!", "its data is not base64"),
        ("aGVsbG8gd29ybGQ=", "its type is not supported"),
        (svg.as_str(), "its type is not supported"),
        (large.as_str(), "it is too large"),
        ("iVBORw0KGgoAAAANSUhEUg==", ""),
    ] {
        let mut scene = Scene::new(&picture(data), true, NARROW);
        scene.wait_for(&format!("Image not shown: {reason}"));
        scene.text("A red square");
        assert!(scene.of(Role::Image).is_empty(), "{reason}");
        let leaked = |text: &String| !data.is_empty() && text.contains(data);
        assert!(!scene.texts().iter().any(leaked), "{reason}");
    }
}

#[test]
fn a_display_without_a_usable_body_shows_its_canonical_text() {
    let text = "the canonical text";
    let uneven = Body::Table {
        columns: strings(&["a", "b"]),
        rows: vec![strings(&["only one"])],
    };
    let bodies = [
        uneven,
        Body::Table {
            columns: strings(&["a"]),
            rows: Vec::new(),
        },
        Body::Diff { files: Vec::new() },
        Body::List {
            items: vec![item(" ", None)],
        },
        Body::Tree {
            rows: vec![branch(1, "an orphan")],
        },
        Body::KeyValue {
            entries: vec![KeyValue::new("", "")],
        },
    ];
    for body in bodies {
        for (dark, width) in [(true, NARROW), (false, WIDE)] {
            let shown = display(text, Facts::titled("Kept"), body.clone());
            let scene = Scene::new(&shown, dark, width);
            scene.named(Role::Group, "Text");
            assert_eq!(scene.texts(), ["Kept", text], "{body:?}");
            assert!(scene.has_ink(&scene.text(text)));
        }
    }

    let mut plain = Display {
        text: text.to_owned(),
        details: None,
    };
    assert_eq!(Scene::new(&plain, false, NARROW).texts(), [text]);
    plain.text.clear();
    assert_eq!(Scene::new(&plain, false, NARROW).texts(), ["No output"]);
}

#[test]
fn entries_of_invisible_characters_leave_the_canonical_text() {
    for hidden in ["\u{200b}", "\u{2060}", "\u{feff}", "\u{200d}"] {
        let bodies = [
            Body::List {
                items: vec![item(hidden, None)],
            },
            Body::List {
                items: vec![item("", Some(path(hidden, None)))],
            },
            Body::Tree {
                rows: vec![branch(0, hidden)],
            },
            Body::KeyValue {
                entries: vec![KeyValue::new(hidden, hidden)],
            },
            Body::Table {
                columns: strings(&[hidden]),
                rows: vec![strings(&[hidden])],
            },
            Body::Diff {
                files: vec![FileDiff {
                    path: hidden.to_owned(),
                    old_path: None,
                    hunks: Vec::new(),
                }],
            },
        ];
        for body in bodies {
            let scene = Scene::new(&bare("all of it", body.clone()), true, NARROW);
            assert_eq!(scene.texts(), ["all of it"], "{body:?}");
        }
        let joined = format!("a{hidden}b");
        let kept = Body::List {
            items: vec![item(&joined, None)],
        };
        assert_eq!(Scene::new(&bare("x", kept), true, NARROW).texts(), [joined]);
    }
}

#[test]
fn canonical_text_keeps_its_line_endings_and_spaces() {
    let (first, last) = ("x".repeat(1000), "y".repeat(1000) + "\n");
    let two_labels = format!("{first}\n{last}");
    for (text, shown) in [
        ("done", vec!["done"]),
        ("done\n", vec!["done\n"]),
        ("done\r\n", vec!["done\n"]),
        ("  done  \n\n", vec!["  done  \n\n"]),
        (" \n", vec![" \n"]),
        (two_labels.as_str(), vec![first.as_str(), last.as_str()]),
    ] {
        assert_eq!(Scene::new(&output(text), true, NARROW).texts(), shown);
    }
}

#[test]
fn characters_of_several_code_points_stay_in_one_label() {
    let accented = "e\u{301}";
    let family = "\u{1f468}\u{200d}\u{1f469}\u{200d}\u{1f467}";
    for (before, cluster) in [(1023, accented), (1022, accented), (1020, family)] {
        let before = "x".repeat(before);
        let scene = Scene::new(&output(&format!("{before}{cluster}")), true, NARROW);
        assert_eq!(scene.texts(), [before.as_str(), cluster]);
    }
    let exact = "x".repeat(1021) + accented;
    let scene = Scene::new(&output(&exact), true, NARROW);
    assert_eq!(scene.texts(), [exact]);
}

#[test]
fn an_endless_character_shows_as_escapes_in_short_labels() {
    let text = format!("e{}", "\u{301}".repeat(2000));
    let texts = Scene::new(&output(&text), true, NARROW).texts();
    assert!(texts.iter().all(|text| text.len() <= 1024));
    assert!(texts[1..].iter().all(|text| text.starts_with("\\u{301}")));
    assert_eq!(texts.concat(), format!("e{}", "\\u{301}".repeat(2000)));
}

#[test]
fn the_end_of_a_very_long_line_is_in_reach() {
    let text = "x".repeat(1024 * 1024) + "ZZZ";
    let mut scene = Scene::new(&output(&text), true, NARROW);
    let texts = scene.texts();
    assert!(texts.len() < 100, "{} labels are mounted", texts.len());
    assert!(texts.iter().all(|text| text.len() <= 1024));

    scene.scroll_to_end();
    let last = scene.text("ZZZ");
    let frame = scene.named(Role::Group, "Text").bounds;
    assert!(last.bounds.y0 >= frame.y0 && last.bounds.y1 <= frame.y1);
    assert!(scene.has_ink(&last));
}

#[test]
fn a_long_entry_is_one_node_with_all_of_its_text() {
    let long = "a".repeat(2049);
    let cases = [
        (
            Role::ListItem,
            Body::List {
                items: vec![item(&long, None)],
            },
        ),
        (
            Role::TreeItem,
            Body::Tree {
                rows: vec![branch(0, &long)],
            },
        ),
        (
            Role::ListItem,
            Body::KeyValue {
                entries: vec![KeyValue::new("key", long.as_str())],
            },
        ),
        (
            Role::Cell,
            Body::Table {
                columns: strings(&["name"]),
                rows: vec![strings(&[&long])],
            },
        ),
    ];
    for (role, body) in cases {
        let scene = Scene::new(&bare("x", body), true, NARROW);
        let nodes = scene.of(role);
        assert_eq!(nodes.len(), 1, "{role:?}");
        assert!(scene.texts_in(&nodes[0]).concat().ends_with(&long));
        if role == Role::ListItem {
            assert_eq!(nodes[0].position, Some(0));
            assert_eq!(scene.of(Role::List)[0].set_size, Some(1));
        }
    }
}

#[test]
fn an_entry_too_long_to_mount_leaves_all_text_in_reach() {
    let long = "a".repeat(16 * 1024 + 1);
    let items = Body::List {
        items: vec![item(&long, None)],
    };
    let scene = Scene::new(&bare("all of it", items), true, NARROW);
    assert_eq!(scene.texts(), ["all of it"]);

    let scene = Scene::new(&bare("changed", added(&long)), true, NARROW);
    scene.named(Role::Group, "Diff");
    scene.text("  1 +");
    assert!(scene.of(Role::ListItem).is_empty());
    assert!(scene.texts().concat().ends_with(&long));
}

#[test]
fn markup_links_and_terminal_sequences_stay_plain_words() {
    let text = "\u{1b}[31m<b>red</b> [go](https://example.invalid) \u{202e}x";
    let shown = "\\u{1b}[31m<b>red</b> [go](https://example.invalid) \\u{202e}x";
    let url = "https://example.invalid/page";
    let target = Target::Url {
        url: url.to_owned(),
    };
    for display in [
        Display::prose(text, Some("markdown"), Facts::default()),
        bare(
            "x",
            Body::List {
                items: vec![item(text, Some(target))],
            },
        ),
    ] {
        let scene = Scene::new(&display, true, WIDE);
        scene.text(shown);
        for node in scene.nodes() {
            assert!(node.role != Role::Link && node.links.is_empty());
            assert!(!node.pressable, "{node:?}");
        }
        if matches!(&display.details, Some(details) if matches!(details.body, Body::List { .. })) {
            assert_eq!(scene.text(url).label.as_deref(), Some("Web address"));
        }
    }
}

#[test]
fn an_unbroken_word_wraps_inside_a_narrow_view() {
    let word = "\u{e9}x".repeat(300);
    let values = Body::KeyValue {
        entries: vec![KeyValue::new("word", word.as_str())],
    };
    let scene = Scene::new(&bare("x", values), true, NARROW);
    let label = scene.text(&word);
    assert!(label.bounds.x1 <= NARROW, "{:?}", label.bounds);
    assert!(label.bounds.height() > 100.0, "it takes many lines");
}

#[test]
fn a_long_list_mounts_few_rows_and_scrolls_to_its_end() {
    let items = (0..5_000).map(|at| item(&format!("item {at}"), None));
    let body = Body::List {
        items: items.collect(),
    };
    let mut scene = Scene::new(&bare("long", body), true, NARROW);
    assert_eq!(scene.of(Role::List)[0].set_size, Some(5_000));
    scene.text("item 0");
    let mounted = scene.of(Role::ListItem).len();
    assert!(mounted < 200, "{mounted} rows are mounted");

    scene.scroll_to_end();
    let last = scene.text("item 4999");
    let frame = scene.named(Role::Group, "List");
    assert!(last.bounds.y0 >= frame.bounds.y0 && last.bounds.y1 <= frame.bounds.y1);
    assert!(scene.has_ink(&last));
}

/// Delivers `message` as a transport would.
fn receive(client: &mut Client, message: &Value) {
    client.handle(Frame::parse(message).expect("the message is a frame"));
}

#[test]
fn details_a_client_negotiated_and_kept_are_shown() {
    let mut client = Client::new();
    let capabilities = ClientCapabilities {
        meta: Some(ClientMeta {
            kage: Some(KageClientCapabilities {
                display: Some(Offer { version: VERSION }),
                ..KageClientCapabilities::default()
            }),
        }),
        ..ClientCapabilities::default()
    };
    let id = client.initialize(capabilities, None);
    receive(
        &mut client,
        &json!({"jsonrpc": "2.0", "id": id, "result": {
            "protocolVersion": 1,
            "agentCapabilities": {},
            "_meta": {"kage": {"display": {"version": VERSION}}},
        }}),
    );
    let content = serde_json::to_value(encode(services(), true)).expect("content is JSON");
    receive(
        &mut client,
        &json!({"jsonrpc": "2.0", "method": "session/update", "params": {
            "sessionId": "s1",
            "update": {
                "sessionUpdate": "tool_call",
                "toolCallId": "c1",
                "title": "tool",
                "status": "completed",
                "content": [content],
            },
        }}),
    );

    let state = client.state();
    let displays: Vec<Display> = state.sessions["s1"]
        .items
        .iter()
        .flat_map(|item| match item {
            TranscriptItem::ToolCall(call) => state.displays(call),
            _ => Vec::new(),
        })
        .collect();
    assert_eq!(displays, [services()]);

    let scene = Scene::new(&displays[0], false, WIDE);
    scene.named(Role::Group, "Table");
    scene.named(Role::ColumnHeader, "State");
    scene.text("down");
}
