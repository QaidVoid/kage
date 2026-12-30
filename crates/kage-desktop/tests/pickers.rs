//! Pure checks for the composer pickers and the fold control.
//!
//! The helpers here name the rows a picker shows, the way a query narrows
//! them, and the labels, key caps and policy words the polished pickers
//! draw. None of these need a window or a live reactive runtime.

use kage_client::wire::{
    ModelEntry, ModelProvider, SessionConfigKind, SessionConfigOption, SessionConfigSelectOption,
};
use kage_desktop::ui::detail::fold_icon_name;
use kage_desktop::ui::pickers::{
    CACHE_NOTE, PICKER_MODE, PICKER_MODEL, PICKER_PLUS, POLICY_NOTE, attachment_labels,
    attachment_rows, level_label, mode_icon_name, mode_pill_label, mode_rows, mode_token,
    mode_value_at, model_pill_label, model_rows, model_short_id, picker_query, plus_mode_labels,
    plus_mode_rows, policy_grid, provider_tile, star_label, step_highlight, toggle_label,
    toggle_picker,
};
use smudge::core::theme::ColorToken;

/// One select option with `value` and `name`, no description.
fn choice(value: &str, name: &str) -> SessionConfigSelectOption {
    SessionConfigSelectOption {
        value: value.to_owned(),
        name: name.to_owned(),
        description: None,
    }
}

/// One config option with `id`, `current` and the given choices.
fn option(id: &str, current: &str, options: Vec<SessionConfigSelectOption>) -> SessionConfigOption {
    SessionConfigOption {
        id: id.to_owned(),
        name: id.to_owned(),
        description: None,
        category: None,
        kind: SessionConfigKind::Select,
        current_value: current.to_owned(),
        options,
    }
}

/// One model catalog row.
fn entry(id: &str, name: &str) -> ModelEntry {
    ModelEntry {
        id: id.to_owned(),
        name: name.to_owned(),
        context: None,
        input_cost: None,
        output_cost: None,
        thinking: Vec::new(),
        images: false,
        released: None,
    }
}

/// The mode options a fixture session advertises.
fn mode_fixture() -> SessionConfigOption {
    option(
        "mode",
        "default",
        vec![
            choice("default", "Default"),
            choice("plan", "Plan"),
            choice("ask", "Ask"),
            choice("allow", "Allow all"),
        ],
    )
}

#[test]
fn mode_option_rows_come_from_the_fixture_without_plan() {
    let option = mode_fixture();
    let rows = mode_rows(&option.options, "");
    let values: Vec<&str> = rows.iter().map(|row| row.value.as_str()).collect();
    assert_eq!(values, ["default", "ask", "allow"]);
    assert!(
        !values.contains(&"plan"),
        "plan mode has its own chip in the plus menu"
    );
}

#[test]
fn mode_rows_narrow_on_a_query_over_name_and_description() {
    let mut options = mode_fixture();
    options.options[2].description = Some("Ask before every write".to_owned());
    let asked = mode_rows(&options.options, "ASK");
    assert_eq!(asked.len(), 1);
    assert_eq!(asked[0].value, "ask");
    let described = mode_rows(&options.options, "write");
    assert_eq!(described.len(), 1);
    assert_eq!(described[0].value, "ask");
    assert!(mode_rows(&options.options, "unknown").is_empty());
}

#[test]
fn model_option_rows_are_filtered_by_the_query() {
    let option = option(
        "model",
        "openai/gpt-5",
        vec![
            choice("openai/gpt-5", "GPT-5"),
            choice("anthropic/claude", "Claude"),
        ],
    );
    let catalog = vec![ModelProvider {
        id: "google".to_owned(),
        name: "Google".to_owned(),
        models: vec![entry("google/gemini", "Gemini")],
    }];
    let all = model_rows(Some(&option), Some(&catalog), &[], "");
    assert_eq!(all.len(), 3, "option values and the catalog both show");
    let narrowed = model_rows(Some(&option), Some(&catalog), &[], "claude");
    assert_eq!(narrowed.len(), 1);
    assert_eq!(narrowed[0].id, "anthropic/claude");
    assert_eq!(narrowed[0].provider, "anthropic");
    let by_provider = model_rows(Some(&option), Some(&catalog), &[], "GOOGLE");
    assert_eq!(by_provider.len(), 1);
    assert_eq!(by_provider[0].id, "google/gemini");
}

#[test]
fn model_sections_follow_the_catalog_then_the_option_descriptions() {
    let mut described = choice("zai/glm-4.7", "GLM 4.7");
    described.description = Some("Z.ai coding plan".to_owned());
    let option = option(
        "model",
        "zai/glm-4.7",
        vec![described, choice("zai/glm-5", "GLM 5")],
    );
    let groups = |rows: &[kage_desktop::ui::pickers::ModelPickerRow]| {
        rows.iter()
            .map(|row| (row.id.clone(), row.group.clone()))
            .collect::<Vec<_>>()
    };
    let fallback = model_rows(Some(&option), None, &[], "");
    assert_eq!(
        groups(&fallback),
        [
            ("zai/glm-4.7".to_owned(), "Z.ai coding plan".to_owned()),
            ("zai/glm-5".to_owned(), "zai".to_owned()),
        ]
    );
    let catalog = vec![ModelProvider {
        id: "zai".to_owned(),
        name: "Z.ai".to_owned(),
        models: vec![entry("zai/glm-5", "GLM 5")],
    }];
    let rows = model_rows(
        Some(&option),
        Some(&catalog),
        &["zai/glm-4.7".to_owned()],
        "",
    );
    assert_eq!(
        groups(&rows),
        [
            ("zai/glm-4.7".to_owned(), "Starred".to_owned()),
            ("zai/glm-5".to_owned(), "Z.ai".to_owned()),
        ],
        "starred rows lead, then the catalog's provider sections"
    );
}

#[test]
fn starred_models_lead_the_model_rows_while_the_query_is_empty() {
    let option = option(
        "model",
        "a",
        vec![choice("a", "Alpha"), choice("b", "Beta")],
    );
    let rows = model_rows(Some(&option), None, &["b".to_owned()], "");
    let ids: Vec<&str> = rows.iter().map(|row| row.id.as_str()).collect();
    assert_eq!(ids, ["b", "a"]);
    let queried = model_rows(Some(&option), None, &["b".to_owned()], "alpha");
    assert_eq!(queried.len(), 1, "a query drops the starred ordering");
    assert_eq!(queried[0].id, "a");
}

#[test]
fn plus_attach_rows_have_the_new_labels_and_keycaps() {
    assert_eq!(attachment_labels(), ["Files", "Mention", "Commands"]);
    let rows = attachment_rows();
    assert_eq!(rows[0].icon, "paperclip");
    assert_eq!(rows[0].keycap, "drop");
    assert_eq!(rows[1].icon, "at-sign");
    assert_eq!(rows[1].keycap, "@");
    assert_eq!(rows[2].icon, "slash");
    assert_eq!(rows[2].keycap, "/");
}

#[test]
fn plus_mode_rows_have_the_new_labels_and_descriptions() {
    assert_eq!(plus_mode_labels(), ["Goal", "Plan", "Swarm"]);
    let rows = plus_mode_rows(false, false, false, false);
    assert_eq!(rows[0].icon, "target");
    assert_eq!(rows[0].description, "Set a goal to keep pursuing");
    assert_eq!(rows[0].keycap, "none");
    assert_eq!(rows[1].icon, "pen-line");
    assert_eq!(rows[1].description, "Turn plan mode on");
    assert_eq!(rows[1].keycap, "off");
    assert_eq!(rows[2].icon, "waypoints");
    assert_eq!(rows[2].description, "The agent sent no swarm option");
    assert_eq!(rows[2].keycap, "");

    let on = plus_mode_rows(true, true, true, true);
    assert_eq!(on[0].keycap, "set");
    assert_eq!(on[1].description, "Turn plan mode off");
    assert_eq!(on[1].keycap, "on");
    assert_eq!(on[2].description, "Turn swarm mode off");
    assert_eq!(on[2].keycap, "on");
}

#[test]
fn mode_icons_and_tokens_name_the_reference_glyphs() {
    assert_eq!(mode_icon_name("default"), "shield");
    assert_eq!(mode_icon_name("ask"), "hand");
    assert_eq!(mode_icon_name("allow"), "shield-alert");
    assert_eq!(mode_icon_name("deny"), "eye");
    assert_eq!(mode_token("default"), ColorToken::SUCCESS);
    assert_eq!(mode_token("allow"), ColorToken::SUCCESS);
    assert_eq!(mode_token("ask"), ColorToken::WARNING);
    assert_eq!(mode_token("deny"), ColorToken::ERROR);
}

#[test]
fn policy_grid_names_three_columns_of_two_with_the_reference_words() {
    let default = policy_grid("default");
    assert_eq!(default.len(), 6);
    assert_eq!(default[0].0, "READ AND SEARCH");
    assert_eq!(default[0].1, "runs");
    assert_eq!(default[1].0, "EDITS AND WRITES");
    assert_eq!(default[3].0, "WEB FETCH");
    assert_eq!(default[5].0, "MCP TOOLS");
    assert_eq!(default[5].1, "asks first");
    let deny = policy_grid("deny");
    assert_eq!(deny[1].1, "refused");
    assert_eq!(deny[1].2, ColorToken::ERROR);
    let allow = policy_grid("allow");
    assert!(allow.iter().all(|(_, word, _)| *word == "runs"));
    assert!(policy_grid("unknown").is_empty());
    assert_eq!(
        POLICY_NOTE,
        "Rules in kage.config.stav still apply on top, and a configured deny refuses in every mode."
    );
}

#[test]
fn model_tiles_and_short_ids_match_the_reference_rows() {
    assert_eq!(provider_tile("Z.ai coding plan"), "ZA");
    assert_eq!(provider_tile("zai-coding-plan"), "ZA");
    assert_eq!(provider_tile("OpenAI"), "OP");
    assert_eq!(model_short_id("zai-coding-plan/glm-4.7"), "glm-4.7");
    assert_eq!(model_short_id("glm-5"), "glm-5");
    assert_eq!(level_label(&choice("default", "auto")), "Auto");
    assert_eq!(level_label(&choice("high", "high")), "High");
    assert_eq!(
        CACHE_NOTE,
        "Switching the model or thinking level mid-session invalidates the prompt cache."
    );
}

#[test]
fn picker_open_close_mapping_toggles_one_menu() {
    assert_eq!(toggle_picker(None, PICKER_PLUS), Some(PICKER_PLUS));
    assert_eq!(toggle_picker(Some(PICKER_PLUS), PICKER_PLUS), None);
    assert_eq!(
        toggle_picker(Some(PICKER_PLUS), PICKER_MODE),
        Some(PICKER_MODE)
    );
    assert_eq!(
        toggle_picker(Some(PICKER_MODE), PICKER_MODEL),
        Some(PICKER_MODEL)
    );
    assert_eq!(toggle_picker(Some(PICKER_MODEL), PICKER_MODEL), None);
}

#[test]
fn highlighted_row_steps_and_clamps() {
    assert_eq!(step_highlight(0, 4, 1), 1);
    assert_eq!(step_highlight(3, 4, 1), 3, "the last row stays");
    assert_eq!(step_highlight(2, 4, -1), 1);
    assert_eq!(step_highlight(0, 4, -1), 0, "the first row stays");
    assert_eq!(step_highlight(2, 0, 1), 0, "no rows, no highlight");
}

#[test]
fn permission_value_extraction_names_the_selected_row() {
    let option = mode_fixture();
    let rows = mode_rows(&option.options, "");
    assert_eq!(mode_value_at(&rows, 0), Some("default"));
    assert_eq!(mode_value_at(&rows, 2), Some("allow"));
    assert_eq!(mode_value_at(&rows, 3), None, "past the end is no value");
    assert_eq!(mode_value_at(&[], 0), None);
}

#[test]
fn star_toggle_label_names_the_model_and_its_state() {
    assert_eq!(star_label("GLM 4.7", false), "Star GLM 4.7");
    assert_eq!(star_label("GLM 4.7", true), "Unstar GLM 4.7");
}

#[test]
fn mode_toggle_labels_name_the_state() {
    assert_eq!(toggle_label("Plan mode", true), "Plan mode (on)");
    assert_eq!(toggle_label("Swarm mode", false), "Swarm mode (off)");
}

#[test]
fn fold_icon_name_maps_open_state_to_a_chevron() {
    assert_eq!(fold_icon_name(true), "chevron-down");
    assert_eq!(fold_icon_name(false), "chevron-right");
}

#[test]
fn mode_and_model_pills_read_the_active_values() {
    let mode = mode_fixture();
    assert_eq!(mode_pill_label(Some(&mode), Some("ask")), "Ask");
    assert_eq!(mode_pill_label(Some(&mode), Some("other")), "other");
    assert_eq!(mode_pill_label(None, None), "Default");

    let model = option(
        "model",
        "openai/gpt-5",
        vec![choice("openai/gpt-5", "GPT-5")],
    );
    // The pill names the model alone when the level is unknown, reads
    // `auto` for the default level and the level's name otherwise, as the
    // egui pill did.
    assert_eq!(model_pill_label(Some(&model), None, None), "GPT-5");
    assert_eq!(
        model_pill_label(Some(&model), None, Some("default")),
        "GPT-5 \u{b7} auto"
    );
    assert_eq!(
        model_pill_label(Some(&model), None, Some("high")),
        "GPT-5 \u{b7} high"
    );
    let empty = option("model", "", Vec::new());
    assert_eq!(model_pill_label(Some(&empty), None, None), "default");
}

#[test]
fn picker_query_trims_and_lowercases() {
    assert_eq!(picker_query("  Opus "), "opus");
    assert_eq!(picker_query("   "), "");
}

#[test]
fn model_rows_carry_catalog_metadata_and_levels_are_checked() {
    use kage_client::wire::{ModelEntry, ModelProvider};
    use kage_desktop::ui::pickers::{level_accepted, model_meta, window_size};

    let catalog = vec![ModelProvider {
        id: "openai".to_owned(),
        name: "OpenAI".to_owned(),
        models: vec![ModelEntry {
            id: "openai/gpt-5".to_owned(),
            name: "GPT-5".to_owned(),
            context: Some(200_000),
            input_cost: Some(1.25),
            output_cost: Some(10.0),
            thinking: vec!["low".to_owned(), "high".to_owned()],
            images: true,
            released: None,
        }],
    }];
    let rows = model_rows(None, Some(&catalog), &[], "");
    assert_eq!(rows.len(), 1);
    assert_eq!(model_meta(&rows[0]), vec!["$1.2/$10.0", "200k", "images"]);
    assert!(level_accepted(&rows, "openai/gpt-5", "high"));
    assert!(!level_accepted(&rows, "openai/gpt-5", "medium"));
    assert!(
        level_accepted(&rows, "openai/unknown", "medium"),
        "an unknown model accepts every level"
    );
    assert_eq!(window_size(1_000_000), "1M");
    assert_eq!(window_size(1_200_000), "1.2M");
    assert_eq!(window_size(800), "800");
}
