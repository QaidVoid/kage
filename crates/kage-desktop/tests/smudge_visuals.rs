//! Pure checks for the transcript and composer visuals.
//!
//! These cover the user bubble shape, the tool card titles and chips, the
//! thinking and progress labels, the composer placeholder and hint, and the
//! model and cost labels. No window and no reactive runtime is needed.

use std::time::Duration;

use kage_client::ToolCallItem;
use kage_client::wire::{
    ContentBlock, DiffContent, MessageChunk, ToolCallContent, ToolCallStatus, ToolKind,
};
use kage_desktop::smudge_app::composer::{
    COMPOSER_HINT, COMPOSER_PLACEHOLDER, cost_gauge_label, model_dropdown_label, model_name_label,
    progress_chip_text,
};
use kage_desktop::smudge_app::transcript::{
    USER_BUBBLE_BACKGROUND, meta_chips, thinking_label, tool_card_title, user_bubble_align,
    user_bubble_text,
};
use serde_json::json;
use smudge::prelude::Align;

/// A tool call with the given title, input, content and measured duration.
fn call(
    title: &str,
    input: Option<serde_json::Value>,
    content: Vec<ToolCallContent>,
    took_ms: Option<u64>,
) -> ToolCallItem {
    ToolCallItem {
        tool_call_id: "call-1".to_owned(),
        title: title.to_owned(),
        name: None,
        locations: None,
        kind: ToolKind::Other,
        status: ToolCallStatus::Completed,
        input,
        swarm: None,
        content,
        raw_output: None,
        took_ms,
    }
}

/// A text output chunk, as a read or shell call streams it.
fn text_chunk(text: &str) -> ToolCallContent {
    ToolCallContent::Content(MessageChunk {
        content: ContentBlock::text(text),
        meta: None,
    })
}

/// A diff chunk, as an edit or write call reports it.
fn diff_chunk(new_text: &str) -> ToolCallContent {
    ToolCallContent::Diff(DiffContent {
        path: "main.rs".to_owned(),
        old_text: None,
        new_text: new_text.to_owned(),
    })
}

#[test]
fn user_turns_are_right_aligned_text_bubbles() {
    let content = vec![
        ContentBlock::text("first line"),
        ContentBlock::text("second line"),
    ];
    assert_eq!(user_bubble_text(&content), "first line\nsecond line");
    assert_eq!(user_bubble_align(), Align::End);
    assert_eq!(USER_BUBBLE_BACKGROUND.0, "surface_hover");
}

#[test]
fn tool_card_titles_name_the_verb_and_target() {
    let read = call(
        "read",
        Some(json!({ "path": "/workspace/main.rs" })),
        Vec::new(),
        None,
    );
    assert_eq!(tool_card_title(&read), "Read main.rs");

    let edit = call(
        "edit",
        Some(json!({ "path": "/workspace/main.rs" })),
        Vec::new(),
        None,
    );
    assert_eq!(tool_card_title(&edit), "Edited main.rs");

    let todo = call("todo_list", None, Vec::new(), None);
    assert_eq!(tool_card_title(&todo), "Updated todos");

    let shell = call(
        "shell",
        Some(json!({ "command": "cargo test" })),
        Vec::new(),
        None,
    );
    assert_eq!(tool_card_title(&shell), "Ran cargo test");

    let custom = call("custom", None, Vec::new(), None);
    assert_eq!(tool_card_title(&custom), "Custom");
}

#[test]
fn metadata_chips_count_lines_and_duration() {
    let read = call(
        "read",
        Some(json!({ "path": "main.rs" })),
        vec![text_chunk("one\ntwo\nthree\nfour\n")],
        None,
    );
    assert_eq!(
        meta_chips(&read, Some(Duration::from_secs(1))),
        vec!["4 lines".to_owned(), "1s".to_owned()]
    );

    let edit = call(
        "edit",
        Some(json!({ "path": "main.rs" })),
        vec![diff_chunk("a\nb\nc\n")],
        None,
    );
    assert_eq!(
        meta_chips(&edit, Some(Duration::from_millis(300))),
        vec!["3 lines".to_owned(), "<1s".to_owned()]
    );

    let todo = call(
        "todo_list",
        Some(json!({
            "todos": [
                { "title": "one", "status": "done" },
                { "title": "two", "status": "pending" },
                { "title": "three", "status": "in_progress" }
            ]
        })),
        Vec::new(),
        None,
    );
    assert_eq!(meta_chips(&todo, None), vec!["1/3".to_owned()]);
}

#[test]
fn thinking_labels_read_as_sentences() {
    assert_eq!(
        thinking_label(Some(Duration::from_secs(1))),
        "Thought for 1s"
    );
    assert_eq!(
        thinking_label(Some(Duration::from_millis(300))),
        "Thought for <1s"
    );
    assert_eq!(thinking_label(None), "Thinking");
}

#[test]
fn progress_chip_text_counts_todos() {
    assert_eq!(
        progress_chip_text(1, 3, false).as_deref(),
        Some("Progress 1/3")
    );
    assert_eq!(
        progress_chip_text(0, 0, true).as_deref(),
        Some("Progress running")
    );
    assert_eq!(progress_chip_text(0, 0, false), None);
}

#[test]
fn composer_placeholder_matches_the_reference() {
    assert_eq!(
        COMPOSER_PLACEHOLDER,
        "Ask kage anything, @ to mention, / for commands"
    );
}

#[test]
fn model_and_cost_labels_follow_the_store() {
    assert_eq!(model_dropdown_label(None), "Default");
    assert_eq!(model_dropdown_label(Some("GLM 4.7")), "GLM 4.7");
    assert_eq!(model_dropdown_label(Some("  ")), "Default");
    assert_eq!(model_name_label(None), "");
    assert_eq!(model_name_label(Some("GLM 4.7")), "GLM 4.7");
    assert_eq!(cost_gauge_label(0.06), "6%");
    assert_eq!(cost_gauge_label(1.5), "100%");
    assert_eq!(cost_gauge_label(-0.5), "0%");
}

#[test]
fn composer_hint_strip_names_the_keys() {
    assert_eq!(COMPOSER_HINT, "Enter send  Shift+Enter newline");
}
