//! Headless checks for the smudge settings dialog's pure helpers.
//!
//! These touch neither the environment nor a window: section order, theme
//! mapping and preference round-trips all run on plain values.

use kage_desktop::prefs::Prefs;
use kage_desktop::smudge_app::settings::{
    SHORTCUTS, Section, theme_choice, theme_choices, theme_index, theme_names,
};
use kage_desktop::theme::ThemeChoice;

#[test]
fn all_ten_sections_have_the_expected_labels_in_order() {
    let labels: Vec<&str> = Section::ALL.iter().map(|section| section.label()).collect();
    assert_eq!(
        labels,
        [
            "General",
            "Agent and Sessions",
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
    assert_eq!(theme_choices()[0], "System");
    assert_eq!(theme_names()[0], "system");
    assert_eq!(theme_choices()[1], "kage shadow");
    assert_eq!(theme_names()[1], "kage-shadow");
    assert_eq!(theme_choices()[2], "kage dawn");
    assert_eq!(theme_names()[2], "kage-dawn");
}

#[test]
fn theme_index_and_choice_round_trip() {
    for (index, name) in ["system", "kage-shadow", "kage-dawn"].iter().enumerate() {
        let choice = theme_choice(index);
        assert_eq!(theme_index(&choice), index);
        assert_eq!(String::from(choice), *name);
    }
    assert_eq!(theme_index(&ThemeChoice::Named("other".to_owned())), 1);
    assert_eq!(theme_choice(50), theme_choice(2));
}

#[test]
fn preferences_round_trip_through_parse_and_to_json() {
    let mut prefs = Prefs::default();
    prefs.theme = theme_choice(2);
    prefs.enter_sends = false;
    prefs.vim = true;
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
