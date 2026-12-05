//! Pure checks for the composer pickers and the fold control.
//!
//! The helpers here name the rows a picker shows, the way a query narrows
//! them, and the signals that decide which popover is open. None of these
//! need a window or a live reactive runtime.

use kage_client::wire::{
    ModelEntry, ModelProvider, SessionConfigKind, SessionConfigOption, SessionConfigSelectOption,
};
use kage_desktop::smudge_app::detail::fold_icon_name;
use kage_desktop::smudge_app::pickers::{
    PICKER_MODE, PICKER_MODEL, PICKER_PLUS, attachment_labels, attachment_rows, mode_pill_label,
    mode_rows, mode_value_at, model_pill_label, model_rows, picker_query, star_label,
    step_highlight, toggle_label, toggle_picker,
};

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
fn attachment_row_labels_keep_the_egui_order() {
    assert_eq!(
        attachment_labels(true),
        [
            "Attach file",
            "Mention",
            "Commands",
            "Plan mode",
            "Swarm mode",
        ]
    );
    assert_eq!(
        attachment_labels(false),
        ["Attach file", "Mention", "Commands", "Plan mode"]
    );
    let rows = attachment_rows(false);
    assert_eq!(rows[0].icon, "plus");
    assert_eq!(rows[1].icon, "at-sign");
    assert_eq!(rows[2].icon, "slash");
    assert_eq!(rows[3].icon, "pen-line");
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
    assert_eq!(star_label("GPT-5", false), "Star GPT-5");
    assert_eq!(star_label("GPT-5", true), "Unstar GPT-5");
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
    assert_eq!(model_pill_label(Some(&model), None), "GPT-5 · auto");
    let empty = option("model", "", Vec::new());
    assert_eq!(model_pill_label(Some(&empty), None), "default · auto");
}

#[test]
fn picker_query_trims_and_lowercases() {
    assert_eq!(picker_query("  Opus "), "opus");
    assert_eq!(picker_query("   "), "");
}
