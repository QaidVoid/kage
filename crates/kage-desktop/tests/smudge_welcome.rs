//! Pure checks for the welcome pane's content: the suggestion text and
//! order, the tag chips, the wordmark, the hint line and the embedded mark.
//! None of these need a window or a live application owner.

use kage_desktop::smudge_app::brand::MARK_SHADOW_BYTES;
use kage_desktop::smudge_app::overlays::{
    SUGGESTIONS, WELCOME_HINT, WELCOME_HINT_KEYS, WELCOME_HINT_TEXT, WELCOME_MARK_PX,
    WELCOME_WORDMARK, WELCOME_WORDMARK_PX, suggestion_tag,
};

#[test]
fn the_four_suggestions_keep_the_egui_text_and_order() {
    let texts: Vec<&str> = SUGGESTIONS.iter().map(|(text, _)| *text).collect();
    assert_eq!(
        texts,
        [
            "Find the failing tests and fix them",
            "Review every module for unhandled errors",
            "Plan the next change before touching code",
            "Delegate a docs check to subagents",
        ]
    );
}

#[test]
fn only_the_swarm_and_plan_cards_hold_options() {
    assert_eq!(SUGGESTIONS[0].1, None);
    assert_eq!(SUGGESTIONS[1].1, Some(("swarm", "on")));
    assert_eq!(SUGGESTIONS[2].1, Some(("mode", "plan")));
    assert_eq!(SUGGESTIONS[3].1, None);
}

#[test]
fn the_tag_chips_read_swarm_and_plan() {
    let tags: Vec<Option<&str>> = SUGGESTIONS
        .iter()
        .map(|(_, option)| suggestion_tag(*option))
        .collect();
    assert_eq!(tags, [None, Some("swarm"), Some("plan"), None]);
}

#[test]
fn the_wordmark_is_kage_at_the_target_size() {
    assert_eq!(WELCOME_WORDMARK, "kage");
    assert_eq!(WELCOME_WORDMARK_PX, 52.0);
}

#[test]
fn the_hint_strip_names_the_ctrl_k_command() {
    assert_eq!(WELCOME_HINT_KEYS, "Ctrl K");
    assert_eq!(WELCOME_HINT_TEXT, "commands and sessions");
    assert_eq!(WELCOME_HINT, "Ctrl K commands and sessions");
}

#[test]
fn the_mark_is_a_non_empty_svg() {
    assert!(!MARK_SHADOW_BYTES.is_empty(), "the mark has no bytes");
    let text = String::from_utf8_lossy(MARK_SHADOW_BYTES);
    assert!(text.contains("<svg"), "the mark is not an SVG");
}

#[test]
fn the_mark_is_drawn_at_the_egui_height() {
    assert_eq!(WELCOME_MARK_PX, 76.0);
}

#[test]
fn every_suggestion_text_is_unique_and_non_empty() {
    for (index, (text, _)) in SUGGESTIONS.iter().enumerate() {
        assert!(!text.trim().is_empty(), "suggestion {index} is empty");
        assert!(
            SUGGESTIONS
                .iter()
                .enumerate()
                .all(|(other, (other_text, _))| other == index || other_text != text),
            "suggestion {index} repeats another card"
        );
    }
}
