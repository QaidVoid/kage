use serde_json::json;

use kage_core::diff::{EditSide, hunks_between};

use super::*;

fn drawn(diff: &EditDiff, width: usize, split: bool) -> Vec<Line<'static>> {
    let look = DiffLook {
        theme: &Theme::default(),
        width,
        split,
        wrap: true,
        extension: None,
    };
    edit_rows(diff, 0..diff.len(), &look)
}

/// The lines `line` writes for each number, joined.
fn numbered(range: impl Iterator<Item = usize>, line: impl Fn(usize) -> String) -> String {
    range.map(line).collect::<Vec<_>>().concat()
}

fn text(lines: &[Line<'_>]) -> Vec<String> {
    let rows = lines.iter().map(ToString::to_string);
    rows.map(|row| row.trim_end().to_owned()).collect()
}

fn between(old: &str, new: &str) -> EditDiff {
    EditDiff::from_hunks(hunks_between(old, new))
}

/// The parts of `line` a changed word is marked on.
fn marked(line: &Line<'_>) -> Vec<String> {
    let bold = |span: &&Span<'_>| span.style.add_modifier.contains(Modifier::BOLD);
    let spans = line.spans.iter().filter(bold);
    spans.map(|span| span.content.to_string()).collect()
}

#[test]
fn an_edit_shows_whole_numbered_lines_with_context_from_its_file() {
    let before = "fn main() {\n    let x = 1;\n    let y = 2;\n}\n";
    let input = json!({"path": "a.rs", "old_str": "y = 2;", "new_str": "y = 3;\n    let z = 4;"});
    let after = "fn main() {\n    let x = 1;\n    let y = 3;\n    let z = 4;\n}\n";
    let diff = EditDiff::from_file(&input, before, EditSide::Before).unwrap();
    assert_eq!((diff.added, diff.removed), (2, 1));
    assert_eq!(
        text(&drawn(&diff, 80, false)),
        [
            "1   fn main() {",
            "2       let x = 1;",
            "3 -     let y = 2;",
            "3 +     let y = 3;",
            "4 +     let z = 4;",
            "5   }",
        ]
    );
    let read_back = EditDiff::from_file(&input, after, EditSide::After).unwrap();
    assert_eq!(read_back, diff);
    assert_eq!(EditDiff::from_file(&input, after, EditSide::Before), None);
}

#[test]
fn replace_all_and_numbered_lines_change_every_place_they_name() {
    let before = numbered(1..=12, |n| format!("row {n}\r\n"));
    let input = json!({"path": "f", "changes": [
        {"range": {"start": 2, "end": 3}, "text": "two\n"},
        {"old_str": "row 1", "new_str": "line 1", "replace_all": true},
    ]});
    let diff = EditDiff::from_file(&input, &before, EditSide::Before).unwrap();
    assert_eq!((diff.added, diff.removed), (5, 6));
    let past = json!({"path": "f", "range": {"start": 9, "end": 40}, "text": "x\n"});
    assert_eq!(EditDiff::from_file(&past, &before, EditSide::Before), None);
}

#[test]
fn a_wide_diff_shows_both_sides_next_to_each_other() {
    let diff = between("a\nold one\nb\n", "a\nnew one\nmore\nb\n");
    assert_eq!(
        text(&drawn(&diff, 60, true)),
        [
            "1   a                        \u{2502} 1   a",
            "2 - old one                  \u{2502} 2 + new one",
            "                             \u{2502} 3 + more",
            "3   b                        \u{2502} 4   b",
        ]
    );
    let added = between("a\n", "a\nb\n");
    assert_eq!(text(&drawn(&added, 60, true)), ["1   a", "2 + b"]);
}

#[test]
fn changed_words_stand_out_inside_their_line() {
    let diff = between("call(first, x);\n", "call(second, x);\n");
    let lines = drawn(&diff, 60, false);
    assert_eq!(marked(&lines[0]), ["first"]);
    assert_eq!(marked(&lines[1]), ["second"]);
}

#[test]
fn a_change_of_blanks_alone_stands_out() {
    let lines = drawn(&between("  a;\n", "      a;\n"), 60, false);
    assert_eq!(marked(&lines[1]), ["      "]);
}

#[test]
fn a_theme_without_colors_underlines_changed_words() {
    let theme = Theme {
        bg: Color::Reset,
        success_fg: Color::Reset,
        tool_error_rule: Color::Reset,
        ..Theme::default()
    };
    let look = DiffLook {
        theme: &theme,
        width: 60,
        split: false,
        wrap: true,
        extension: Some("rs"),
    };
    let diff = between("let a = 1;\n", "let a = 2;\n");
    let lines = edit_rows(&diff, 0..2, &look);
    assert_eq!(text(&lines), ["1 - let a = 1;", "1 + let a = 2;"]);
    let word = lines[1].spans.iter().find(|span| span.content == "2");
    let style = word.unwrap().style;
    assert!(style.add_modifier.contains(Modifier::UNDERLINED));
    assert_eq!(style.bg, None);
}

#[test]
fn control_characters_show_as_escapes_and_long_lines_wrap_under_their_text() {
    let diff = between("", "a\u{0}\u{1b}[31mb\tc\n");
    let rows = text(&drawn(&diff, 80, false));
    assert_eq!(rows, ["1 + a\\u{0}\\u{1b}[31mb    c"]);
    let diff = between("", &format!("{}\n", "word ".repeat(20)));
    let rows = drawn(&diff, 44, false);
    assert!(rows.len() > 1);
    assert!(rows.iter().all(|row| row.width() <= 44));
    assert!(text(&rows)[1].starts_with("    word"));
}

#[test]
fn a_large_diff_opens_by_pages_that_cover_every_line() {
    let new = numbered(0..5200, |n| format!("line {n}\n"));
    let diff = between("", &new);
    assert_eq!(diff.pages(), 11);
    assert_eq!(diff.page(0), 0..500);
    assert_eq!(diff.page(10), 5000..5200);
    assert_eq!(diff.page(99), 5000..5200);
    let small = between("", "a\nb\n");
    assert_eq!((small.pages(), small.page(0)), (1, 0..2));
}

#[test]
fn a_page_in_the_middle_keeps_the_line_numbers() {
    let new = numbered(1..=3000, |n| format!("line {n}\n"));
    let diff = between("", &new);
    let look = DiffLook {
        theme: &Theme::default(),
        width: 60,
        split: false,
        wrap: true,
        extension: None,
    };
    assert_eq!(
        text(&edit_rows(&diff, 1500..1501, &look)),
        ["1501 + line 1501"]
    );
}

#[test]
fn replaced_lines_nobody_kept_are_named() {
    let input = json!({"path": "f", "range": {"start": 3, "end": 1202}, "text": "new\n"});
    let diff = EditDiff::from_input(&input);
    assert_eq!((diff.added, diff.removed), (1, 1200));
    let note = diff.note.as_deref();
    assert_eq!(note, Some("The 1,200 replaced lines are not shown."));
    assert_eq!(text(&drawn(&diff, 60, false)), ["3 + new"]);
}

/// The time to draw a folded edit that changes `lines` lines, the best of
/// many runs.
fn first_paint(lines: usize) -> std::time::Duration {
    use crate::buffer::Buffer;
    use crate::view::{Emphasis, build_block_lines, registry};

    let half = lines / 2;
    let side = |sign: &str, word: &str| -> String {
        numbered(0..half, |n| format!("{sign}{word} line {n}\n"))
    };
    let head = format!("--- a/f.rs\n+++ b/f.rs\n@@ -1,{half} +1,{half} @@\n");
    let unified = head + &side("-", "old") + &side("+", "new");
    let input = json!({"path": "f.rs", "old_str": side("", "old"), "new_str": side("", "new")});
    let mut buffer = Buffer::new();
    buffer.push_tool_call("c1", "edit", input);
    buffer.set_edit_result("c1", Some(&json!({"diff": unified})));
    buffer.push_tool_result("c1", "edited", false);
    let topology = buffer.tool_topology();
    let blocks = kage_core::sync::read(registry::global());
    let paint = || {
        let started = std::time::Instant::now();
        let rows = build_block_lines(&buffer, 0, 120, &topology, Emphasis::None, &blocks);
        let took = started.elapsed();
        assert!((12..20).contains(&rows.len()), "{rows:?}");
        took
    };
    (0..200).map(|_| paint()).min().unwrap()
}

/// A diff of a million lines takes at most 1.5 times as long to draw as
/// one of a thousand. On 2026-12-31 a release build took 41 us for each
/// size, and the largest ratio was 1.02.
#[test]
#[ignore = "a timing, meant for a release build on an idle machine"]
fn the_first_paint_does_not_grow_with_the_diff() {
    let small = first_paint(1_000);
    for lines in [10_000, 100_000, 1_000_000] {
        let took = first_paint(lines);
        let ratio = took.as_secs_f64() / small.as_secs_f64();
        eprintln!("{lines} lines: {took:?}, {ratio:.2} times 1,000 lines ({small:?})");
        assert!(ratio <= 1.5, "{lines} lines: {ratio:.2}");
    }
}
