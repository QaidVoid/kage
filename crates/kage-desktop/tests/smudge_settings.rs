//! Headless checks for the smudge settings dialog's pure helpers.
//!
//! These touch neither the environment nor a window: section order, theme
//! mapping and preference round-trips all run on plain values.

use kage_desktop::prefs::Prefs;
use kage_desktop::smudge_app::brand::icon_path;
use kage_desktop::smudge_app::settings::{
    GENERAL_TOGGLES, SHORTCUTS, SYSTEM_THEME_CHOICES, Section, THEME_SWATCHES, set_toggle_value,
    theme_choice, theme_choice_for_name, theme_choices, theme_index, theme_names,
    toggle_description, toggle_value,
};
use kage_desktop::smudge_app::topbar::{
    RenameOutcome, SESSION_MENU_ACTIONS, action_icon, action_label, rename_key,
};
use kage_desktop::theme::ThemeChoice;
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
fn system_theme_choices_are_the_two_kage_themes() {
    assert_eq!(SYSTEM_THEME_CHOICES, ["kage shadow", "kage dawn"]);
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
    assert_eq!(action_icon("Fork"), "git-branch");
    assert_eq!(action_icon("Compact"), "layers");
    assert_eq!(action_icon("Export"), "download");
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
fn shortcut_table_has_unique_labels() {
    let mut labels: Vec<&str> = SHORTCUTS.iter().map(|shortcut| shortcut.label).collect();
    labels.sort_unstable();
    let before = labels.len();
    labels.dedup();
    assert_eq!(
        labels.len(),
        before,
        "every shortcut row has a unique label"
    );
}
