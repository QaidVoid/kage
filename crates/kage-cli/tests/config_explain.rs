//! `kage config`: the conversion of old settings, and goldens of what
//! `explain` says about provenance and redaction.
//!
//! Every case spawns the real binary with a cleared environment and
//! HOME/XDG roots pinned to a temporary directory, then compares the
//! output byte for byte with the committed fixture after replacing the
//! temporary root with a placeholder, so no golden carries an absolute
//! temp path. `KAGE_EXPLAIN_RECORD=1 cargo test -p kage-cli --test
//! config_explain` rewrites the fixtures; without it every run
//! compares them.

use std::path::Path;
use std::process::{Command, Output};

use kage_core::config::Config;
use tempfile::TempDir;

/// The fixtures directory of this test, relative to the crate root.
const FIXTURES: &str = "tests/config_explain/fixtures";

/// The placeholder the temporary root normalizes to.
const TMP: &str = "<tmp>";

/// A temporary home, config root and project directory.
struct Sandbox {
    /// The temporary root every path normalizes against.
    dir: TempDir,
}

impl Sandbox {
    fn new() -> Self {
        let dir = TempDir::new().expect("temp dir");
        std::fs::create_dir_all(dir.path().join("project")).expect("project dir");
        Self { dir }
    }

    /// Write the user config the sandbox's `XDG_CONFIG_HOME` names.
    fn write_user(&self, text: &str) {
        let path = self.dir.path().join("config/kage/kage.config.stav");
        std::fs::create_dir_all(path.parent().expect("parent")).expect("mkdir");
        std::fs::write(path, text).expect("write user config");
    }

    /// Write the project config of the sandbox's project directory.
    fn write_project(&self, text: &str) {
        let path = self.dir.path().join("project/.kage/kage.config.stav");
        std::fs::create_dir_all(path.parent().expect("parent")).expect("mkdir");
        std::fs::write(path, text).expect("write project config");
    }

    /// Run `kage` in the project directory with every environment
    /// variable cleared except the pinned roots and `extra`.
    fn run(&self, args: &[&str], extra: &[(&str, &str)]) -> Output {
        let mut command = Command::new(env!("CARGO_BIN_EXE_kage"));
        command
            .env_clear()
            .env("PATH", "/usr/bin:/bin")
            .env("HOME", self.dir.path().join("home"))
            .env("XDG_CONFIG_HOME", self.dir.path().join("config"))
            .env("XDG_DATA_HOME", self.dir.path().join("data"))
            .env("XDG_STATE_HOME", self.dir.path().join("state"))
            .env("XDG_CACHE_HOME", self.dir.path().join("cache"))
            .current_dir(self.dir.path().join("project"))
            .args(args);
        for (key, value) in extra {
            command.env(key, value);
        }
        command.output().expect("spawn kage")
    }

    /// The absolute path of a file in the sandbox.
    fn path(&self, name: &str) -> std::path::PathBuf {
        self.dir.path().join(name)
    }
}

/// Compare `actual` with the fixture `name` after normalizing the
/// temporary root, or rewrite the fixture when recording.
fn golden(dir: &TempDir, name: &str, actual: &str) {
    let root = dir.path().to_str().expect("utf-8 temp root");
    let normalized = actual.replace(root, TMP);
    let path = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join(FIXTURES)
        .join(name);
    if std::env::var("KAGE_EXPLAIN_RECORD").is_ok_and(|value| value == "1") {
        std::fs::create_dir_all(path.parent().expect("parent")).expect("fixture dir");
        std::fs::write(&path, &normalized).expect("fixture write");
        return;
    }
    let expected = std::fs::read_to_string(&path).unwrap_or_else(|err| {
        panic!(
            "cannot read {}: {err}; record it with KAGE_EXPLAIN_RECORD=1",
            path.display()
        )
    });
    assert_eq!(
        expected, normalized,
        "golden {name} drifted; rewrite the fixtures with KAGE_EXPLAIN_RECORD=1"
    );
}

#[test]
fn a_secret_in_provider_headers_is_redacted_with_its_provenance() {
    let sandbox = Sandbox::new();
    sandbox.write_user(
        r#"providers.custom.local.base_url = "https://lab.invalid/v1"
providers.custom.local.kind = "openai"
providers.custom.local.models = [{ id = "small" }]
providers.custom.local.headers.Authorization = "Bearer sk-sentinel-secret-123"
"#,
    );
    let output = sandbox.run(
        &["config", "explain", "providers.custom.local.headers"],
        &[],
    );
    assert!(output.status.success(), "explain failed");
    let stdout = String::from_utf8_lossy(&output.stdout).into_owned();
    assert!(
        !stdout.contains("sk-sentinel-secret-123"),
        "the sentinel secret leaked: {stdout}"
    );
    assert!(stdout.contains("<redacted>"), "no redaction: {stdout}");
    golden(&sandbox.dir, "redacted-header.txt", &stdout);
}

#[test]
fn a_project_value_shadows_the_user_value_and_names_both_lines() {
    let sandbox = Sandbox::new();
    sandbox.write_user("ui.theme = \"dawn\"\n");
    sandbox.write_project("ui.theme = \"dusk\"\n");
    let output = sandbox.run(&["config", "explain", "ui.theme"], &[]);
    assert!(output.status.success(), "explain failed");
    golden(
        &sandbox.dir,
        "shadowed-project-value.txt",
        &String::from_utf8_lossy(&output.stdout),
    );
}

#[test]
fn an_environment_variable_shadows_the_file_and_names_both() {
    let sandbox = Sandbox::new();
    sandbox.write_user("ui.mouse = false\n");
    let output = sandbox.run(
        &["config", "explain", "ui.mouse"],
        &[("KAGE_UI__MOUSE", "true")],
    );
    assert!(output.status.success(), "explain failed");
    golden(
        &sandbox.dir,
        "environment-shadows-file.txt",
        &String::from_utf8_lossy(&output.stdout),
    );
}

#[test]
fn the_whole_tree_is_sorted_and_stable() {
    let sandbox = Sandbox::new();
    sandbox.write_user("ui.mouse = false\nplugins.disabled = [\"old-lint\"]\n");
    let output = sandbox.run(&["config", "explain"], &[]);
    assert!(output.status.success(), "explain failed");
    let stdout = String::from_utf8_lossy(&output.stdout);
    let mut sorted: Vec<&str> = stdout.lines().collect();
    sorted.retain(|line| !line.starts_with("  "));
    let paths: Vec<String> = sorted
        .iter()
        .map(|line| line.split(" = ").next().expect("path").to_owned())
        .collect();
    let mut sorted_paths = paths.clone();
    sorted_paths.sort();
    assert_eq!(paths, sorted_paths, "the tree is not sorted");
    golden(&sandbox.dir, "whole-tree.txt", &stdout);
}

#[test]
fn an_unknown_path_is_refused() {
    let sandbox = Sandbox::new();
    sandbox.write_user("ui.mouse = false\n");
    let output = sandbox.run(&["config", "explain", "bogus.path"], &[]);
    assert_eq!(output.status.code(), Some(1), "not a refusal exit");
    let stderr = String::from_utf8_lossy(&output.stderr).into_owned();
    assert!(stderr.contains("no value at bogus.path"), "{stderr}");
}

#[test]
fn migrate_converts_the_old_files_and_names_what_it_left_out() {
    let sandbox = Sandbox::new();
    let user = sandbox.path("config/kage/config.toml");
    let project = sandbox.path("project/.kage/config.toml");
    for (path, text) in [
        (
            &user,
            r#"[ui]
theme = "kage-dawn"
colour = "red"

[providers.openai]
base_url = "https://relay.invalid"

[keybindings]
bindings = { "ctrl+k" = "compact" }

[tools.write]
enabled = false
timeout = 3

[providers.custom.relay]
base_url = "https://relay.invalid"
models = [{ id = "m", name = "M", colour = "red" }]

[plugins.capabilities]
web = ["exec", "tools"]

[trust.parts]
"~/work/*" = ["skills"]
"#,
        ),
        (&project, "[ui]\nmouse = false\n"),
    ] {
        std::fs::create_dir_all(path.parent().expect("parent")).expect("mkdir");
        std::fs::write(path, text).expect("write the old config");
    }
    let refused = sandbox.run(&["config", "explain"], &[]);
    let stderr = String::from_utf8_lossy(&refused.stderr);
    assert!(stderr.contains("kage config migrate"), "{stderr}");

    let output = sandbox.run(&["config", "migrate"], &[]);
    assert!(output.status.success(), "migrate failed");
    let stdout = String::from_utf8_lossy(&output.stdout);
    for left_out in [
        "ui.colour",
        "tools.write.timeout",
        "providers.custom.relay.models.colour",
        "plugins.capabilities.web: exec",
    ] {
        assert!(stdout.contains(left_out), "{left_out}: {stdout}");
    }
    assert!(user.exists() && project.exists(), "an old file is gone");
    let config = Config::load(&sandbox.path("config/kage/kage.config.stav")).unwrap();
    assert_eq!(config.ui.theme, "kage-dawn");
    assert_eq!(
        config.providers.overrides["openai"].base_url.as_deref(),
        Some("https://relay.invalid")
    );
    assert_eq!(config.keybindings.bindings["ctrl+k"], "compact");
    assert!(config.tools.disabled().contains("write"));
    assert_eq!(config.trust.parts.len(), 1);
    assert_eq!(config.providers.custom["relay"].models[0].id, "m");
    assert_eq!(config.plugins.capabilities["web"], ["tools"]);
    let config = Config::load(&sandbox.path("project/.kage/kage.config.stav")).unwrap();
    assert!(!config.ui.mouse);

    let again = sandbox.run(&["config", "migrate"], &[]);
    assert!(!again.status.success(), "a second run overwrote the files");
}
