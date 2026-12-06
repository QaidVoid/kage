//! Headless checks for the smudge workbench: the tab strip's names and
//! order, the pane empty states, the split ratio helper, the file tree's
//! row labels and the terminal line extraction. None of these needs a
//! window.

use kage_client::wire::{
    ContentBlock, DiffContent, FsEntry, FsKind, FsListResult, MessageChunk, ToolCallContent,
    ToolCallStatus, ToolKind,
};
use kage_client::{ToolCallItem, TranscriptItem};
use kage_desktop::smudge_app::brand::{icon_bytes, icon_path};
use kage_desktop::smudge_app::bridge::{
    DEFAULT_SIDEBAR_RATIO, DEFAULT_WORKBENCH_RATIO, clamp_ratio,
};
use kage_desktop::smudge_app::controls::{
    CLOSE_GLYPH, TAB_HEIGHT, TAB_ICONS, TABS, WORKBENCH_WIDTH, tab_icon, tab_label,
};
use kage_desktop::smudge_app::workbench::{
    ChangeEntry, EmptyKind, FileRow, change_entries, changes_header, diff_chip_text, diff_chips,
    diff_stat_text, fetch_entries, fetch_paragraphs, file_row_label, file_rows, select_on_press,
    terminal_lines,
};
use serde_json::json;

/// Tool call for the fixtures below.
fn call(id: &str, kind: ToolKind, title: &str) -> ToolCallItem {
    ToolCallItem {
        tool_call_id: id.to_owned(),
        name: None,
        locations: None,
        title: title.to_owned(),
        kind,
        status: ToolCallStatus::Completed,
        content: Vec::new(),
        raw_output: None,
        input: None,
        swarm: None,
        took_ms: None,
    }
}

/// One text content block, as the shell tool streams its output.
fn content(text: &str) -> ToolCallContent {
    ToolCallContent::Content(kage_client::wire::MessageChunk {
        content: ContentBlock::Text(kage_client::wire::TextContent {
            text: text.to_owned(),
        }),
        meta: None,
    })
}

#[test]
fn the_five_tabs_have_their_names_in_head_order() {
    assert_eq!(TABS, ["Changes", "Files", "Agents", "Terminal", "Browser"]);
    assert_eq!(TABS.len(), 5);
    assert_eq!(TABS.first(), Some(&"Changes"));
    assert_eq!(TABS.last(), Some(&"Browser"));
    assert_eq!(tab_label(4), Some("Browser"), "the egui head's fifth tab");
}

#[test]
fn each_tab_leads_with_its_icon_in_the_same_order() {
    assert_eq!(
        TAB_ICONS,
        ["file-diff", "folder", "users", "terminal", "globe"]
    );
    assert_eq!(TAB_ICONS.len(), TABS.len());
    assert_eq!(tab_label(0), Some("Changes"));
    assert_eq!(tab_icon(0), Some("file-diff"));
    assert_eq!(tab_icon(1), Some("folder"));
    assert_eq!(tab_icon(2), Some("users"));
    assert_eq!(tab_icon(3), Some("terminal"));
    assert_eq!(tab_label(4), Some("Browser"));
    assert_eq!(tab_icon(4), Some("globe"));
    assert_eq!(tab_label(5), None);
    assert_eq!(tab_icon(5), None);
    assert_eq!(CLOSE_GLYPH, "\u{d7}");
    assert_eq!(TAB_HEIGHT, 30.0, "the egui tab strip's height");
}

#[test]
fn every_tab_icon_name_maps_to_a_real_asset() {
    for name in TAB_ICONS {
        let path = icon_path(name);
        assert!(path.starts_with("../../assets/icons/"), "{name}: {path}");
        assert!(path.ends_with(".svg"), "{name}: {path}");
        assert!(!path.contains("circle.svg"), "{name} must not fall back");
        assert!(
            icon_bytes(name).starts_with(b"<svg"),
            "{name} must rasterize a real icon"
        );
    }
    // The three new names keep their own asset, not a shared fallback.
    assert_eq!(icon_path("file-diff"), "../../assets/icons/file-diff.svg");
    assert_eq!(icon_path("users"), "../../assets/icons/users.svg");
    assert_eq!(icon_path("terminal"), "../../assets/icons/terminal.svg");
    assert!(icon_bytes("file-diff") != icon_bytes("users"));
}

/// An edit call like the replay's: the path and the two texts live in
/// `input`, with no `Diff` content block.
fn raw_edit(id: &str, path: &str, old: &str, new: &str) -> ToolCallItem {
    ToolCallItem {
        input: Some(json!({
            "path": path,
            "oldText": old,
            "newText": new,
        })),
        ..call(id, ToolKind::Edit, "edit")
    }
}

/// An edit call whose engine reported structured diff content.
fn diff_edit(id: &str, path: &str, old: &str, new: &str) -> ToolCallItem {
    ToolCallItem {
        content: vec![ToolCallContent::Diff(DiffContent {
            path: path.to_owned(),
            old_text: (!old.is_empty()).then(|| old.to_owned()),
            new_text: new.to_owned(),
        })],
        ..call(id, ToolKind::Edit, "edit")
    }
}

#[test]
fn a_replay_edit_is_extracted_from_its_raw_input() {
    let items = [TranscriptItem::ToolCall(raw_edit(
        "call-edit",
        "src/main.rs",
        "let n: Option<String> = None;",
        "let Some(n) = n else { return; };",
    ))];
    let changes: Vec<ChangeEntry> = change_entries(&items);
    assert_eq!(changes.len(), 1, "the replay's one edited file");
    assert_eq!(changes[0].path, "src/main.rs");
    assert_eq!(changes[0].call_id, "call-edit");
    assert_eq!((changes[0].add, changes[0].del), (1, 1), "one line swapped");
    assert!(!changes[0].created);
}

#[test]
fn a_structured_diff_counts_only_the_replaced_middle() {
    let items = [
        TranscriptItem::ToolCall(diff_edit(
            "c1",
            "src/main.rs",
            "same\nold\nsame",
            "same\nnew1\nnew2\nsame",
        )),
        TranscriptItem::ToolCall(diff_edit("c2", "new.rs", "", "x\ny")),
        TranscriptItem::ToolCall(call("c3", ToolKind::Read, "read")),
    ];
    let changes = change_entries(&items);
    assert_eq!(changes.len(), 2, "only edit calls make change rows");
    assert_eq!((changes[0].add, changes[0].del), (2, 1));
    assert_eq!((changes[1].add, changes[1].del), (2, 0));
    assert!(changes[1].created, "no old text means the file is new");
}

#[test]
fn repeated_edits_of_one_path_fold_into_one_row() {
    let items = [
        TranscriptItem::ToolCall(raw_edit("c1", "a.rs", "one\n", "two\n")),
        TranscriptItem::ToolCall(raw_edit("c2", "a.rs", "two\n", "three\nfour\n")),
        TranscriptItem::ToolCall(raw_edit("c3", "b.rs", "x\n", "y\n")),
    ];
    let changes = change_entries(&items);
    assert_eq!(changes.len(), 2);
    assert_eq!(changes[0].path, "a.rs");
    assert_eq!((changes[0].add, changes[0].del), (3, 2));
}

#[test]
fn a_unified_diff_in_text_supplies_the_stats_when_input_has_none() {
    let call = ToolCallItem {
        content: vec![ToolCallContent::Content(MessageChunk {
            content: ContentBlock::text("--- a/a.rs\n+++ b/a.rs\n@@ -1 +1 @@\n-old\n+new\n"),
            meta: None,
        })],
        ..call("c1", ToolKind::Edit, "edit")
    };
    let changes = change_entries(&[TranscriptItem::ToolCall(call)]);
    assert_eq!(changes.len(), 1);
    assert_eq!(changes[0].path, "edit", "no path in the input or diff");
    assert_eq!((changes[0].add, changes[0].del), (1, 1));
}

#[test]
fn change_header_and_stats_match_the_reference_panel() {
    assert_eq!(changes_header(1), "1 FILE CHANGED");
    assert_eq!(changes_header(2), "2 FILES CHANGED");
    assert_eq!(diff_stat_text(8, 0), "+8");
    assert_eq!(diff_stat_text(3, 2), "+3 -2");
    assert_eq!(diff_stat_text(0, 4), "-4");
    assert_eq!(diff_stat_text(0, 0), "");
}

#[test]
fn the_header_paints_total_additions_and_deletions_as_chips() {
    // The replay fixture has one edit, +1 -1: the header reads "1 FILE
    // CHANGED" with a green "+1" chip and a red "-1" chip at the right.
    let items = [TranscriptItem::ToolCall(raw_edit(
        "call-edit",
        "src/main.rs",
        "let n: Option<String> = None;",
        "let Some(n) = n else { return; };",
    ))];
    let changes = change_entries(&items);
    let add: usize = changes.iter().map(|entry| entry.add).sum();
    let del: usize = changes.iter().map(|entry| entry.del).sum();
    assert_eq!(changes_header(changes.len()), "1 FILE CHANGED");
    assert_eq!(
        diff_chips(add, del),
        ["+1", "-1"],
        "two chips, not one text"
    );
}

#[test]
fn additions_and_deletions_format_as_signed_chips_and_skip_zero() {
    assert_eq!(diff_chips(8, 0), ["+8"], "no red chip at zero deletions");
    assert_eq!(diff_chips(0, 4), ["-4"], "no green chip at zero additions");
    assert_eq!(diff_chips(3, 2), ["+3", "-2"]);
    assert!(diff_chips(0, 0).is_empty());
    assert_eq!(diff_chip_text(8, true), "+8");
    assert_eq!(diff_chip_text(1, false), "-1");
}

#[test]
fn pressing_the_file_row_and_select_choose_the_same_entry() {
    // Both the full-width file band and the Select row write the row's id
    // to the same signal; neither clears it when already chosen.
    let id = "call-edit";
    assert_eq!(select_on_press(None, id).as_deref(), Some(id));
    assert_eq!(select_on_press(Some("other"), id).as_deref(), Some(id));
    assert_eq!(select_on_press(Some(id), id).as_deref(), Some(id));
    let chosen = select_on_press(None, id);
    assert!(chosen.is_some_and(|chosen| chosen == id));
}

#[test]
fn the_close_button_clears_the_open_signal_and_tab_selection_survives() {
    use smudge::core::reactive::{RwSignal, prelude::*};

    // The overlay opens while this signal is true and the X writes false
    // to it, the same binding the view uses.
    let open = RwSignal::new(true);
    let tab = RwSignal::new(0usize);
    assert!(open.get());
    open.set(false);
    assert!(!open.get(), "the X closes the overlay");
    assert_eq!(tab.get(), 0, "closing leaves the selected tab alone");

    tab.set(3);
    assert_eq!(tab.get(), 3);
    assert_eq!(tab_label(tab.get()), Some("Terminal"));
    assert_eq!(WORKBENCH_WIDTH, 460.0);
    assert_eq!(CLOSE_GLYPH, "\u{d7}");
}

#[test]
fn the_empty_states_name_their_pane() {
    assert!(EmptyKind::NoSession.text().contains("Start a session"));
    assert_eq!(
        EmptyKind::NoChanges.text(),
        "No file changes in this session yet."
    );
    assert!(
        EmptyKind::Listing
            .text()
            .contains("Listing the session workdir")
    );
    assert_eq!(
        EmptyKind::NoFiles.text(),
        "The workdir has no files to show."
    );
    assert!(EmptyKind::NoAgents.text().contains("No agents yet"));
    assert_eq!(
        EmptyKind::NoTerminal.text(),
        "Shell commands and their output collect here."
    );
    assert!(EmptyKind::NoFetches.text().contains("fetches"));
    assert_ne!(EmptyKind::NoSession.text(), EmptyKind::NoAgents.text());
}

#[test]
fn the_default_ratios_leave_room_for_both_panes() {
    assert!((0.0..=1.0).contains(&DEFAULT_SIDEBAR_RATIO));
    assert!((0.0..=1.0).contains(&DEFAULT_WORKBENCH_RATIO));
    assert_eq!(
        clamp_ratio(DEFAULT_SIDEBAR_RATIO, 0.0, 0.0),
        DEFAULT_SIDEBAR_RATIO
    );
    assert_eq!(
        clamp_ratio(DEFAULT_WORKBENCH_RATIO, 0.0, 0.0),
        DEFAULT_WORKBENCH_RATIO
    );
}

#[test]
fn clamp_ratio_holds_the_lower_bound() {
    assert_eq!(clamp_ratio(-1.0, 0.2, 0.2), 0.2);
    assert_eq!(clamp_ratio(0.1, 0.3, 0.1), 0.3);
    assert_eq!(clamp_ratio(f32::NAN, 0.25, 0.25), 0.25);
}

#[test]
fn clamp_ratio_holds_the_upper_bound() {
    assert_eq!(clamp_ratio(2.0, 0.1, 0.2), 0.8);
    assert_eq!(clamp_ratio(0.9, 0.0, 0.4), 0.6);
    assert_eq!(clamp_ratio(1.0, 0.5, 0.5), 0.5);
}

#[test]
fn clamp_ratio_keeps_values_inside_the_bounds() {
    assert_eq!(clamp_ratio(0.5, 0.1, 0.2), 0.5);
    assert_eq!(clamp_ratio(0.3, 0.1, 0.4), 0.3);
}

#[test]
fn a_file_row_names_its_depth_and_kind() {
    let listing = FsListResult {
        entries: vec![
            FsEntry {
                path: "src".to_owned(),
                kind: FsKind::Directory,
                size: 0,
            },
            FsEntry {
                path: "src/main.rs".to_owned(),
                kind: FsKind::File,
                size: 4301,
            },
        ],
        truncated: false,
    };
    let rows: Vec<FileRow> = file_rows(&listing);
    assert_eq!(rows.len(), 2);
    assert_eq!(rows[0].name, "src");
    assert_eq!(rows[0].depth, 0);
    assert!(rows[0].folder);
    assert_eq!(file_row_label(&rows[0]), "src/");
    assert_eq!(rows[1].name, "main.rs");
    assert_eq!(rows[1].depth, 1);
    assert!(!rows[1].folder);
    assert_eq!(file_row_label(&rows[1]), "  main.rs  (4.2 KB)");
}

#[test]
fn a_terminal_line_takes_its_command_and_output_from_a_fixture() {
    let run = ToolCallItem {
        content: vec![content("stdout:\nline one\nline two\nexit: 0")],
        input: Some(json!({"command": "  cargo test  "})),
        raw_output: Some(json!({"exitCode": 0})),
        ..call("c1", ToolKind::Execute, "shell")
    };
    let other = call("c2", ToolKind::Read, "read");
    let lines = terminal_lines(&[
        TranscriptItem::ToolCall(run),
        TranscriptItem::ToolCall(other),
    ]);
    assert_eq!(lines.len(), 1, "only execute calls make terminal lines");
    assert_eq!(lines[0].command, "cargo test", "the command is trimmed");
    assert_eq!(lines[0].output, "line one\nline two", "the framing drops");
    assert_eq!(lines[0].exit, Some(0));
    assert_eq!(lines[0].phase, "Done");
}

#[test]
fn a_terminal_line_reports_a_failure_and_a_running_call() {
    let failed = ToolCallItem {
        status: ToolCallStatus::Failed,
        raw_output: Some(json!({"exit_code": 2})),
        ..call("c1", ToolKind::Execute, "shell")
    };
    let running = ToolCallItem {
        status: ToolCallStatus::InProgress,
        ..call("c2", ToolKind::Execute, "shell")
    };
    let lines = terminal_lines(&[
        TranscriptItem::ToolCall(failed),
        TranscriptItem::ToolCall(running),
    ]);
    assert_eq!(lines[0].exit, Some(2));
    assert_eq!(lines[0].phase, "Failed");
    assert_eq!(lines[1].phase, "Running");
    assert_eq!(lines[1].output, "");
}

#[test]
fn a_fetched_page_names_its_final_url_and_splits_its_text() {
    let page = ToolCallItem {
        content: vec![content("# Title\n\nfirst paragraph\n\nsecond paragraph")],
        raw_output: Some(json!({"url": "https://example.com/final"})),
        ..call("c1", ToolKind::Fetch, "https://example.com/start")
    };
    let entries = fetch_entries(&[TranscriptItem::ToolCall(page)]);
    assert_eq!(entries.len(), 1);
    assert_eq!(entries[0].url, "https://example.com/final");
    assert_eq!(
        fetch_paragraphs(&entries[0].text),
        ["# Title", "first paragraph", "second paragraph"]
    );
}
