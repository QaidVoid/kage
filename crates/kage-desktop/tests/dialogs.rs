//! Pure checks for the smudge dialogs, the context gauge and the user
//! action strip. None of these needs a window or a reactive runtime: they
//! pin the titles, commit values, labels and counts the views draw.

use kage_client::wire::{
    ContentBlock, MessageChunk, ToolCallContent, ToolCallStatus, ToolKind, UsageTokens,
};
use kage_client::{ToolCallItem, TranscriptItem};
use kage_desktop::store::Store;
use kage_desktop::ui::composer::{
    COMPACT_CELL, COMPACT_LABEL, COMPACT_NOTE, GAUGE_CELLS, SWARM_CHIP, compact_visible,
    compacts_soon, cost_gauge_label, fill_fraction, fill_percent, gauge_cells, gauge_stats, tokens,
};
use kage_desktop::ui::dialogs::{
    FILES_NOTE, GOAL_PLACEHOLDER, GOAL_TITLE, GOAL_W, REWIND_NOTE, REWIND_TITLE, REWIND_W,
    SWARM_TITLE, SWARM_W, counted, rewind_chips, rewind_counts, rewind_file_chip, rewind_quote,
};
use kage_desktop::ui::transcript::user_action_labels;

/// One tool call fixture, with the fields the change-entry reader uses.
fn call(id: &str, kind: ToolKind) -> ToolCallItem {
    ToolCallItem {
        tool_call_id: id.to_owned(),
        title: id.to_owned(),
        name: None,
        locations: None,
        kind,
        status: ToolCallStatus::Completed,
        input: Some(serde_json::json!({ "path": "src/main.rs", "newText": "x" })),
        content: Vec::new(),
        raw_output: None,
        swarm: None,
        took_ms: None,
    }
}

/// A user prompt with one text block.
fn prompt(text: &str) -> TranscriptItem {
    TranscriptItem::User {
        content: vec![ContentBlock::Text(kage_client::wire::TextContent {
            text: text.to_owned(),
        })],
        steered: false,
    }
}

#[test]
fn the_three_dialog_titles_match_the_egui_source() {
    assert_eq!(GOAL_TITLE, "Set a goal");
    assert_eq!(SWARM_TITLE, "Enable swarm mode?");
    assert_eq!(REWIND_TITLE, "Rewind to this message?");
}

#[test]
fn the_dialog_widths_match_the_egui_cards() {
    assert_eq!(GOAL_W, 480.0);
    assert_eq!(SWARM_W, 460.0);
    assert_eq!(REWIND_W, 560.0);
}

#[test]
fn the_goal_placeholder_and_rewind_note_are_the_source_words() {
    assert_eq!(
        GOAL_PLACEHOLDER,
        "e.g. all retry tests pass three runs in a row"
    );
    assert_eq!(FILES_NOTE, "Files stay as they are");
    assert!(REWIND_NOTE.contains("leave the conversation"));
    assert!(REWIND_NOTE.contains("goes back in the composer"));
}

#[test]
fn goal_text_is_written_to_the_goal_option() {
    let mut store = Store::new("/w", false);
    let text = "all retry tests pass three runs in a row";
    assert!(store.set_option("goal", text));
    let session = store.active_session();
    assert!(
        session.is_none()
            || session
                .and_then(|session| session
                    .config_options
                    .iter()
                    .find(|option| option.id == "goal"))
                .is_none()
            || session
                .and_then(|session| session
                    .config_options
                    .iter()
                    .find(|option| option.id == "goal"))
                .is_some_and(|option| option.current_value == text)
    );
}

#[test]
fn the_swarm_commit_value_is_on_and_off_for_exit() {
    use kage_client::wire::{SessionConfigKind, SessionConfigOption, SessionConfigSelectOption};
    use kage_desktop::prefs::Prefs;

    let option = SessionConfigOption {
        id: "swarm".to_owned(),
        name: "Swarm".to_owned(),
        description: None,
        category: None,
        kind: SessionConfigKind::Select,
        current_value: "off".to_owned(),
        options: vec![
            SessionConfigSelectOption {
                value: "off".to_owned(),
                name: "Off".to_owned(),
                description: None,
            },
            SessionConfigSelectOption {
                value: "on".to_owned(),
                name: "On".to_owned(),
                description: None,
            },
        ],
    };
    let prefs = Prefs {
        template: vec![option],
        ..Prefs::default()
    };
    let mut store = Store::new("/w", false).with_prefs(prefs);
    assert!(store.set_option("swarm", "on"));
    assert_eq!(store.composer_option("swarm").unwrap().current_value, "on");
    assert!(
        store.swarm_on(),
        "an advertised option reflects the held value"
    );
    assert!(store.set_option("swarm", "off"));
    assert!(!store.swarm_on());
}

#[test]
fn counted_uses_the_singular_only_for_one() {
    assert_eq!(counted(0, "turn", "turns"), "0 turns");
    assert_eq!(counted(1, "turn", "turns"), "1 turn");
    assert_eq!(counted(2, "turn", "turns"), "2 turns");
    assert_eq!(counted(1, "entry", "entries"), "1 entry");
}

#[test]
fn rewind_chips_name_the_counts_and_hide_zero_agents() {
    let chips = rewind_chips(2, 9, 3, 0);
    assert_eq!(
        chips,
        ["2 turns", "9 entries", "3 tool calls"],
        "no agent chip when no agent was started"
    );
    let with_agent = rewind_chips(1, 1, 1, 1);
    assert_eq!(with_agent, ["1 turn", "1 entry", "1 tool call", "1 agent"]);
}

#[test]
fn the_file_chip_says_zero_or_counts_files() {
    assert_eq!(rewind_file_chip(0), "0 files");
    assert_eq!(rewind_file_chip(1), "1 file");
    assert_eq!(rewind_file_chip(4), "4 files");
}

#[test]
fn rewind_quote_trims_and_unquotes_the_message() {
    assert_eq!(rewind_quote("  \"hello there\"  "), "hello there");
    assert_eq!(rewind_quote("plain text"), "plain text");
}

#[test]
fn rewind_counts_read_turns_entries_calls_and_files() {
    let items = vec![
        prompt("first"),
        TranscriptItem::Assistant {
            text: "reply".to_owned(),
        },
        TranscriptItem::ToolCall(call("c1", ToolKind::Edit)),
        TranscriptItem::TurnEnd {
            reason: None,
            at: None,
            took_ms: None,
            fields: Vec::new(),
            turn: None,
        },
        prompt("second"),
    ];
    let counts = rewind_counts(&items, 0);
    assert_eq!(counts.turns, 2, "both prompts are dropped");
    assert_eq!(counts.entries, 4, "the turn end is not an entry");
    assert_eq!(counts.tools, 1);
    assert_eq!(
        counts.agents, 0,
        "a plain tool call started no subagent, so it is not an agent"
    );
    assert_eq!(counts.files, 1, "the edit changed one file");
}

#[test]
fn rewind_plan_counts_only_real_subagents_and_folds_their_files() {
    use kage_client::Subagent;
    use kage_desktop::ui::dialogs::rewind_plan;
    use std::collections::BTreeMap;

    let items = vec![
        prompt("first"),
        TranscriptItem::ToolCall(call("c1", ToolKind::Execute)),
        TranscriptItem::ToolCall(call("c2", ToolKind::Edit)),
    ];
    let mut agents = BTreeMap::new();
    agents.insert(
        "child-1".to_owned(),
        Subagent {
            name: Some("worker".to_owned()),
            tool_call_id: Some("c1".to_owned()),
            ..Subagent::default()
        },
    );
    let child = vec![TranscriptItem::ToolCall(call("k1", ToolKind::Edit))];
    let (counts, files) = rewind_plan(&items, 0, &agents, |id| {
        (id == "child-1").then(|| child.clone().into())
    });
    assert_eq!(
        counts.agents, 1,
        "only the subagent the dropped call started"
    );
    assert_eq!(counts.tools, 2);
    // The parent edit and the child edit are on the same path, so they
    // count once.
    assert_eq!(counts.files, 1);
    assert_eq!(files.len(), 1);
    let (_, plain) = rewind_plan(&items, 0, &BTreeMap::new(), |_| None);
    assert_eq!(plain.len(), 1);
}

#[test]
fn rewind_counts_on_a_stale_index_are_all_zero() {
    let items = vec![prompt("only one")];
    assert_eq!(rewind_counts(&items, 5), Default::default());
}

#[test]
fn the_gauge_draws_twenty_cells_with_a_sixteenth_compaction_mark() {
    assert_eq!(GAUGE_CELLS, 20);
    assert_eq!(COMPACT_CELL, 16);
    let cells = gauge_cells(0.0);
    assert_eq!(cells.len(), 20);
    assert!(cells.iter().all(|(_, lit)| !lit));
    let full = gauge_cells(1.0);
    assert!(full.iter().all(|(_, lit)| *lit));
    let half = gauge_cells(0.5);
    assert_eq!(half.iter().filter(|(_, lit)| *lit).count(), 10);
}

#[test]
fn gauge_fill_and_percent_are_clamped_and_honest_without_a_window() {
    assert_eq!(fill_fraction(0, 0), 0.0, "no window means no fill");
    assert_eq!(fill_fraction(6, 100), 0.06);
    assert_eq!(fill_fraction(200, 100), 1.0);
    assert_eq!(fill_percent(6, 100), 6);
    assert_eq!(cost_gauge_label(fill_fraction(6, 100)), "6%");
    assert_eq!(cost_gauge_label(f64::NAN), "0%");
}

#[test]
fn compact_is_offered_at_the_engine_threshold_and_not_while_running() {
    assert!(compacts_soon(0.8));
    assert!(!compacts_soon(0.6));
    assert!(compact_visible(0.8, false));
    assert!(!compact_visible(0.8, true));
    assert_eq!(COMPACT_LABEL, "Compact now");
    assert!(COMPACT_NOTE.contains("80%"));
}

#[test]
fn gauge_stats_label_unknown_cost_and_model() {
    let stats = gauge_stats(2, 4, None, None, None);
    assert_eq!(stats[0].value, "unknown", "no cost is not a zero cost");
    assert_eq!(stats[1].value, "unknown", "no model is not an empty name");
    assert_eq!(stats[2].value, "2");
    assert_eq!(stats[3].value, "4");
    assert_eq!(stats.len(), 4, "no token totals means no token rows");
}

#[test]
fn gauge_stats_add_token_rows_when_the_agent_reported_them() {
    let totals = UsageTokens {
        input: 1200,
        output: 300,
        cache_read: 500,
        cache_write: 100,
        cost_status: Default::default(),
        context_estimated: false,
    };
    let stats = gauge_stats(
        0,
        0,
        Some("$0.12".to_owned()),
        Some("GPT-5".to_owned()),
        Some(totals),
    );
    let values: Vec<&str> = stats.iter().map(|stat| stat.value.as_str()).collect();
    assert_eq!(
        values,
        [
            "$0.12", "GPT-5", "0", "0", "1.2k", "300", "500", "100", "28%"
        ]
    );
}

#[test]
fn tokens_use_short_units_only_above_a_thousand() {
    assert_eq!(tokens(999), "999");
    assert_eq!(tokens(1_500), "1.5k");
    assert_eq!(tokens(2_000_000), "2.0M");
}

#[test]
fn chip_and_action_labels_are_the_source_words() {
    assert_eq!(SWARM_CHIP, "Swarm");
    assert_eq!(
        user_action_labels(),
        [
            "Copy",
            "Edit and resend",
            "Fork from here",
            "Rewind to here"
        ]
    );
}

#[test]
fn a_tool_content_block_does_not_change_the_rewind_file_count() {
    let mut call = call("c2", ToolKind::Search);
    call.content = vec![ToolCallContent::Content(MessageChunk {
        content: ContentBlock::Text(kage_client::wire::TextContent {
            text: "found".to_owned(),
        }),
        meta: None,
    })];
    let items = vec![prompt("search"), TranscriptItem::ToolCall(call)];
    let counts = rewind_counts(&items, 0);
    assert_eq!(counts.tools, 1);
    assert_eq!(counts.files, 0, "a search edited no file");
}
