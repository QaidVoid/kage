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
use kage_desktop::ui::composer::{
    COMPOSER_HINT, COMPOSER_PLACEHOLDER, cost_gauge_label, model_name_label, progress_chip_text,
};
use kage_desktop::ui::transcript::{
    Meta, USER_BUBBLE_BACKGROUND, meta_chips, thinking_label, tool_card_subtitle, tool_card_title,
    user_bubble_align, user_bubble_text,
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
    // The user bubble takes kage's own bubble role, not a generic hover.
    assert_eq!(USER_BUBBLE_BACKGROUND.0, "kage_bubble");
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
    for (status, title) in [
        (ToolCallStatus::Pending, "Run cargo test"),
        (ToolCallStatus::InProgress, "Running cargo test"),
        (ToolCallStatus::Failed, "Run cargo test"),
    ] {
        let shell = ToolCallItem {
            status,
            ..shell.clone()
        };
        assert_eq!(tool_card_title(&shell), title, "it has not run");
    }

    let listed = vec![text_chunk("d docs\nf Cargo.toml")];
    let ls = call("ls", Some(json!({})), listed, None);
    assert_eq!(tool_card_title(&ls), "Listed .");
    assert_eq!(tool_card_subtitle(&ls), "");

    let questions = json!({ "questions": [{ "question": "Which port?" }, { "question": "TLS?" }] });
    let answers = vec![text_chunk(
        "The user answered:\n- Which port?: 80\n- TLS?: no",
    )];
    let asked = call("ask_user_question", Some(questions), answers, None);
    assert_eq!(tool_card_title(&asked), "Asked 2 questions Which port?");
    assert_eq!(tool_card_subtitle(&asked), "");

    let custom = call("custom", None, Vec::new(), None);
    assert_eq!(tool_card_title(&custom), "Custom");
    let of_server = call("demo.echo", None, Vec::new(), None);
    assert_eq!(tool_card_title(&of_server), "Called demo.echo");
    let in_words = call("read main.rs", None, Vec::new(), None);
    assert_eq!(tool_card_title(&in_words), "Read main.rs");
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
        vec![
            Meta::Chip("4 lines".to_owned()),
            Meta::Faint("1s".to_owned())
        ]
    );
    let part = "one\ntwo\n[Lines 1 to 2 of a file of 64.0 MB. Read on with start_line 3.]";
    let part = call("read", None, vec![text_chunk(part)], None);
    assert_eq!(
        meta_chips(&part, None),
        [Meta::Chip("Lines 1 to 2 of a file of 64.0 MB".to_owned())]
    );

    let mut running = call("shell", None, Vec::new(), None);
    running.took_ms = Some(14_000);
    assert_eq!(meta_chips(&running, None), [Meta::Faint("14s".to_owned())]);
    running.status = ToolCallStatus::InProgress;
    assert_eq!(meta_chips(&running, None), [], "it is not over yet");

    let edit = call(
        "edit",
        Some(json!({ "path": "main.rs" })),
        vec![diff_chunk("a\nb\nc\n")],
        None,
    );
    assert_eq!(
        meta_chips(&edit, Some(Duration::from_millis(300))),
        vec![Meta::Faint("<1s".to_owned())]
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
    assert_eq!(meta_chips(&todo, None), vec![Meta::Chip("1/3".to_owned())]);
}

#[test]
fn thinking_labels_read_as_sentences() {
    assert_eq!(
        thinking_label(Some(Duration::from_secs(1))),
        "Thought for 1s"
    );
    assert_eq!(
        thinking_label(Some(Duration::from_millis(300))),
        "Thought for 1s"
    );
    assert_eq!(thinking_label(None), "Thinking");
}

#[test]
fn progress_chip_text_counts_todos() {
    assert_eq!(progress_chip_text(1, 3).as_deref(), Some("Progress 1/3"));
    assert_eq!(
        progress_chip_text(0, 0),
        None,
        "no todo list, no chip, even while a run goes on"
    );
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

#[test]
fn composer_state_hints_and_builtins_follow_the_reference() {
    use kage_desktop::ui::composer::{
        EscStep, builtin_command, composer_hint, composer_placeholder, esc_step,
    };
    assert_eq!(
        composer_placeholder(true, true, true, true),
        "Queue a follow-up, or Ctrl+Enter to steer the running turn"
    );
    assert_eq!(
        composer_placeholder(false, true, false, false),
        "Describe work to split across parallel agents..."
    );
    assert_eq!(
        composer_placeholder(false, false, true, false),
        "Describe what to plan..."
    );
    assert_eq!(
        composer_placeholder(false, false, false, true),
        "Answer the open request above to keep going"
    );
    assert_eq!(
        composer_placeholder(false, false, false, false),
        COMPOSER_PLACEHOLDER
    );
    assert_eq!(composer_hint(true, false, false, false), COMPOSER_HINT);
    assert_eq!(
        composer_hint(false, false, false, false),
        "Ctrl Enter send  Enter newline"
    );
    assert_eq!(
        composer_hint(true, true, true, false),
        "Enter queue  Ctrl Enter steer  Esc Esc interrupt"
    );
    assert_eq!(
        composer_hint(true, true, true, true),
        "Press Esc again to interrupt"
    );
    assert_eq!(builtin_command("/plan on"), Some(("plan", "on")));
    assert_eq!(builtin_command("/goal"), Some(("goal", "")));
    assert_eq!(builtin_command("/new"), Some(("new", "")));
    assert_eq!(builtin_command("/compact"), None);
    assert_eq!(builtin_command("hello"), None);
    let now = std::time::Instant::now();
    let armed = Some(now - std::time::Duration::from_millis(100));
    assert_eq!(esc_step(None, now, false), EscStep::Clear);
    assert_eq!(esc_step(None, now, true), EscStep::Arm);
    assert_eq!(esc_step(armed, now, true), EscStep::Cancel);
    let stale = Some(now - std::time::Duration::from_secs(5));
    assert_eq!(esc_step(stale, now, true), EscStep::Arm);
}

#[test]
fn slash_and_mention_menus_narrow() {
    use kage_desktop::ui::composer::{CommandOrigin, SlashCommand, slash_commands};
    use kage_desktop::ui::prompt_menu::{Suggest, slash_rows, suggest_for};
    assert_eq!(
        suggest_for("/pl"),
        Some(Suggest::Slash {
            query: "pl".to_owned()
        })
    );
    assert_eq!(suggest_for("/plan on"), None);
    assert_eq!(
        suggest_for("read @src"),
        Some(Suggest::Mention {
            query: "src".to_owned(),
            at: 5
        })
    );
    assert_eq!(suggest_for("mail me@x"), None);

    let mut commands = slash_commands(&kage_desktop::store::Store::empty());
    commands.push(SlashCommand {
        name: "compact".to_owned(),
        arguments: "",
        detail: "Compact the context of a new session".to_owned(),
        origin: CommandOrigin::Agent,
    });
    let titles = |query| {
        let rows = slash_rows(&commands, query);
        rows.into_iter().map(|row| row.title).collect::<Vec<_>>()
    };
    assert_eq!(titles("").len(), 7);
    assert_eq!(titles("compa"), ["/compact"]);
    assert_eq!(
        titles("new"),
        ["/new", "/compact"],
        "a name goes before a description"
    );
}
