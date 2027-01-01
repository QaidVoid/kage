//! Headless checks for the smudge settings dialog's pure helpers.
//!
//! These touch neither the environment nor a window: section order, theme
//! mapping and preference round-trips all run on plain values.

use kage_desktop::prefs::Prefs;
use kage_desktop::theme::ThemeChoice;
use kage_desktop::ui::brand::icon_path;
use kage_desktop::ui::bridge::OptionRow;
use kage_desktop::ui::settings::{
    ENGINE_OPTION_GROUPS, GENERAL_TOGGLES, KEY_CAP_RADIUS, LAMP_DOT_SIZE, MODE_CARD_WIDTH,
    SUBGROUP_TEXT_SIZE, SYSTEM_THEME_CHOICES, SYSTEM_THEME_NAMES, Section, THEME_SWATCHES,
    choice_label, is_unlisted_option, option_label, registry_filter_matches, set_toggle_value,
    stepper_display, stepper_edit_text, stepper_is_fraction, stepper_json, stepper_parse,
    stepper_step, theme_choice, theme_choice_for_name, theme_choices, theme_index, theme_names,
    toggle_description, toggle_value,
};
use kage_desktop::ui::topbar::{
    RenameOutcome, SESSION_MENU_ACTIONS, action_icon, action_label, rename_key,
};
use smudge::core::input::Key;

#[test]
fn all_ten_sections_have_the_expected_labels_in_order() {
    let labels: Vec<&str> = Section::ALL.iter().map(|section| section.label()).collect();
    assert_eq!(
        labels,
        [
            "General",
            "Agent & Sessions",
            "Model Providers",
            "MCP Servers",
            "Permissions",
            "Plugins",
            "Connection",
            "Keyboard",
            "Archived Sessions",
            "About",
        ]
    );
}

#[test]
fn section_at_clamps_out_of_range_indices() {
    assert_eq!(Section::at(0), Section::General);
    assert_eq!(Section::at(9), Section::About);
    assert_eq!(Section::at(100), Section::About);
}

#[test]
fn snapshot_sections_refresh_when_opened() {
    let reads: Vec<Section> = Section::ALL
        .iter()
        .copied()
        .filter(|section| section.reads_config())
        .collect();
    assert_eq!(
        reads,
        [
            Section::Agents,
            Section::Providers,
            Section::Mcp,
            Section::Permissions,
            Section::Plugins,
        ]
    );
}

#[test]
fn theme_choices_and_names_stay_in_step() {
    assert_eq!(theme_choices().len(), theme_names().len());
    assert_eq!(
        theme_choices(),
        [
            "System",
            "kage shadow",
            "kage dawn",
            "Kimi dark",
            "Kimi light",
        ]
    );
    assert_eq!(
        theme_names(),
        [
            "system",
            "kage-shadow",
            "kage-dawn",
            "kimi-dark",
            "kimi-light",
        ]
    );
}

#[test]
fn theme_swatch_cards_hold_the_reference_order() {
    let labels: Vec<&str> = THEME_SWATCHES.iter().map(|swatch| swatch.label).collect();
    assert_eq!(
        labels,
        [
            "System",
            "kage shadow",
            "kage dawn",
            "Kimi dark",
            "Kimi light"
        ]
    );
    let names: Vec<&str> = THEME_SWATCHES.iter().map(|swatch| swatch.name).collect();
    assert_eq!(
        names,
        [
            "system",
            "kage-shadow",
            "kage-dawn",
            "kimi-dark",
            "kimi-light"
        ]
    );
    assert!(THEME_SWATCHES[0].split, "System preview splits in two");
    assert!(THEME_SWATCHES[1].dark);
    assert!(!THEME_SWATCHES[2].dark);
    assert!(THEME_SWATCHES[3].dark);
    assert!(!THEME_SWATCHES[4].dark);
}

#[test]
fn theme_swatches_keep_the_orange_and_blue_accent_bars() {
    let orange = smudge::core::geometry::Color::rgb(242, 166, 90);
    let blue = smudge::core::geometry::Color::rgb(26, 136, 255);
    assert_eq!(THEME_SWATCHES[1].accent, orange, "kage shadow is orange");
    assert_eq!(THEME_SWATCHES[3].accent, blue, "Kimi dark is blue");
    assert_eq!(
        THEME_SWATCHES[4].accent,
        smudge::core::geometry::Color::rgb(23, 131, 255)
    );
}

#[test]
fn theme_index_and_choice_round_trip_every_card() {
    let names = [
        "system",
        "kage-shadow",
        "kage-dawn",
        "kimi-dark",
        "kimi-light",
    ];
    for (index, name) in names.iter().enumerate() {
        let choice = theme_choice(index);
        assert_eq!(theme_index(&choice), index);
        assert_eq!(String::from(choice), *name);
        assert_eq!(theme_choice_for_name(name), theme_choice(index));
    }
    assert_eq!(theme_index(&ThemeChoice::Named("other".to_owned())), 1);
    assert_eq!(theme_choice(50), theme_choice(4));
}

#[test]
fn system_theme_choices_cover_the_four_menu_themes() {
    assert_eq!(
        SYSTEM_THEME_CHOICES,
        ["kage shadow", "kage dawn", "Kimi dark", "Kimi light"]
    );
    assert_eq!(
        SYSTEM_THEME_NAMES,
        ["kage-shadow", "kage-dawn", "kimi-dark", "kimi-light"]
    );
}

#[test]
fn session_menu_actions_lead_with_rename() {
    assert_eq!(SESSION_MENU_ACTIONS.len(), 8);
    assert_eq!(SESSION_MENU_ACTIONS.first(), Some(&"Rename"));
    assert_eq!(SESSION_MENU_ACTIONS[1], "Pin");
    assert_eq!(SESSION_MENU_ACTIONS.last(), Some(&"Archive"));
}

#[test]
fn each_menu_action_has_a_brand_icon_path() {
    for action in SESSION_MENU_ACTIONS {
        let icon = action_icon(action);
        assert_ne!(icon, "circle", "{action} maps to its own icon");
        let path = icon_path(icon);
        assert!(
            path.ends_with(&format!("/{icon}.svg")),
            "{action} wants {icon}.svg, got {path}"
        );
    }
    assert_eq!(action_label("Rename"), "Rename");
    assert_eq!(action_label("CopyId"), "Copy session ID");
}

#[test]
fn action_icons_name_the_reference_marks() {
    assert_eq!(action_icon("Rename"), "pencil");
    assert_eq!(action_icon("Pin"), "pin");
    assert_eq!(action_icon("Fork"), "git-fork");
    assert_eq!(action_icon("Compact"), "layers");
    assert_eq!(action_icon("Export"), "external-link");
    assert_eq!(action_icon("CopyId"), "copy");
    assert_eq!(action_icon("Close"), "x");
    assert_eq!(action_icon("Archive"), "archive");
}

#[test]
fn rename_keys_commit_on_enter_and_cancel_on_escape() {
    assert_eq!(rename_key(&Key::Enter), RenameOutcome::Commit);
    assert_eq!(rename_key(&Key::Escape), RenameOutcome::Cancel);
    assert_eq!(rename_key(&Key::Backspace), RenameOutcome::Edit);
    assert_eq!(
        rename_key(&Key::Character(String::from("a"))),
        RenameOutcome::Edit
    );
}

#[test]
fn every_general_toggle_has_a_description() {
    assert_eq!(GENERAL_TOGGLES.len(), 8);
    let mut labels: Vec<&str> = GENERAL_TOGGLES.iter().map(|toggle| toggle.label).collect();
    let before = labels.len();
    labels.sort_unstable();
    labels.dedup();
    assert_eq!(labels.len(), before, "toggle labels are unique");
    for toggle in GENERAL_TOGGLES {
        assert!(
            !toggle.description.trim().is_empty(),
            "{} has a description",
            toggle.label
        );
        assert_eq!(toggle_description(toggle.label), Some(toggle.description));
    }
    assert_eq!(toggle_description("Not a toggle"), None);
}

#[test]
fn toggle_helpers_write_and_read_the_same_field() {
    for toggle in GENERAL_TOGGLES {
        let mut prefs = Prefs::default();
        let wanted = !toggle_value(&prefs, toggle.label);
        set_toggle_value(&mut prefs, toggle.label, wanted);
        assert_eq!(toggle_value(&prefs, toggle.label), wanted);
    }
}

#[test]
fn preferences_round_trip_through_parse_and_to_json() {
    let prefs = Prefs {
        theme: theme_choice(2),
        enter_sends: false,
        vim: true,
        ..Prefs::default()
    };
    let json = prefs.to_json();
    let restored = Prefs::parse(&json);
    assert_eq!(restored, prefs);
    assert_eq!(restored.theme, ThemeChoice::Named("kage-dawn".to_owned()));
    assert!(!restored.enter_sends);
    assert!(restored.vim);
}

#[test]
fn unreadable_preferences_fall_back_to_defaults() {
    let prefs = Prefs::parse("not json");
    assert_eq!(prefs, Prefs::default());
    assert_eq!(prefs.theme, ThemeChoice::System);
    assert!(prefs.enter_sends);
}

#[test]
fn reference_sizes_pin_the_cards_caps_lamps_and_subgroups() {
    assert_eq!(MODE_CARD_WIDTH, 200.0);
    assert_eq!(KEY_CAP_RADIUS, 4.0);
    assert_eq!(LAMP_DOT_SIZE, 8.0);
    assert_eq!(SUBGROUP_TEXT_SIZE, 12.0);
    assert_eq!(kage_desktop::ui::settings::OPTION_CONTROL_HEIGHT, 28.0);
}

#[test]
fn steppers_format_step_and_write_the_engine_options() {
    assert!(stepper_is_fraction("compaction_threshold"));
    assert!(!stepper_is_fraction("agent_budget"));
    assert_eq!(stepper_step("agent_budget"), 100_000.0);
    assert_eq!(stepper_step("swarm_timeout_ms"), 60_000.0);
    assert_eq!(stepper_step("compaction_threshold"), 0.05);
    assert_eq!(stepper_step("agent_max_turns"), 10.0);
    assert_eq!(stepper_step("agent_timeout"), 60.0);
    assert_eq!(stepper_step("compaction_reserve_tokens"), 1_024.0);
    assert_eq!(stepper_step("not an option"), 1.0);
    assert_eq!(stepper_display("agent_budget", 150_000.0), "150k");
    assert_eq!(stepper_display("swarm_timeout_ms", 1_800_000.0), "30 min");
    assert_eq!(stepper_display("compaction_threshold", 0.25), "25%");
    assert_eq!(stepper_display("agent_max_turns", 0.0), "Off");
    assert_eq!(stepper_display("agent_timeout", 300.0), "5 min");
    assert_eq!(
        stepper_display("compaction_reserve_tokens", 2_048.0),
        "2048 tokens"
    );
    assert_eq!(stepper_display("agent_max_depth", 2.0), "2");
    assert_eq!(stepper_display("agent_timeout", 90.0), "90 s");
    assert_eq!(stepper_display("agent_budget", 1_500.0), "1500");
    assert_eq!(stepper_display("compaction_threshold", 0.855), "85.5%");
    assert_eq!(
        stepper_json("agent_budget", 150_000.0),
        serde_json::json!(150_000)
    );
    assert_eq!(
        stepper_json("compaction_threshold", 0.25),
        serde_json::json!(0.25)
    );
}

#[test]
fn steppers_read_typed_text_back_into_their_options() {
    assert_eq!(stepper_parse("agent_max_depth", "3"), Some(3.0));
    assert_eq!(stepper_parse("compaction_threshold", "0.85"), Some(0.85));
    assert_eq!(stepper_parse("compaction_threshold", "85%"), Some(0.85));
    // Reading a label back as text lands on the value it started from.
    assert_eq!(stepper_parse("compaction_threshold", "70%"), Some(0.7));
    assert_eq!(stepper_parse("compaction_threshold", "85.5"), Some(0.855));
    assert_eq!(stepper_parse("agent_budget", "150k"), Some(150_000.0));
    assert_eq!(
        stepper_parse("swarm_timeout_ms", "30 min"),
        Some(1_800_000.0)
    );
    assert_eq!(stepper_parse("agent_timeout", "5min"), Some(300.0));
    assert_eq!(stepper_parse("swarm_timeout_ms", "90"), Some(90_000.0));
    assert_eq!(
        stepper_parse("compaction_reserve_tokens", "4096 tokens"),
        Some(4096.0)
    );
    assert_eq!(stepper_parse("agent_max_turns", "off"), Some(0.0));
    assert_eq!(stepper_parse("agent_max_depth", "abc"), None);
    // A unit another option's label uses reads as nothing here.
    assert_eq!(stepper_parse("agent_max_depth", "5 min"), None);
    assert_eq!(stepper_parse("agent_max_depth", "5k"), None);
    assert_eq!(stepper_parse("agent_max_depth", ""), None);
    assert_eq!(stepper_edit_text("compaction_threshold", 0.25), "25%");
    assert_eq!(stepper_edit_text("agent_budget", 150_000.0), "150000");
    assert_eq!(stepper_edit_text("agent_max_turns", 0.0), "0");
}

#[test]
fn choice_labels_capitalize_and_name_the_auto_segment() {
    assert_eq!(choice_label(""), "Auto");
    assert_eq!(choice_label("xhigh"), "XHigh");
    assert_eq!(choice_label("high"), "High");
    assert_eq!(choice_label("off"), "Off");
}

#[test]
fn registry_filters_match_every_word_across_name_description_and_tags() {
    let tags = vec![String::from("search"), String::from("rust")];
    assert!(registry_filter_matches("", "grep", "finds text", &tags));
    assert!(registry_filter_matches(
        "grep text",
        "grep",
        "finds text",
        &tags
    ));
    assert!(registry_filter_matches("RUST", "grep", "finds text", &tags));
    assert!(!registry_filter_matches(
        "grep missing",
        "grep",
        "finds text",
        &tags
    ));
}

#[test]
fn no_engine_option_is_listed_twice() {
    let mut names: Vec<&str> = Vec::new();
    for (heading, options) in ENGINE_OPTION_GROUPS {
        assert!(!heading.is_empty());
        assert!(!options.is_empty(), "{heading} lists its options");
        names.extend(options.iter().map(|(name, _)| *name));
    }
    let mut unique = names.clone();
    unique.sort_unstable();
    unique.dedup();
    assert_eq!(unique.len(), names.len(), "option wire names are unique");
}

#[test]
fn an_option_of_a_newer_engine_is_listed_when_the_page_can_change_it() {
    let unlisted = |name: &str, value: &str| {
        is_unlisted_option(&OptionRow {
            name: name.to_owned(),
            label: option_label(name),
            doc: String::new(),
            value: value.to_owned(),
            choices: Vec::new(),
            min: None,
            max: None,
            configured: false,
            rev: 0,
        })
    };
    assert!(unlisted("brand_new_option", "true"));
    assert!(!unlisted("brand_new_option", "free text"));
    assert!(!unlisted("checkpoints", "true"), "has a group");
    assert!(!unlisted("mouse", "true"), "is for the terminal");
}

#[test]
fn engine_options_read_as_labels_not_wire_names() {
    assert_eq!(option_label("thinking_level"), "Thinking by default");
    assert_eq!(option_label("agent_max_depth"), "Max depth");
    assert_eq!(
        option_label("brand_new_option"),
        "Brand new option",
        "an unlisted option reads in sentence case"
    );
}
