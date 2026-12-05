//! Headless checks for the smudge workbench: the tab strip's names and
//! order, the pane empty states, the split ratio helper, the file tree's
//! row labels and the terminal line extraction. None of these needs a
//! window.

use kage_client::wire::{
    ContentBlock, FsEntry, FsKind, FsListResult, ToolCallContent, ToolCallStatus, ToolKind,
};
use kage_client::{ToolCallItem, TranscriptItem};
use kage_desktop::smudge_app::bridge::{
    DEFAULT_SIDEBAR_RATIO, DEFAULT_WORKBENCH_RATIO, clamp_ratio,
};
use kage_desktop::smudge_app::controls::TABS;
use kage_desktop::smudge_app::workbench::{
    EmptyKind, FileRow, fetch_entries, fetch_paragraphs, file_row_label, file_rows, terminal_lines,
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
    assert_eq!(TABS, ["Changes", "Files", "Agents", "Terminal", "Fetched"]);
    assert_eq!(TABS.len(), 5);
    assert_eq!(TABS.first(), Some(&"Changes"));
    assert_eq!(TABS.last(), Some(&"Fetched"));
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
