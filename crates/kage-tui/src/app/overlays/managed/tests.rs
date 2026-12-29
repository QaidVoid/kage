use std::fs;
use std::os::unix::fs::PermissionsExt as _;
use std::path::Path;
use std::sync::mpsc;

use kage_core::config::composition::Environment;
use kage_core::sync::lock;
use kage_plugin::typed_input::CommandIds;
use kage_plugin::typed_input::settings::managed::writer::Writer;
use serde_json::json;

use super::*;

fn fixture() -> tempfile::TempDir {
    tempfile::Builder::new()
        .permissions(fs::Permissions::from_mode(0o700))
        .tempdir()
        .unwrap()
}

fn writer<'a>(root: &'a Path, environment: &'a Environment) -> Writer<'a> {
    Writer {
        root,
        environment,
        project: None,
        commands: CommandIds::default(),
        builtin: &[],
        overridable: &[],
    }
}

fn press(app: &mut App, view: &Inspection<'_>, code: KeyCode) {
    app.dispatch_managed_settings_key(KeyEvent::new(code, KeyModifiers::NONE), view);
}

fn dialog(view: &Inspection<'_>, name: &str) -> (App, mpsc::Receiver<RunRequest>) {
    let (tx, rx) = mpsc::channel();
    let mut app = App::new(crate::events::shared_buffer(), tx);
    app.open_managed_settings(view, &crate::theme::TypedThemeListing::default())
        .unwrap();
    for _ in 0..OPTIONS.iter().position(|def| def.name == name).unwrap() {
        press(&mut app, view, KeyCode::Down);
    }
    (app, rx)
}

#[test]
fn staged_editor_change_waits_for_success_and_escape_discards_the_preview() {
    let dir = fixture();
    let env = Environment::default();
    let writer = writer(dir.path(), &env);
    let inspection = writer.inspect().unwrap();
    for save in [false, true] {
        let (mut app, _) = dialog(&inspection, "editor");
        app.input.set_modeless(true);
        press(&mut app, &inspection, KeyCode::Right);
        app.apply_option_changes();
        assert!(app.input.is_modeless());
        assert!(!dir.path().join("kage.managed.stav").exists());
        press(
            &mut app,
            &inspection,
            if save { KeyCode::Enter } else { KeyCode::Esc },
        );
        assert!(app.settings_overlay.is_none());
        app.apply_option_changes();
        assert_eq!(app.input.is_modeless(), !save);
        assert_eq!(dir.path().join("kage.managed.stav").exists(), save);
    }
}

#[test]
fn one_invalid_edit_does_not_write_or_apply_the_rest_of_a_settings_batch() {
    let dir = fixture();
    let env = Environment::default();
    let writer = writer(dir.path(), &env);
    let inspection = writer.inspect().unwrap();
    let (mut app, rx) = dialog(&inspection, "thinking_level");
    let batch = json!({"mouse":false, "agent_max_depth":99});
    assert!(app.apply_managed_settings(&batch, &inspection).is_err());
    assert_eq!(
        lock(&app.options).get("mouse"),
        Some(&OptionValue::Bool(true))
    );
    press(&mut app, &inspection, KeyCode::Left);
    press(&mut app, &inspection, KeyCode::Down);
    press(&mut app, &inspection, KeyCode::Char('9'));
    press(&mut app, &inspection, KeyCode::Enter);
    assert!(app.settings_overlay.is_some());
    assert!(rx.try_recv().is_err());
    assert!(!dir.path().join("kage.managed.stav").exists());
    press(&mut app, &inspection, KeyCode::Backspace);
    for c in "0.5".chars() {
        press(&mut app, &inspection, KeyCode::Char(c));
    }
    press(&mut app, &inspection, KeyCode::Enter);
    assert_eq!(
        rx.try_recv(),
        Ok(RunRequest::SetThinkingLevel("ultra".into()))
    );
    let saved = fs::read_to_string(dir.path().join("kage.managed.stav")).unwrap();
    assert!(saved.contains("0.5") && saved.contains("ultra"));
    assert_eq!(
        lock(&app.options).get("compaction_threshold"),
        Some(&OptionValue::Float(0.8))
    );
}

#[test]
fn stale_dialog_leaves_all_live_values_untouched_and_can_be_cancelled() {
    let dir = fixture();
    let env = Environment::default();
    let writer = writer(dir.path(), &env);
    let inspection = writer.inspect().unwrap();
    let (mut app, rx) = dialog(&inspection, "mouse");
    press(&mut app, &inspection, KeyCode::Right);
    press(&mut app, &inspection, KeyCode::Down);
    press(&mut app, &inspection, KeyCode::Right);
    fs::write(dir.path().join("kage.config.stav"), "# changed").unwrap();
    press(&mut app, &inspection, KeyCode::Enter);
    assert!(app.settings_overlay.is_some());
    assert_eq!(lock(&app.options).generation(), 0);
    assert!(rx.try_recv().is_err());
    assert!(!dir.path().join("kage.managed.stav").exists());
    press(&mut app, &inspection, KeyCode::Esc);
    assert!(app.settings_overlay.is_none());
    assert_eq!(lock(&app.options).generation(), 0);
}

#[test]
fn a_shadowed_thinking_level_is_saved_without_changing_the_session() {
    let dir = fixture();
    let env = Environment::from_fields(
        json!({"ui":{"thinking_level":"low"}})
            .as_object()
            .unwrap()
            .clone(),
    );
    let writer = writer(dir.path(), &env);
    let inspection = writer.inspect().unwrap();
    let (mut app, rx) = dialog(&inspection, "thinking_level");
    app.apply_managed_settings(&json!({"thinking_level":"high","mouse":false}), &inspection)
        .unwrap();
    assert!(rx.try_recv().is_err());
    assert_eq!(
        lock(&app.options).get("mouse"),
        Some(&OptionValue::Bool(false))
    );
    assert_eq!(
        lock(&app.options).get("thinking_level"),
        Some(&OptionValue::Str(String::new()))
    );
    assert!(
        fs::read_to_string(dir.path().join("kage.managed.stav"))
            .unwrap()
            .contains("high")
    );
}

#[test]
fn space_cannot_commit_an_invalid_numeric_draft() {
    let dir = fixture();
    let env = Environment::default();
    let writer = writer(dir.path(), &env);
    let view = writer.inspect().unwrap();
    let (mut app, _) = dialog(&view, "compaction_threshold");
    for code in [KeyCode::Char('9'), KeyCode::Char(' '), KeyCode::Enter] {
        press(&mut app, &view, code);
    }
    assert!(app.settings_overlay.is_some());
    assert!(!dir.path().join("kage.managed.stav").exists());
}

#[test]
fn reopening_can_restore_the_running_value_of_a_next_session_option() {
    let dir = fixture();
    let env = Environment::default();
    let writer = writer(dir.path(), &env);
    let first = writer.inspect().unwrap();
    let (mut app, _) = dialog(&first, "compaction_threshold");
    for c in "0.5".chars() {
        press(&mut app, &first, KeyCode::Char(c));
    }
    press(&mut app, &first, KeyCode::Enter);
    assert!(
        fs::read_to_string(dir.path().join("kage.managed.stav"))
            .unwrap()
            .contains("0.5")
    );
    let next = writer.inspect().unwrap();
    app.open_managed_settings(&next, &crate::theme::TypedThemeListing::default())
        .unwrap();
    for _ in 0..OPTIONS
        .iter()
        .position(|def| def.name == "compaction_threshold")
        .unwrap()
    {
        press(&mut app, &next, KeyCode::Down);
    }
    for c in "0.8".chars() {
        press(&mut app, &next, KeyCode::Char(c));
    }
    press(&mut app, &next, KeyCode::Enter);
    assert!(
        fs::read_to_string(dir.path().join("kage.managed.stav"))
            .unwrap()
            .contains("0.8")
    );
}

#[test]
fn managed_theme_picker_uses_the_typed_listing_even_when_toml_is_present() {
    let dir = fixture();
    let root = dir.path();
    let themes = root.join("themes");
    fs::create_dir(&themes).unwrap();
    fs::write(themes.join("legacy.toml"), "").unwrap();
    fs::write(themes.join("ember.theme.stav"), "").unwrap();
    fs::write(themes.join("failed.theme.stav"), "invalid = true").unwrap();
    let env = Environment::default();
    let writer = writer(root, &env);
    let view = writer.inspect().unwrap();
    let listing = crate::theme::scan_typed(
        &themes,
        [
            "legacy.toml".into(),
            "ember.theme.stav".into(),
            "failed.theme.stav".into(),
        ],
        |_, _| {},
    );
    assert!(listing.rpc.themes.iter().any(|t| t.name == "ember"));
    let (tx, _rx) = mpsc::channel();
    let mut app = App::new(crate::events::shared_buffer(), tx);
    app.set_themes_dir(themes);
    app.open_managed_settings(&view, &listing).unwrap();
    press(&mut app, &view, KeyCode::Left);
    press(&mut app, &view, KeyCode::Enter);
    assert_eq!(
        fs::read_to_string(root.join("kage.managed.stav")).unwrap(),
        "ui { theme = \"ember\" }\nschema = 1\n"
    );
}
