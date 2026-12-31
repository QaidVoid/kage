use std::sync::Barrier;

use serde_json::json;

use super::*;
use crate::test_support::process_globals;

/// A user's settings directory holding `text` in the file they write.
fn settings(text: &str) -> (tempfile::TempDir, PathBuf) {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join(USER_FILE);
    std::fs::write(&path, text).unwrap();
    (dir, path)
}

fn fields(path: &Path) -> Fields {
    UserFiles::read(path).unwrap().settings()
}

fn set(path: &Path, keys: &[&str], value: impl Into<Option<Json>>) {
    let value = value.into();
    edit(path, |settings| settings.set(keys, value.as_ref())).unwrap();
}

#[test]
fn a_settings_file_can_import_and_compute() {
    let (dir, path) = settings(
        "import \"./tools.stav\" as t\n\
         ui.theme = \"kage-dawn\"\n\
         permissions.tools = { for name in t.trusted -> name = { default = \"allow\" } }\n",
    );
    std::fs::write(
        dir.path().join("tools.stav"),
        "let trusted = [\"read\", \"grep\"]\n",
    )
    .unwrap();
    assert_eq!(
        Json::Object(fields(&path)),
        json!({
            "ui": { "theme": "kage-dawn" },
            "permissions": { "tools": {
                "grep": { "default": "allow" },
                "read": { "default": "allow" },
            } },
        })
    );
}

#[test]
fn a_misspelled_setting_is_refused_at_its_place() {
    let (_dir, path) = settings("ui.mouse = true\npermissions.tols.shell.default = \"deny\"\n");
    let error = read(&path).unwrap_err().to_string();
    assert!(error.contains("kage.config.stav:2:"), "{error}");
    assert!(error.contains("tols"), "{error}");
}

#[test]
fn registered_providers_and_other_tools_keep_their_native_paths() {
    let text = "providers.overrides.anthropic.base_url = \"https://proxy\"\n\
                tools.other.deploy.enabled = false\n";
    let (_dir, path) = settings(text);
    let document = read(&path).unwrap().unwrap();
    let native = json!({
        "providers": { "anthropic": { "base_url": "https://proxy" } },
        "tools": { "deploy": { "enabled": false } },
    });
    assert_eq!(Json::Object(document.fields.clone()), native);
    assert_eq!(document.lines["providers.anthropic.base_url"], 1);
    assert_eq!(document.lines["tools.deploy.enabled"], 2);

    let (_dir, path) = settings(&render(&document.fields).unwrap());
    assert_eq!(Json::Object(fields(&path)), native);
}

#[test]
fn a_saved_setting_wins_and_leaves_the_written_file_alone() {
    let _globals = process_globals();
    let text = "# mine\nui = { theme = \"default\", mouse = false }\n";
    let (_dir, path) = settings(text);
    set(&path, &["ui", "theme"], Some(json!("kage-dawn")));
    assert_eq!(std::fs::read_to_string(&path).unwrap(), text);
    let config = Config::load_raw(&path).unwrap();
    assert_eq!(config.ui.theme, "kage-dawn");
    assert!(!config.ui.mouse);
}

#[test]
fn a_removed_entry_stays_away_until_it_is_set_again() {
    let (_dir, path) = settings(
        "mcp.servers.web = { url = \"https://a\", headers = { X = \"1\" } }\n\
         mcp.servers.git.command = \"git-mcp\"\n",
    );
    set(&path, &["mcp", "servers", "web"], None);
    assert_eq!(
        Json::Object(fields(&path)),
        json!({ "mcp": { "servers": { "git": { "command": "git-mcp" } } } })
    );
    set(
        &path,
        &["mcp", "servers", "web"],
        Some(json!({ "url": "https://b" })),
    );
    assert_eq!(
        fields(&path)["mcp"]["servers"]["web"],
        json!({ "url": "https://b" }),
        "the written headers do not come back"
    );
}

#[test]
fn a_replaced_entry_counts_again_once_the_user_edits_it() {
    let (_dir, path) = settings("permissions.tools.shell.default = \"ask\"\n");
    let rule = json!({ "default": "allow" });
    set(
        &path,
        &["permissions", "tools", "shell"],
        Some(rule.clone()),
    );
    assert_eq!(fields(&path)["permissions"]["tools"]["shell"], rule);

    std::fs::write(
        &path,
        "permissions.tools.shell = { default = \"ask\", deny = [\"rm *\"] }\n",
    )
    .unwrap();
    assert_eq!(
        fields(&path)["permissions"]["tools"]["shell"],
        json!({ "default": "allow", "deny": ["rm *"] })
    );
}

#[test]
fn an_imported_file_is_watched_with_the_file_that_imports_it() {
    let (dir, path) = settings("import \"./pointer.stav\" as p\nui.mouse = p.mouse\n");
    let imported = dir.path().join("pointer.stav");
    std::fs::write(&imported, "let mouse = false\n").unwrap();
    assert_eq!(fields(&path)["ui"]["mouse"], false);
    assert_eq!(with_imports(&path), [path, imported]);
}

#[test]
fn setting_what_the_file_already_says_keeps_nothing_saved() {
    let (_dir, path) = settings("ui.theme = \"kage-dawn\"\n");
    set(&path, &["ui", "theme"], Some(json!("default")));
    set(&path, &["ui", "theme"], Some(json!("kage-dawn")));
    assert_eq!(fields(&path)["ui"]["theme"], "kage-dawn");
    assert_eq!(std::fs::read_to_string(managed_path(&path)).unwrap(), "");
}

#[test]
fn an_unknown_or_ill_typed_setting_is_not_saved() {
    let (_dir, path) = settings("");
    for (keys, value) in [
        (vec!["ui", "colour"], json!("red")),
        (vec!["ui", "mouse"], json!("yes")),
        (vec!["host", "port"], json!(1.5)),
    ] {
        let saved = edit(&path, |settings| settings.set(&keys, Some(&value)));
        assert!(saved.is_err(), "{keys:?}");
        assert!(!managed_path(&path).exists(), "{keys:?}");
    }
}

#[test]
fn two_edits_of_different_settings_both_survive() {
    for _ in 0..10 {
        let (_dir, path) = settings("");
        let start = Barrier::new(2);
        std::thread::scope(|scope| {
            for (key, value) in [("theme", json!("kage-dawn")), ("mouse", json!(false))] {
                let (path, start) = (&path, &start);
                scope.spawn(move || {
                    start.wait();
                    set(path, &["ui", key], Some(value));
                });
            }
        });
        assert_eq!(
            fields(&path)["ui"],
            json!({ "theme": "kage-dawn", "mouse": false })
        );
    }
}

#[test]
fn an_unconverted_config_is_refused_instead_of_ignored() {
    let _globals = process_globals();
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join(USER_FILE);
    std::fs::write(dir.path().join(LEGACY_FILE), "[ui]\nmouse = false\n").unwrap();
    let error = Config::load(&path).unwrap_err().to_string();
    assert!(error.contains("kage config migrate"), "{error}");
    std::fs::write(&path, "").unwrap();
    assert!(Config::load(&path).is_ok());
}

#[cfg(unix)]
#[test]
fn only_the_owner_reads_the_managed_file() {
    use std::os::unix::fs::PermissionsExt as _;
    let (_dir, path) = settings("");
    set(&path, &["ui", "mouse"], Some(json!(false)));
    let mode = std::fs::metadata(managed_path(&path))
        .unwrap()
        .permissions()
        .mode();
    assert_eq!(mode & 0o777, 0o600);
}

#[test]
fn a_setting_kage_removed_names_what_replaced_it() {
    let error = parse("permissions.extra_dirs = [\"~/notes\"]").unwrap_err();
    let error = error.to_string();
    assert!(error.contains("permissions.edit = {"), "{error}");
}
