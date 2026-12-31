//! Painted cells of the display widget.
//!
//! A golden row is a list of runs joined by `|`. The first character of a
//! run names its role in [`look`], the rest is the text it paints. The
//! two gutter cells before each row are not written out.

use kage_client::display::encode;
use kage_client::wire::display::{Offer, VERSION};
use kage_client::wire::{ClientCapabilities, ClientMeta, KageClientCapabilities};
use kage_client::{Client, Frame, TranscriptItem};
use kage_core::display::{Badge, DiffLine, Facts, KeyValue, ListItem};
use ratatui::Terminal;
use ratatui::backend::TestBackend;
use ratatui::buffer::Buffer;
use ratatui::widgets::{Paragraph, Wrap};
use serde_json::{Value, json};

use super::*;
use crate::buffer::Block;
use crate::theme::ThemeGroups;
use crate::view::{BlockRenderer, testutil};

/// A theme whose roles all have their own color.
fn distinct() -> Theme {
    Theme {
        assistant_fg: Color::Indexed(1),
        tool_result_fg: Color::Indexed(2),
        muted_fg: Color::Indexed(3),
        success_fg: Color::Indexed(4),
        warning_fg: Color::Indexed(5),
        tool_error_fg: Color::Indexed(6),
        tool_error_rule: Color::Indexed(7),
        md_link_fg: Color::Indexed(8),
        tool_rule: Color::Indexed(9),
        overlay_border: Color::Indexed(10),
        md_h2_fg: Color::Indexed(11),
        focus_color: Color::Indexed(12),
        match_color: Color::Indexed(13),
        ..Theme::kage_shadow()
    }
}

/// A theme that sets no color at all.
fn monochrome() -> Theme {
    Theme::from_groups(&ThemeGroups::default().into_highlights("monochrome"))
}

/// The color of the role a golden run names, and whether it is bold.
fn look(theme: &Theme, role: char) -> (Color, bool) {
    match role {
        'T' => (theme.assistant_fg, true),
        't' => (theme.assistant_fg, false),
        'c' => (theme.tool_result_fg, false),
        'm' => (theme.muted_fg, false),
        's' => (theme.success_fg, false),
        'w' => (theme.warning_fg, false),
        'e' => (theme.tool_error_fg, false),
        'r' => (theme.tool_error_rule, false),
        'l' => (theme.md_link_fg, false),
        '$' => (theme.tool_rule, true),
        'b' => (theme.overlay_border, false),
        'H' => (theme.md_h2_fg, true),
        _ => panic!("no role {role}"),
    }
}

fn paint_with(widget: &DisplayBlockWidget, width: u16, ctx: &RenderCtx<'_>) -> Buffer {
    let lines = widget.lines(width, ctx);
    let height = u16::try_from(lines.len()).unwrap();
    let mut terminal = Terminal::new(TestBackend::new(width, height)).unwrap();
    terminal
        .draw(|frame| {
            let area = frame.area();
            frame.render_widget(Paragraph::new(lines).wrap(Wrap { trim: false }), area);
        })
        .unwrap();
    terminal.backend().buffer().clone()
}

fn paint(widget: &DisplayBlockWidget, width: u16, theme: &Theme) -> Buffer {
    paint_with(widget, width, &testutil::ctx(theme))
}

fn rows(buffer: &Buffer) -> Vec<String> {
    let area = buffer.area;
    (0..area.height)
        .map(|y| {
            let row: String = (0..area.width).map(|x| buffer[(x, y)].symbol()).collect();
            row.trim_end().to_owned()
        })
        .collect()
}

/// The rows `display` paints at `width` without colors.
fn painted(display: &Display, width: u16) -> Vec<String> {
    let widget = DisplayBlockWidget::new(display.clone());
    rows(&paint(&widget, width, &monochrome()))
}

/// Everything `display` paints at `width`, without whitespace.
fn squashed(display: &Display, width: u16) -> String {
    let all = painted(display, width).concat();
    all.split_whitespace().collect()
}

/// Compares every cell of `display` at `width` with `golden`, in color
/// and without.
fn check(display: &Display, width: u16, golden: &[&str]) {
    let widget = DisplayBlockWidget::new(display.clone());
    let theme = distinct();
    let color = paint(&widget, width, &theme);
    let plain = paint(&widget, width, &monochrome());
    let expected: Vec<String> = golden
        .iter()
        .map(|row| {
            let text: String = row.split('|').map(|run| &run[1..]).collect();
            format!("    {text}").trim_end().to_owned()
        })
        .collect();
    assert_eq!(rows(&color), expected, "color at {width}");
    assert_eq!(rows(&plain), expected, "monochrome at {width}");

    for (y, row) in (0u16..).zip(golden) {
        let roles = row.split('|').flat_map(|run| {
            let role = run.chars().next().unwrap();
            run.chars().skip(1).map(move |symbol| (role, symbol))
        });
        for (x, (role, symbol)) in (4u16..).zip(roles) {
            let cell = &color[(x, y)];
            if symbol != ' ' {
                let bold = cell.modifier.contains(Modifier::BOLD);
                assert_eq!((cell.fg, bold), look(&theme, role), "{width}: {x},{y}");
            }
        }
    }
    for (cell, colored) in plain.content.iter().zip(&color.content) {
        assert_eq!((cell.fg, cell.bg), (Color::Reset, Color::Reset));
        assert_eq!(cell.modifier, colored.modifier);
        assert_eq!(colored.bg, Color::Reset);
    }
}

fn shown(text: &str, facts: Facts, body: Body) -> Display {
    Display {
        text: text.into(),
        details: Some(Details { facts, body }),
    }
}

fn path(path: &str, line: Option<u32>) -> Target {
    Target::Path {
        path: path.into(),
        line,
    }
}

fn strings(values: &[&str]) -> Vec<String> {
    values.iter().map(|&value| value.to_owned()).collect()
}

fn prose() -> Display {
    let mut facts = Facts::titled("read");
    facts.target = Some(path("src/lib.rs", Some(4)));
    let text = "fn main() {\n    let greeting = \"hello there\"; \
                // words enough to wrap at forty-eight\n}\n";
    Display::prose(text, Some("rust"), facts)
}

fn diff() -> Display {
    let line = |change, text: &str| DiffLine {
        change,
        text: text.into(),
    };
    let added = "    let limit = read_limit(config, \"requests\", 250);";
    let hunk = Hunk {
        old_start: 9,
        new_start: 9,
        lines: vec![
            line(LineChange::Context, "fn run() {"),
            line(LineChange::Removed, "    let limit = 10;"),
            line(LineChange::Added, added),
            line(LineChange::Context, "}"),
        ],
    };
    let facts = Facts::titled("Edit").count("added", 1).count("removed", 1);
    let files = vec![FileDiff {
        path: "src/app.rs".into(),
        old_path: Some("src/main.rs".into()),
        hunks: vec![hunk],
    }];
    shown("edited", facts, Body::Diff { files })
}

fn run() -> Display {
    let mut facts = Facts::titled("Shell").badge("truncated", Tone::Warning);
    facts.exit = Some(Exit::Exited { code: 2 });
    let text = "error: the rule for target 'check' failed because the generated \
                table of contents was older than its sources\ndone\n";
    let body = Body::Run {
        command: "make check\nmake report".into(),
        cwd: Some("/w/app".into()),
    };
    shown(text, facts, body)
}

fn list() -> Display {
    let item = |text: &str, target| ListItem {
        text: text.into(),
        target: Some(target),
    };
    let items = vec![
        item(
            "fn load(path: &Path) -> Result<Config, Error> {",
            path("src/config.rs", Some(12)),
        ),
        item(
            "Release notes\nfor the next version",
            Target::web("https://example.invalid/notes").unwrap(),
        ),
        item("a.rs", path("a.rs", None)),
    ];
    let facts = Facts::titled("Grep").count("matches", 3);
    shown("the plain listing", facts, Body::List { items })
}

fn table() -> Display {
    let task = "Write the parser for the settings file and check its errors";
    let body = Body::Table {
        columns: strings(&["status", "task"]),
        rows: vec![strings(&["in progress", task]), strings(&["done", "Read"])],
    };
    shown("the plain plan", Facts::titled("Plan"), body)
}

fn tree() -> Display {
    let row = |depth, text: &str| TreeRow {
        depth,
        text: text.into(),
        target: None,
    };
    let mut rows = vec![
        row(0, "docs"),
        row(1, "guide"),
        row(2, "setup\nand update"),
        row(1, "reference for every command and every option it takes"),
    ];
    rows[1].target = Target::web("https://example.invalid/guide");
    let facts = Facts::titled("Resources").count("entries", 4);
    shown("the plain tree", facts, Body::Tree { rows })
}

fn encoded(pixels: impl Into<image::DynamicImage>) -> String {
    let pixels: image::DynamicImage = pixels.into();
    let mut bytes = Vec::new();
    pixels
        .write_to(&mut Cursor::new(&mut bytes), ImageFormat::Png)
        .unwrap();
    STANDARD.encode(bytes)
}

fn gray(width: u32, height: u32, pixels: Vec<u8>) -> String {
    encoded(image::GrayImage::from_raw(width, height, pixels).unwrap())
}

fn picture(data: &str) -> Display {
    let body = Body::image("image/png", data).unwrap();
    shown("[image/png]", Facts::default(), body)
}

fn small_picture() -> (Display, usize) {
    let data = gray(3, 2, vec![0, 64, 128, 192, 255, 0]);
    let size = STANDARD.decode(&data).unwrap().len();
    (picture(&data), size)
}

fn key_values() -> Display {
    let report = "Found it.\nTwo callers need the new argument before the next release.";
    let entries = vec![
        KeyValue::new("agent", "explore"),
        KeyValue::new("model", "mock/m"),
        KeyValue::new("report", report),
    ];
    let facts = Facts::default()
        .badge("completed", Tone::Success)
        .count("tool calls", 2);
    shown("the plain report", facts, Body::KeyValue { entries })
}

/// One display of each kind.
fn every_kind() -> [Display; 8] {
    [
        prose(),
        diff(),
        run(),
        list(),
        table(),
        tree(),
        small_picture().0,
        key_values(),
    ]
}

#[test]
fn text_paints_its_facts_and_wraps_at_words() {
    let narrow = [
        "Tread|m \u{b7} rust",
        "mat |lsrc/lib.rs:4",
        "tfn main() {",
        "t    let greeting = \"hello there\"; // words",
        "tenough to wrap at forty-eight",
        "t}",
    ];
    check(&prose(), 48, &narrow);
    let wide = [
        "Tread|m \u{b7} rust",
        "mat |lsrc/lib.rs:4",
        "tfn main() {",
        "t    let greeting = \"hello there\"; // words enough to wrap at forty-eight",
        "t}",
    ];
    check(&prose(), 80, &wide);
    check(&prose(), 160, &wide);
}

#[test]
fn a_diff_paints_signs_and_line_numbers() {
    let narrow = [
        "TEdit|m \u{b7} 1 added \u{b7} 1 removed",
        "Tsrc/main.rs -> src/app.rs",
        "m@@ -9,3 +9,3 @@",
        "m 9   |cfn run() {",
        "m10 |r-     let limit = 10;",
        "m10 |s+     let limit = read_limit(config,",
        "s     \"requests\", 250);",
        "m11   |c}",
    ];
    check(&diff(), 48, &narrow);
    let wide = [
        "TEdit|m \u{b7} 1 added \u{b7} 1 removed",
        "Tsrc/main.rs -> src/app.rs",
        "m@@ -9,3 +9,3 @@",
        "m 9   |cfn run() {",
        "m10 |r-     let limit = 10;",
        "m10 |s+     let limit = read_limit(config, \"requests\", 250);",
        "m11   |c}",
    ];
    check(&diff(), 80, &wide);
    let pad = |text: &str, width: usize| format!("{text:<width$}|m \u{2502} ");
    let sides = [
        wide[0].to_owned(),
        wide[1].to_owned(),
        wide[2].to_owned(),
        format!("m 9   |c{}|m 9   |cfn run() {{", pad("fn run() {", 71)),
        format!(
            "m10 |r{}|m10 |s{}",
            pad("-     let limit = 10;", 73),
            &wide[5][6..]
        ),
        format!("m11   |c{}|m11   |c}}", pad("}", 71)),
    ];
    check(&diff(), 160, &sides.each_ref().map(String::as_str));
}

#[test]
fn a_run_paints_its_command_and_ending_above_the_output() {
    let head = [
        "TShell|m \u{b7} |e\u{2717} exit 2|m \u{b7} |w! truncated",
        "$$ make check",
        "$  make report",
        "min |c/w/app",
    ];
    let narrow = [
        "cerror: the rule for target 'check' failed",
        "cbecause the generated table of contents was",
        "colder than its sources",
        "cdone",
    ];
    check(&run(), 48, &[&head[..], &narrow[..]].concat());
    let middle = [
        "cerror: the rule for target 'check' failed because the generated table of",
        "ccontents was older than its sources",
        "cdone",
    ];
    check(&run(), 80, &[&head[..], &middle[..]].concat());
    let wide = [
        "cerror: the rule for target 'check' failed because the generated table of \
         contents was older than its sources",
        "cdone",
    ];
    check(&run(), 160, &[&head[..], &wide[..]].concat());
}

/// [`list`] where each item and its place fit one row.
const WIDE_LIST: [&str; 6] = [
    "TGrep|m \u{b7} 3 matches",
    "m\u{2022} |cfn load(path: &Path) -> Result<Config, Error> {|l  src/config.rs:12",
    "m\u{2022} |cRelease notes",
    "m  |cfor the next version",
    "m  |lhttps://example.invalid/notes",
    "m\u{2022} |ca.rs",
];

#[test]
fn a_list_paints_a_place_beside_its_item_or_below_it() {
    let narrow = [
        "TGrep|m \u{b7} 3 matches",
        "m\u{2022} |cfn load(path: &Path) -> Result<Config,",
        "m  |cError> {",
        "m  |lsrc/config.rs:12",
        "m\u{2022} |cRelease notes",
        "m  |cfor the next version",
        "m  |lhttps://example.invalid/notes",
        "m\u{2022} |ca.rs",
    ];
    check(&list(), 48, &narrow);
    check(&list(), 80, &WIDE_LIST);
    check(&list(), 160, &WIDE_LIST);
}

#[test]
fn a_table_paints_aligned_columns_and_wraps_inside_a_cell() {
    let rule = |task: usize| {
        let status = "\u{2500}".repeat(12);
        format!("b{status}\u{253c}{}", "\u{2500}".repeat(task + 1))
    };
    let narrow_rule = rule(30);
    let narrow = [
        "TPlan",
        "Hstatus     |b \u{2502} |Htask",
        narrow_rule.as_str(),
        "cin progress|b \u{2502} |cWrite the parser for the",
        "c           |b \u{2502} |csettings file and check its",
        "c           |b \u{2502} |cerrors",
        "cdone       |b \u{2502} |cRead",
    ];
    check(&table(), 48, &narrow);
    let wide_rule = rule(59);
    let wide = [
        "TPlan",
        "Hstatus     |b \u{2502} |Htask",
        wide_rule.as_str(),
        "cin progress|b \u{2502} |cWrite the parser for the settings file and check its errors",
        "cdone       |b \u{2502} |cRead",
    ];
    check(&table(), 80, &wide);
    check(&table(), 160, &wide);
}

#[test]
fn a_tree_paints_guides_that_join_siblings() {
    let head = [
        "TResources|m \u{b7} 4 entries",
        "cdocs",
        "b\u{251c} |cguide|l  https://example.invalid/guide",
        "b\u{2502} \u{2514} |csetup",
        "b\u{2502}   |cand update",
    ];
    let narrow = [
        "b\u{2514} |creference for every command and every",
        "b  |coption it takes",
    ];
    check(&tree(), 48, &[&head[..], &narrow[..]].concat());
    let wide = ["b\u{2514} |creference for every command and every option it takes"];
    check(&tree(), 80, &[&head[..], &wide[..]].concat());
    check(&tree(), 160, &[&head[..], &wide[..]].concat());
}

#[test]
fn an_image_paints_its_pixels_as_shades_in_a_frame() {
    let (image, size) = small_picture();
    let caption = format!("mimage/png, 3 x 2, {size} B");
    let golden = [
        "t[image/png]",
        caption.as_str(),
        "b\u{250c}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2510}",
        "b\u{2502}|t  \u{2591}\u{2591}\u{2592}\u{2592}|b\u{2502}",
        "b\u{2502}|t\u{2593}\u{2593}\u{2588}\u{2588}  |b\u{2502}",
        "b\u{2514}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2518}",
    ];
    for width in [48, 80, 160] {
        check(&image, width, &golden);
    }
}

#[test]
fn key_values_paint_values_in_one_column() {
    let head = [
        "s\u{2713} completed|m \u{b7} 2 tool calls",
        "magent:  |cexplore",
        "mmodel:  |cmock/m",
        "mreport: |cFound it.",
    ];
    let narrow = [
        "m        |cTwo callers need the new argument",
        "m        |cbefore the next release.",
    ];
    check(&key_values(), 48, &[&head[..], &narrow[..]].concat());
    let wide = ["m        |cTwo callers need the new argument before the next release."];
    check(&key_values(), 80, &[&head[..], &wide[..]].concat());
    check(&key_values(), 160, &[&head[..], &wide[..]].concat());
}

#[test]
fn every_tone_and_ending_reads_without_color() {
    let row = |facts: Facts| painted(&Display::prose("", None, facts), 80).concat();
    let mut facts = Facts::default();
    for (label, tone) in [
        ("plain", Tone::Neutral),
        ("good", Tone::Success),
        ("careful", Tone::Warning),
        ("bad", Tone::Error),
    ] {
        facts.badges.push(Badge {
            label: label.into(),
            tone,
        });
    }
    assert_eq!(
        row(facts),
        "    \u{2022} plain \u{b7} \u{2713} good \u{b7} ! careful \u{b7} \u{2717} bad"
    );
    for (exit, expected) in [
        (Exit::Exited { code: 0 }, "    \u{2713} exit 0"),
        (Exit::Exited { code: -1 }, "    \u{2717} exit -1"),
        (Exit::Signaled { signal: 9 }, "    \u{2717} signal 9"),
        (Exit::TimedOut, "    \u{2717} timed out"),
        (Exit::Cancelled, "    ! cancelled"),
    ] {
        let facts = Facts {
            exit: Some(exit),
            ..Facts::default()
        };
        assert_eq!(row(facts), expected);
    }
}

#[test]
fn a_display_without_usable_details_paints_its_canonical_text() {
    let text = "one\n  two\t\u{2713}\n\nthree\n";
    let golden = ["tone", "t  two    \u{2713}", "t", "tthree"];
    let row = |depth| TreeRow {
        depth,
        text: "row".into(),
        target: None,
    };
    let broken = [
        Body::Table {
            columns: strings(&["a", "b"]),
            rows: vec![strings(&["1", "2"]), strings(&["3"])],
        },
        Body::Table {
            columns: Vec::new(),
            rows: vec![Vec::new()],
        },
        Body::Tree {
            rows: vec![row(0), row(2)],
        },
        Body::Tree { rows: vec![row(1)] },
    ];
    let mut displays = vec![Display {
        text: text.into(),
        details: None,
    }];
    displays.extend(broken.map(|body| shown(text, Facts::titled("lost"), body)));
    let empty = [
        Body::Diff { files: Vec::new() },
        Body::List { items: Vec::new() },
        Body::Table {
            columns: strings(&["a"]),
            rows: Vec::new(),
        },
        Body::Tree { rows: Vec::new() },
        Body::KeyValue {
            entries: Vec::new(),
        },
    ];
    displays.extend(empty.map(|body| shown(text, Facts::default(), body)));
    for display in &displays {
        for width in [48, 80, 160] {
            check(display, width, &golden);
        }
    }
}

#[test]
fn every_width_keeps_the_content_inside_the_row() {
    let words = [
        "fnmain(){",
        "letlimit=10;",
        "makecheckmakereport",
        "fnload(path:&Path)->Result<Config,Error>{",
        "status:inprogresstask:Writetheparser",
        "(depth1)guide",
        "[image/png]",
        "agent:explore",
    ];
    let theme = monochrome();
    for (display, words) in every_kind().iter().zip(words) {
        let widget = DisplayBlockWidget::new(display.clone());
        assert!(widget.lines(0, &testutil::ctx(&theme)).is_empty());
        for width in 1..=50 {
            for line in widget.lines(width, &testutil::ctx(&theme)) {
                assert!(line.width() <= usize::from(width), "{width}: {line:?}");
            }
        }
        for width in [1, 3, 5] {
            let all = squashed(display, width);
            assert!(all.contains(words), "{width}: {all}");
        }
        let widest = widget.lines(u16::MAX, &testutil::ctx(&theme));
        assert!(!widest.is_empty());
    }
}

#[test]
fn a_table_too_narrow_for_columns_names_every_value() {
    let expected = [
        "    Plan",
        "    row 1 of 2",
        "    status:",
        "      in progress",
        "    task:",
        "      Write the parser",
        "      for the settings",
        "      file and check",
        "      its errors",
        "    row 2 of 2",
        "    status:",
        "      done",
        "    task:",
        "      Read",
    ];
    assert_eq!(painted(&table(), 22), expected);
}

#[test]
fn wide_graphemes_stay_whole_and_inside_the_row() {
    let family = "\u{1f468}\u{200d}\u{1f469}\u{200d}\u{1f467}";
    let text = format!("\u{4f60}\u{597d}{family}e\u{301}");
    let display = Display::prose(&text, None, Facts::default());
    assert_eq!(
        painted(&display, 2),
        ["\u{4f60}", "\u{597d}", family, "e\u{301}"]
    );
    let cells = painted(&display, 1);
    let escapes = "\\u{4f60}\\u{597d}\\u{1f468}\\u{200d}\\u{1f469}\\u{200d}\\u{1f467}";
    assert_eq!(cells.concat(), format!("{escapes}e\u{301}"));
    assert_eq!(cells.len(), escapes.len() + 1);

    let display = Display::prose("\u{754c}\u{8a9e}", None, Facts::default());
    assert_eq!(painted(&display, 2), ["\u{754c}", "\u{8a9e}"]);
    let cells = painted(&display, 1);
    assert_eq!(cells.concat(), "\\u{754c}\\u{8a9e}");
    assert_eq!(cells.len(), 16);

    let stacked = "\u{754c}".to_owned() + &"\u{301}".repeat(100_000);
    let display = Display::prose(stacked, None, Facts::default());
    let cells = painted(&display, 1);
    assert_eq!(cells.len(), MAX_ROWS);
    assert!(cells.concat().starts_with("\\u{754c}\\u{301}\\u{301}"));

    let voiced = "\u{ff76}\u{ff9e}".repeat(6);
    let display = Display::prose(&voiced, None, Facts::default());
    for width in [4, 5, 9] {
        assert_eq!(squashed(&display, width), voiced, "{width}");
    }
}

#[test]
fn control_characters_paint_as_visible_escapes() {
    let evil = "\u{1b}[31mred\u{7}\u{9b}2J\u{202e}x";
    let visible = "\\u{1b}[31mred\\u{7}\\u{9b}2J\\u{202e}x";
    let mut facts = Facts::titled(evil).badge(evil, Tone::Error).count(evil, 1);
    facts.target = Some(path(evil, Some(1)));
    let target = Some(path(evil, Some(2)));
    let bodies = [
        Body::Text {
            language: Some(evil.into()),
        },
        Body::Diff {
            files: vec![FileDiff {
                path: evil.into(),
                old_path: Some(evil.into()),
                hunks: vec![Hunk {
                    old_start: 1,
                    new_start: 1,
                    lines: vec![DiffLine {
                        change: LineChange::Added,
                        text: evil.into(),
                    }],
                }],
            }],
        },
        Body::Run {
            command: evil.into(),
            cwd: Some(evil.into()),
        },
        Body::List {
            items: vec![ListItem {
                text: evil.into(),
                target: target.clone(),
            }],
        },
        Body::Table {
            columns: strings(&[evil]),
            rows: vec![strings(&[evil])],
        },
        Body::Tree {
            rows: vec![TreeRow {
                depth: 0,
                text: evil.into(),
                target,
            }],
        },
        Body::Image(ToolMedia {
            mime: evil.into(),
            data: evil.into(),
        }),
        Body::KeyValue {
            entries: vec![KeyValue::new(evil, evil)],
        },
    ];
    let places = [6, 7, 7, 6, 6, 6, 6, 6];
    for (body, places) in bodies.into_iter().zip(places) {
        let widget = DisplayBlockWidget::new(shown(evil, facts.clone(), body));
        for width in [7, 48, 160] {
            let buffer = paint(&widget, width, &distinct());
            for cell in &buffer.content {
                let steers = |ch: char| ch.is_control() || ch == '\u{202e}';
                assert!(!cell.symbol().contains(steers), "{:?}", cell.symbol());
            }
        }
        let all = rows(&paint(&widget, 160, &distinct())).join("\n");
        assert_eq!(all.matches(visible).count(), places, "{all}");
    }
}

#[test]
fn an_image_that_cannot_be_shown_says_why() {
    let large = "A".repeat(MAX_IMAGE_BYTES * 3 / 2);
    // The longest data the encoded bound admits, two bytes past the limit.
    let edge = "A".repeat(MAX_IMAGE_BYTES.div_ceil(3) * 4);
    let long = gray(MAX_IMAGE_SIDE + 1, 1, vec![9; 4097]);
    for (data, note) in [
        ("", "the image has no data"),
        ("not base64", "the image data is not base64"),
        ("aGVsbG8gd29ybGQ=", "the data is not a known image"),
        ("/9j/4AAQ", "no preview for this image type"),
        ("iVBORw0KGgoAAAANSUhEUg==", "the image cannot be decoded"),
        (large.as_str(), "the image is too large to preview"),
        (edge.as_str(), "the image is too large to preview"),
        (long.as_str(), "the image is too large to preview"),
    ] {
        let body = Body::Image(ToolMedia {
            mime: "image/png".into(),
            data: data.into(),
        });
        let display = shown("[a picture]", Facts::default(), body);
        for width in [48, 80, 160] {
            let rows = painted(&display, width);
            assert_eq!(rows.len(), 3, "{rows:?}");
            assert_eq!(rows[0], "    [a picture]");
            assert!(rows[1].starts_with("    image/"), "{rows:?}");
            assert_eq!(rows[2], format!("    ! {note}"));
        }
    }
}

#[test]
fn a_preview_scales_to_the_row_and_follows_the_background() {
    let display = picture(&gray(100, 50, vec![255; 5000]));
    let frame = |width| {
        let rows = painted(&display, width);
        assert!(rows[1].starts_with("    image/png, 100 x 50, "), "{rows:?}");
        (rows[2].chars().count() - 4, rows.len() - 4)
    };
    assert_eq!(frame(48), (44, 10));
    assert_eq!(frame(80), (50, 12));
    assert_eq!(frame(160), (50, 12));

    let pixels = image::GrayAlphaImage::from_raw(3, 1, vec![255, 255, 0, 255, 0, 0]).unwrap();
    let widget = DisplayBlockWidget::new(picture(&encoded(pixels)));
    let shades = |theme: Theme| rows(&paint(&widget, 48, &theme))[3].clone();
    assert_eq!(
        shades(Theme::kage_shadow()),
        "    \u{2502}\u{2588}\u{2588}    \u{2502}"
    );
    assert_eq!(
        shades(Theme::kage_dawn()),
        "    \u{2502}  \u{2588}\u{2588}  \u{2502}"
    );
}

#[test]
fn hostile_sizes_paint_a_bounded_number_of_rows() {
    let rows = (0..2000).map(|depth| TreeRow {
        depth,
        text: "leaf".into(),
        target: None,
    });
    let body = Body::Tree {
        rows: rows.collect(),
    };
    let deep = painted(&shown("", Facts::default(), body), 48);
    assert_eq!(deep.len(), 2000);
    assert!(deep[1999].ends_with("(depth 1999) leaf"), "{}", deep[1999]);

    let added = |text: &str| DiffLine {
        change: LineChange::Added,
        text: text.into(),
    };
    let hunk = Hunk {
        old_start: u32::MAX,
        new_start: u32::MAX,
        lines: vec![added("a"), added("b")],
    };
    let files = vec![FileDiff {
        path: "a".into(),
        old_path: None,
        hunks: vec![hunk],
    }];
    let far = shown("", Facts::default(), Body::Diff { files });
    let expected = [
        "    a",
        "    @@ -4294967295,0 +4294967295,2 @@",
        "    4294967295 + a",
        "    4294967296 + b",
    ];
    assert_eq!(painted(&far, 48), expected);

    let long = Display::prose("x\n".repeat(70_000), None, Facts::default());
    let names = vec!["n".repeat(200_000); 8];
    let repeated = Body::Table {
        columns: names,
        rows: vec![vec!["v".to_owned(); 8]; 100],
    };
    let tall = |columns: usize| Body::Table {
        columns: vec!["v".to_owned(); columns],
        rows: vec![vec!["x\n".repeat(1_000_000 / columns); columns]],
    };
    let theme = monochrome();
    for display in [
        long,
        shown("", Facts::default(), repeated),
        shown("", Facts::default(), tall(1)),
        shown("", Facts::default(), tall(4)),
    ] {
        let lines = DisplayBlockWidget::new(display).lines(48, &testutil::ctx(&theme));
        assert_eq!(lines.len(), MAX_ROWS);
        let last = testutil::rows(&lines[MAX_ROWS - 1..]);
        assert_eq!(last, [CUT_NOTE]);
    }
}

#[test]
fn canonical_text_keeps_its_end_up_to_the_last_row_a_block_can_have() {
    let ending = |count: usize| {
        let text = "x".repeat(count) + "Z";
        let display = Display {
            text,
            details: None,
        };
        painted(&display, 1)
    };
    for count in [60_000, MAX_ROWS - 1] {
        let rows = ending(count);
        assert_eq!(rows.len(), count + 1);
        assert_eq!(rows[count], "Z");
    }
    let rows = ending(MAX_ROWS);
    assert_eq!(rows.len(), MAX_ROWS);
    assert!(rows.concat().ends_with("x...morerowsarenotshown"));
}

#[test]
fn padded_rows_stop_when_the_room_for_text_runs_out() {
    let theme = monochrome();
    let mut rows = Rows {
        theme: &theme,
        width: 60,
        split: false,
        out: Vec::new(),
        room: 200,
        cut: false,
    };
    let name = "a".repeat(15);
    let mut pairs = vec![("k", "v"); 1000];
    pairs[0].0 = &name;
    rows.pairs(&pairs);
    // Each row takes 18 bytes. The ninth could need more than is left.
    assert_eq!((rows.out.len(), rows.room, rows.cut), (8, 56, true));
    let lines = rows.finish(0, Emphasis::None);
    let last = testutil::rows(&lines[7..]);
    let row = format!("k:{}v", " ".repeat(15));
    assert_eq!(last, [row.as_str(), CUT_NOTE]);
}

#[test]
fn a_body_without_content_paints_the_canonical_text() {
    let item = |text: &str, target| ListItem {
        text: text.into(),
        target,
    };
    let diff = |hunks| Body::Diff {
        files: vec![FileDiff {
            path: String::new(),
            old_path: None,
            hunks,
        }],
    };
    let hunk = |lines| Hunk {
        old_start: 1,
        new_start: 1,
        lines,
    };
    let table = |column: &str| Body::Table {
        columns: strings(&[column]),
        rows: vec![strings(&[""])],
    };
    let pair = |key: &str| Body::KeyValue {
        entries: vec![KeyValue::new(key, "")],
    };
    let tree = |target| Body::Tree {
        rows: vec![TreeRow {
            depth: 0,
            text: String::new(),
            target,
        }],
    };
    let blank = [
        diff(Vec::new()),
        diff(vec![hunk(Vec::new())]),
        Body::List {
            items: vec![item("", None), item(" \n\t", None)],
        },
        table(""),
        table(" "),
        tree(None),
        pair(""),
    ];
    for body in blank {
        let display = shown("edit unavailable", Facts::default(), body);
        for width in [48, 80, 160] {
            check(&display, width, &["tedit unavailable"]);
        }
        let widget = DisplayBlockWidget::new(display.clone());
        assert_eq!(widget.display, display);
    }

    let added = DiffLine {
        change: LineChange::Added,
        text: String::new(),
    };
    let place = Some(path("a.rs", None));
    let list = Body::List {
        items: vec![item("", place.clone())],
    };
    let rule = format!("    {}", "\u{2500}".repeat(6));
    for (body, expected) in [
        (
            diff(vec![hunk(vec![added])]),
            vec!["", "    @@ -1,0 +1,1 @@", "    1 +"],
        ),
        (list, vec!["    \u{2022}   a.rs"]),
        (table("status"), vec!["    status", rule.as_str(), ""]),
        (tree(place), vec!["      a.rs"]),
        (pair("branch"), vec!["    branch:"]),
    ] {
        let display = shown("edit unavailable", Facts::default(), body);
        assert_eq!(painted(&display, 48), expected);
    }
}

#[test]
fn a_resize_paints_the_same_retained_display_again() {
    for display in every_kind() {
        let widget = DisplayBlockWidget::new(display.clone());
        let theme = distinct();
        let first = paint(&widget, 48, &theme);
        assert_ne!(paint(&widget, 9, &theme), first);
        assert_eq!(paint(&widget, 48, &theme), first);
        assert_eq!(widget.display, display);
    }
}

#[test]
fn emphasis_takes_its_rule_from_the_given_theme() {
    let theme = distinct();
    let widget = DisplayBlockWidget::new(prose());
    for (emphasis, color) in [
        (Emphasis::Focused, theme.focus_color),
        (Emphasis::Match, theme.match_color),
    ] {
        let mut ctx = testutil::ctx(&theme);
        ctx.emphasis = emphasis;
        let buffer = paint_with(&widget, 48, &ctx);
        for y in 0..buffer.area.height {
            let cell = &buffer[(0, y)];
            assert_eq!((cell.symbol(), cell.fg), ("\u{258c}", color));
        }
    }
}

fn receive(client: &mut Client, message: &Value) {
    let parsed: Value = serde_json::from_str(&message.to_string()).unwrap();
    let _ = client.handle(Frame::parse(&parsed).unwrap());
}

/// A client that offered display details to an agent with the kage facts
/// `agent`, after a finished tool call brought `content`.
fn client_with(agent: &Value, content: &Value) -> Client {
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
    let result = json!({
        "protocolVersion": 1,
        "agentCapabilities": {},
        "_meta": {"kage": agent},
    });
    receive(
        &mut client,
        &json!({"jsonrpc": "2.0", "id": id, "result": result}),
    );
    let update = json!({
        "sessionUpdate": "tool_call",
        "toolCallId": "c1",
        "title": "tool",
        "status": "completed",
        "content": [content],
    });
    receive(
        &mut client,
        &json!({
            "jsonrpc": "2.0",
            "method": "session/update",
            "params": {"sessionId": "s1", "update": update},
        }),
    );
    client
}

/// The one display of the tool call the client holds.
fn retained(client: &Client) -> Display {
    let state = client.state();
    let mut displays = state.sessions["s1"]
        .items
        .iter()
        .find_map(|item| match item {
            TranscriptItem::ToolCall(call) => Some(state.displays(call)),
            _ => None,
        })
        .unwrap();
    assert_eq!(displays.len(), 1);
    displays.remove(0)
}

#[test]
fn a_negotiated_tool_block_paints_from_what_the_client_retains() {
    let agreed = json!({"display": {"version": VERSION}});
    let content = serde_json::to_value(encode(list(), true)).unwrap();
    let client = client_with(&agreed, &content);
    check(&retained(&client), 80, &WIDE_LIST);

    let canonical = ["tthe plain listing"];
    let client = client_with(&json!({}), &content);
    check(&retained(&client), 80, &canonical);

    let mut unknown = content.clone();
    unknown["_meta"]["kage"]["display"] =
        json!({"version": VERSION, "details": {"body": {"kind": "hologram"}}});
    let mut newer = content;
    newer["_meta"]["kage"]["display"]["version"] = json!(VERSION + 1);
    for content in [unknown, newer] {
        let client = client_with(&agreed, &content);
        for width in [48, 80, 160] {
            check(&retained(&client), width, &canonical);
        }
    }
}

#[test]
fn a_conversation_block_keeps_its_ordinary_widget() {
    let block = Block::Custom {
        kind: "kage:error".into(),
        text: "model unavailable".into(),
        folded: false,
    };
    let golden = [
        "Tkage:error|m \u{b7} |e\u{2717} error",
        "tmodel unavailable",
    ];
    check(&block.display(), 48, &golden);

    let theme = Theme::default();
    let ordinary = BlockRenderer::with_builtins().widget_for(&block).unwrap();
    let lines = ordinary.lines(48, &testutil::ctx(&theme));
    assert_eq!(testutil::rows(&lines), ["\u{2717} model unavailable"]);
}
