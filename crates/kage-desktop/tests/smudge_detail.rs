//! Pure checks for the transcript detail rows.
//!
//! These cover the diff parser, the plan and todo extraction, the
//! numbered approval choices and the fold state. No window and no
//! reactive runtime is needed.

use kage_client::wire::{
    PermissionOption, PermissionOptionKind, QuestionChoice, QuestionPrompt, ToolCallStatus,
    ToolKind,
};
use kage_client::{PermissionAsk, RequestId, ToolCallItem};
use kage_desktop::smudge_app::detail::{
    DigitAction, FoldState, digit_action, is_unified_diff, numbered_options, parse_unified,
    plan_title, todos_of_call, todos_of_plan,
};
use serde_json::json;

/// A permission ask with the given options and no question.
fn ask(options: Vec<PermissionOption>) -> PermissionAsk {
    PermissionAsk {
        request_id: RequestId::Number(7),
        tool_call: kage_client::wire::ToolCallUpdate {
            tool_call_id: "call-1".to_owned(),
            title: Some("shell".to_owned()),
            ..kage_client::wire::ToolCallUpdate::default()
        },
        options,
        plan: None,
        question: None,
    }
}

/// One offered permission option.
fn option(id: &str, name: &str, kind: PermissionOptionKind) -> PermissionOption {
    PermissionOption {
        option_id: id.to_owned(),
        name: name.to_owned(),
        kind,
    }
}

/// A `todo_list` call carrying `todos`.
fn todo_call(todos: serde_json::Value) -> ToolCallItem {
    ToolCallItem {
        tool_call_id: "call-2".to_owned(),
        title: "todo_list".to_owned(),
        name: None,
        locations: None,
        kind: ToolKind::Other,
        status: ToolCallStatus::Completed,
        input: Some(json!({ "todos": todos })),
        swarm: None,
        content: Vec::new(),
        raw_output: None,
        took_ms: None,
    }
}

#[test]
fn a_valid_unified_patch_parses() {
    let patch = "--- a/main.rs\n+++ b/main.rs\n@@ -1,2 +1,2 @@\n-let count = 1;\n+let count = 2;\n let name = \"x\";\n";
    assert!(is_unified_diff(patch));
    assert!(parse_unified(patch).is_ok());
}

#[test]
fn a_truncated_hunk_is_rejected() {
    let patch = "@@ -1,3 +1,3 @@\n-let count = 1;\n+let count = 2;\n";
    assert!(is_unified_diff(patch));
    assert!(parse_unified(patch).is_err());
}

#[test]
fn plain_text_is_not_a_diff() {
    let text = "let count = 1;\nlet count = 2;\n";
    assert!(!is_unified_diff(text));
}

#[test]
fn a_malformed_hunk_heading_is_rejected() {
    let patch = "@@ -x +1 @@\n-old\n+new\n";
    assert!(parse_unified(patch).is_err());
}

#[test]
fn todos_come_from_a_todo_list_call() {
    let call = todo_call(json!([
        { "title": "Read the model", "status": "completed" },
        { "title": "Write the row", "status": "in_progress" },
        { "title": "Run the tests", "status": "pending" },
        { "title": "Ship it", "status": "failed" }
    ]));
    let todos = todos_of_call(&call).expect("a todo_list call carries todos");
    assert_eq!(todos.len(), 4);
    assert_eq!(todos[0].text, "Read the model");
    assert_eq!(todos[0].state.marker(), "[x]");
    assert_eq!(todos[1].state.marker(), "[~]");
    assert_eq!(todos[2].state.marker(), "[ ]");
    assert_eq!(todos[3].state.marker(), "[!]");
}

#[test]
fn a_plan_update_becomes_todo_rows() {
    let entries = vec![
        json!({ "content": "Survey the store", "status": "completed" }),
        json!({ "content": "Add the detail module", "status": "in_progress" }),
    ];
    let todos = todos_of_plan(&entries);
    assert_eq!(todos.len(), 2);
    assert_eq!(todos[0].text, "Survey the store");
    assert_eq!(todos[0].state.marker(), "[x]");
    assert_eq!(todos[1].text, "Add the detail module");
    assert_eq!(todos[1].state.marker(), "[~]");
}

#[test]
fn approval_choices_all_draw_and_the_first_nine_are_numbered() {
    let options: Vec<PermissionOption> = (1..=12)
        .map(|index| {
            option(
                &format!("opt-{index}"),
                &format!("Choice {index}"),
                PermissionOptionKind::AllowOnce,
            )
        })
        .collect();
    let labels = numbered_options(&ask(options));
    // Every option is reachable by click; only nine have digit keys.
    assert_eq!(labels.len(), 12);
    assert_eq!(labels[0], "1. Choice 1");
    assert_eq!(labels[8], "9. Choice 9");
    assert_eq!(labels[9], "Choice 10");
    assert_eq!(labels[11], "Choice 12");
}

#[test]
fn every_option_draws_and_only_the_first_nine_are_numbered() {
    use kage_desktop::smudge_app::detail::{is_reject_option, option_label};

    assert_eq!(option_label(0, "Allow once"), "1. Allow once");
    assert_eq!(option_label(8, "Deny"), "9. Deny");
    assert_eq!(option_label(9, "Allow always"), "Allow always");
    assert!(is_reject_option(PermissionOptionKind::RejectOnce));
    assert!(is_reject_option(PermissionOptionKind::RejectAlways));
    assert!(!is_reject_option(PermissionOptionKind::AllowOnce));
}

#[test]
fn digits_answer_a_plain_ask_and_toggle_a_multi_select_question() {
    let plain = ask(vec![
        option("a", "Allow", PermissionOptionKind::AllowOnce),
        option("b", "Reject", PermissionOptionKind::RejectOnce),
    ]);
    assert_eq!(digit_action(1, &plain), Some(DigitAction::Answer(0)));
    assert_eq!(digit_action(2, &plain), Some(DigitAction::Answer(1)));
    assert_eq!(digit_action(3, &plain), None);

    let mut question = ask(Vec::new());
    question.question = Some(QuestionPrompt {
        header: "Pick".to_owned(),
        question: "Which ones?".to_owned(),
        options: vec![
            QuestionChoice {
                label: "One".to_owned(),
                description: String::new(),
            },
            QuestionChoice {
                label: "Two".to_owned(),
                description: String::new(),
            },
        ],
        multi_select: true,
    });
    assert_eq!(digit_action(1, &question), Some(DigitAction::Toggle(0)));
    assert_eq!(digit_action(2, &question), Some(DigitAction::Toggle(1)));
    assert_eq!(digit_action(3, &question), None);
}

#[test]
fn digits_answer_a_single_select_question() {
    let mut question = ask(Vec::new());
    question.question = Some(QuestionPrompt {
        header: "Pick".to_owned(),
        question: "Which one?".to_owned(),
        options: vec![
            QuestionChoice {
                label: "One".to_owned(),
                description: String::new(),
            },
            QuestionChoice {
                label: "Two".to_owned(),
                description: String::new(),
            },
        ],
        multi_select: false,
    });
    assert_eq!(digit_action(1, &question), Some(DigitAction::Answer(0)));
    assert_eq!(digit_action(2, &question), Some(DigitAction::Answer(1)));
    assert_eq!(digit_action(3, &question), None);
}

#[test]
fn fold_state_toggles_and_folds_every_row() {
    let mut fold = FoldState::default();
    assert!(!fold.is_open(3));
    fold.toggle(3);
    assert!(fold.is_open(3));
    fold.toggle(3);
    assert!(!fold.is_open(3));

    fold.toggle(1);
    fold.toggle(2);
    fold.fold_all();
    assert!(!fold.is_open(1));
    assert!(!fold.is_open(2));

    fold.unfold_all();
    assert!(fold.is_open(1));
    assert!(fold.is_open(99));
    assert!(fold.all_open());

    fold.toggle(5);
    assert!(!fold.all_open());
    assert!(fold.is_open(5));
    assert!(!fold.is_open(1));
}

#[test]
fn a_plan_title_comes_from_its_first_heading() {
    assert_eq!(
        plan_title("# Fix the null check\n\nDetails."),
        "Fix the null check"
    );
    assert_eq!(plan_title("No heading here."), "Plan");
}
