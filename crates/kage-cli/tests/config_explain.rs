//! `kage config explain` goldens: provenance, redaction, and the
//! command's absence from ordinary help and the generated man page.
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
        let path = self.dir.path().join("config/kage/config.toml");
        std::fs::create_dir_all(path.parent().expect("parent")).expect("mkdir");
        std::fs::write(path, text).expect("write user config");
    }

    /// Write the project config of the sandbox's project directory.
    fn write_project(&self, text: &str) {
        let path = self.dir.path().join("project/.kage/config.toml");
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

/// The text between one `.SH` header and the next.
fn roff_section<'a>(page: &'a str, header: &str) -> &'a str {
    let start = page
        .find(&format!(".SH {header}"))
        .unwrap_or_else(|| panic!("no .SH {header} section"));
    let end = page[start + 1..]
        .find("\n.SH")
        .map_or(page.len(), |at| start + 1 + at);
    &page[start..end]
}

#[test]
fn a_secret_in_provider_headers_is_redacted_with_its_provenance() {
    let sandbox = Sandbox::new();
    sandbox.write_user(
        r#"[providers.custom.local]
base_url = "https://lab.invalid/v1"
kind = "openai"

[[providers.custom.local.models]]
id = "small"

[providers.custom.local.headers]
Authorization = "Bearer sk-sentinel-secret-123"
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
    sandbox.write_user("[ui]\ntheme = \"dawn\"\n");
    sandbox.write_project("[ui]\ntheme = \"dusk\"\n");
    let output = sandbox.run(&["config", "explain", "ui.theme"], &[]);
    assert!(output.status.success(), "explain failed");
    golden(
        &sandbox.dir,
        "shadowed-project-value.txt",
        &String::from_utf8_lossy(&output.stdout),
    );
}

#[test]
fn a_package_settings_value_is_redacted_with_its_chain() {
    let sandbox = Sandbox::new();
    sandbox.write_user(
        "[plugins.config.my-lint]\napi_key = \"pk-sentinel-plugin-456\"\nstrict = true\n",
    );
    let output = sandbox.run(&["config", "explain", "plugins.config"], &[]);
    assert!(output.status.success(), "explain failed");
    let stdout = String::from_utf8_lossy(&output.stdout).into_owned();
    assert!(
        !stdout.contains("pk-sentinel-plugin-456"),
        "the sentinel plugin setting leaked: {stdout}"
    );
    assert!(stdout.contains("<redacted>"), "no redaction: {stdout}");
    golden(&sandbox.dir, "package-settings-value.txt", &stdout);
}

#[test]
fn an_environment_variable_shadows_the_file_and_names_both() {
    let sandbox = Sandbox::new();
    sandbox.write_user("[ui]\nmouse = false\n");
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
    sandbox.write_user("[ui]\nmouse = false\n\n[plugins]\ndisabled = [\"old-lint\"]\n");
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
fn help_and_the_man_page_do_not_list_the_command() {
    let sandbox = Sandbox::new();
    let help = sandbox.run(&["--help"], &[]);
    assert!(help.status.success(), "help failed");
    let text = String::from_utf8_lossy(&help.stdout).into_owned();
    let commands = text
        .split_once("Commands:")
        .map(|(_, commands)| commands)
        .expect("a Commands section");
    assert!(
        !commands.lines().any(|line| {
            let name = line.trim_start();
            name == "config" || name.starts_with("config ")
        }),
        "help lists the hidden command: {commands}"
    );
    let man = sandbox.run(
        &[
            "gen-manpage",
            "--out",
            &sandbox.path("kage.1").to_string_lossy(),
        ],
        &[],
    );
    assert!(man.status.success(), "gen-manpage failed");
    let page = std::fs::read_to_string(sandbox.path("kage.1")).expect("read man page");
    let commands = roff_section(&page, "COMMANDS");
    assert!(
        commands.contains("kage plugin list"),
        "empty COMMANDS: {commands}"
    );
    assert!(
        !commands.contains("kage config"),
        "the man page lists the hidden command: {commands}"
    );
    let invocation = sandbox.run(&["config", "--help"], &[]);
    assert!(
        invocation.status.success(),
        "the hidden command is not invocable"
    );
    let text = String::from_utf8_lossy(&invocation.stdout);
    assert!(text.contains("explain"), "no explain subcommand: {text}");
}

#[test]
fn an_unknown_path_is_refused() {
    let sandbox = Sandbox::new();
    sandbox.write_user("[ui]\nmouse = false\n");
    let output = sandbox.run(&["config", "explain", "bogus.path"], &[]);
    assert_eq!(output.status.code(), Some(1), "not a refusal exit");
    let stderr = String::from_utf8_lossy(&output.stderr).into_owned();
    assert!(stderr.contains("no value at bogus.path"), "{stderr}");
}

#[test]
fn refused_keys_are_reported_on_stderr_and_explain_still_succeeds() {
    let sandbox = Sandbox::new();
    sandbox.write_user("[ui]\nmouse = false\nprivate = 1\n");
    let output = sandbox.run(&["config", "explain", "ui.mouse"], &[]);
    assert!(output.status.success(), "explain failed");
    let stderr = String::from_utf8_lossy(&output.stderr).into_owned();
    assert_eq!(
        stderr,
        "kage: config explain: dropped keys the settings do not carry: ui.private\n"
    );
    let stdout = String::from_utf8_lossy(&output.stdout).into_owned();
    assert!(stdout.contains("ui.mouse = false"), "{stdout}");
}
