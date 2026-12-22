//! Exercise the dormant project source decision on synthetic Linux inputs.
#![cfg(target_os = "linux")]

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::mpsc;
use std::time::{Duration, Instant};

use kage_core::config::composition::{self, Environment, Origin};
use kage_core::keymap::parse_keys;
use kage_plugin::typed_input::CommandIds;
use kage_plugin::typed_input::settings::{Error, ProjectSourceSelection, Roots, Settings};
use notify::event::AccessKind;
use notify::{Config, EventKind, INotifyWatcher, RecursiveMode, Watcher};

const SELECT: ProjectSourceSelection = ProjectSourceSelection::EvaluateSafeData;
const EXCLUDE: ProjectSourceSelection = ProjectSourceSelection::Exclude;
const NOTICE: &str =
    "Project settings were not selected. Include this project to read its safe settings.";

fn write_project(dir: &Path, text: &str) -> PathBuf {
    fs::create_dir_all(dir.join(".kage")).unwrap();
    let path = dir.join(".kage/kage.config.stav");
    fs::write(&path, text).unwrap();
    path
}

fn load(
    roots: &Roots<'_>,
    selection: ProjectSourceSelection,
) -> Result<(Settings, Option<&'static str>), Error> {
    roots.resolve_selected_project(
        selection,
        &Environment::default(),
        CommandIds {
            project: &["native.scroll"],
            ..CommandIds::default()
        },
        &["native"],
        &["native"],
    )
}

#[test]
fn excluded_source_is_never_opened_even_when_another_project_is_admitted() {
    let owner = tempfile::tempdir().unwrap();
    let first = tempfile::tempdir().unwrap();
    let second = tempfile::tempdir().unwrap();
    fs::write(
        owner.path().join("kage.config.stav"),
        r#"ui = { theme = "day" }"#,
    )
    .unwrap();
    let included = write_project(
        first.path(),
        r#"ui = { theme = "night" }
plugins = { disabled = ["quiet"] }
keybindings = { bindings = { "gg" = "native.scroll" } }"#,
    );
    let excluded = write_project(second.path(), "private_fixture_canary !!!");
    let (tx, rx) = mpsc::channel();
    let mut watcher = INotifyWatcher::new(tx, Config::default()).unwrap();
    watcher
        .watch(&included, RecursiveMode::NonRecursive)
        .unwrap();
    watcher
        .watch(&excluded, RecursiveMode::NonRecursive)
        .unwrap();

    let selected_root = |root| Roots {
        user: Some(owner.path()),
        project: Some(root),
        ..Roots::default()
    };
    let (omitted, reason) = load(&selected_root(second.path()), EXCLUDE).unwrap();
    assert_eq!(reason, Some(NOTICE));
    assert_eq!(omitted.resolved.config.ui.theme, "day");
    assert_eq!(omitted.resolved.origin(&["ui", "theme"]), Origin::User);
    assert!(!omitted.revisions.contains_key(&Origin::Project));
    assert!(omitted.bindings.project.is_none());

    let (loaded, reason) = load(&selected_root(first.path()), SELECT).unwrap();
    assert_eq!(reason, None);
    assert_eq!(loaded.resolved.config.ui.theme, "night");
    assert_eq!(loaded.resolved.origin(&["ui", "theme"]), Origin::Project);
    assert_eq!(loaded.resolved.config.plugins.disabled, ["quiet"]);
    assert!(loaded.revisions.contains_key(&Origin::Project));
    let pending = loaded.bindings.project.unwrap();
    assert_eq!(
        pending[&parse_keys("gg", "").unwrap()].command,
        "native.scroll"
    );
    assert!(loaded.resolved.config.keybindings.bindings.is_empty());

    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        let event = rx
            .recv_timeout(deadline.saturating_duration_since(Instant::now()))
            .expect("expected an open event from the admitted synthetic project")
            .unwrap();
        if matches!(event.kind, EventKind::Access(AccessKind::Open(_))) {
            assert!(
                !event.paths.contains(&excluded),
                "excluded settings were opened"
            );
            if event.paths.contains(&included) {
                break;
            }
        }
    }
    let err = load(&selected_root(second.path()), SELECT).err().unwrap();
    assert!(matches!(err, Error::Input(ref source) if !source.is_source_unavailable()));
    assert!(!format!("{err} {err:?}").contains("private_fixture_canary"));
}

#[test]
fn a_missing_project_can_be_excluded_but_not_read_or_mistaken_for_an_empty_project() {
    let temp = tempfile::tempdir().unwrap();
    let missing = temp.path().join("not-supplied");
    let roots = Roots {
        project: Some(&missing),
        ..Roots::default()
    };
    let (baseline, notice) = load(&Roots::default(), EXCLUDE).unwrap();
    assert_eq!(notice, None);
    let (omitted, notice) = load(&roots, EXCLUDE).unwrap();
    assert_eq!(notice, Some(NOTICE));
    assert_eq!(omitted.resolved.config, baseline.resolved.config);
    assert!(omitted.revisions.is_empty());
    assert!(matches!(load(&roots, SELECT), Err(Error::Input(ref e)) if e.is_source_unavailable()));
    assert!(matches!(
        roots.resolve(&Environment::default(), CommandIds::default(), &[], &[]),
        Err(Error::Input(ref e)) if e.is_source_unavailable()
    ));
}

#[test]
fn exclusion_does_not_hide_a_bad_user_or_managed_policy() {
    let owner = tempfile::tempdir().unwrap();
    let dir = tempfile::tempdir().unwrap();
    write_project(dir.path(), r#"ui = { theme = "night" }"#);
    let bad =
        r#"permissions = { "tools" = { "read" = { "default" = "private_fixture_canary" } } }"#;
    let good = r#"permissions = { "tools" = { "read" = { "default" = "deny" } } }"#;
    let roots = Roots {
        user: Some(owner.path()),
        managed: Some(owner.path()),
        project: Some(dir.path()),
    };
    for (user, managed, bad_origin) in [(bad, good, Origin::User), (good, bad, Origin::Managed)] {
        fs::write(owner.path().join("kage.config.stav"), user).unwrap();
        let action = if managed == bad {
            "private_fixture_canary"
        } else {
            "deny"
        };
        fs::write(owner.path().join("kage.managed.stav"), format!("permissions {{ tools = {{ \"read\" = {{ default = \"{action}\" }} }} }}\nschema = 1\n")).unwrap();
        for selection in [SELECT, EXCLUDE] {
            let error = load(&roots, selection).err().unwrap();
            assert!(matches!(
                error,
                Error::Composition(composition::Error::Policy(found)) if found == bad_origin
            ));
            assert!(!format!("{error} {error:?}").contains("private_fixture_canary"));
        }
    }
}

#[test]
fn selected_data_does_not_silently_drop_project_restrictions_or_gain_authority() {
    let owner = tempfile::tempdir().unwrap();
    let dir = tempfile::tempdir().unwrap();
    let standing = format!("trust = {{ paths = [\"{}\"] }}", dir.path().display());
    fs::write(owner.path().join("kage.config.stav"), standing).unwrap();
    let roots = Roots {
        user: Some(owner.path()),
        project: Some(dir.path()),
        ..Roots::default()
    };
    for prohibited in [
        r#"permissions = { tools = { read = { default = "deny" } } }"#,
        r#"plugins = { enabled = ["quiet"] }"#,
        r#"trust = { paths = ["/private_fixture_canary"] }"#,
        r#"keybindings = { bindings = { gg = "/private_fixture_canary" } }"#,
    ] {
        write_project(
            dir.path(),
            &format!("ui = {{ mouse = false }}\n{prohibited}"),
        );
        let error = load(&roots, SELECT).err().unwrap();
        assert!(matches!(error, Error::Input(_)));
        let message = format!("{error} {error:?}");
        assert!(!message.contains("private_fixture_canary"));
        assert!(!message.contains(dir.path().to_str().unwrap()));
    }
}

#[test]
fn source_exclusion_precedes_session_metadata_and_only_selected_reports_are_returned() {
    let projects = tempfile::tempdir().unwrap();
    let mixed_root = projects.path().join("mixed");
    let bad_root = projects.path().join("bad");
    let control_root = projects.path().join("control");
    let mixed = write_project(
        &mixed_root,
        "ui.theme = \"night\"\nsessions.group = \"cwd\"",
    );
    let bad = write_project(
        &bad_root,
        "ui.theme = \"morning\"\nsessions.group = \"private_fixture_canary\"",
    );
    let control = write_project(&control_root, "ui.theme = \"day\"");

    let (tx, rx) = mpsc::channel();
    let mut watcher = INotifyWatcher::new(tx, Config::default()).unwrap();
    for path in [&mixed, &bad, &control] {
        watcher.watch(path, RecursiveMode::NonRecursive).unwrap();
    }
    let resolve = |root, selection| {
        Roots {
            project: Some(root),
            ..Roots::default()
        }
        .resolve_selected_project_with_report(
            selection,
            &Environment::default(),
            CommandIds::default(),
            &[],
            &[],
        )
    };
    for root in [&mixed_root, &bad_root] {
        let (settings, notice) = resolve(root, EXCLUDE).unwrap();
        assert_eq!(notice, Some(NOTICE));
        assert_eq!(settings.resolved.origin(&["ui", "theme"]), Origin::Default);
        assert!(!settings.revisions.contains_key(&Origin::Project));
        assert!(settings.bindings.project.is_none());
    }

    let (settings, notice) = resolve(&control_root, SELECT).unwrap();
    assert_eq!(settings.resolved.config.ui.theme, "day");
    assert_eq!(notice, None);
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        let event = rx
            .recv_timeout(deadline.saturating_duration_since(Instant::now()))
            .expect("expected a file open from the selected positive control")
            .unwrap();
        if matches!(event.kind, EventKind::Access(AccessKind::Open(_))) {
            assert!(!event.paths.contains(&mixed));
            assert!(!event.paths.contains(&bad));
            if event.paths.contains(&control) {
                break;
            }
        }
    }

    let (settings, notice) = resolve(&mixed_root, SELECT).unwrap();
    assert_eq!(settings.resolved.config.ui.theme, "night");
    assert_eq!(settings.resolved.origin(&["ui", "theme"]), Origin::Project);
    assert!(settings.revisions.contains_key(&Origin::Project));
    assert_eq!(
        settings.resolved.origin(&["sessions", "group"]),
        Origin::Default
    );
    assert_eq!(
        notice,
        Some(
            "Ignored project sessions.group. Choose the session directory grouping in user settings."
        )
    );

    let err = resolve(&bad_root, SELECT).err().unwrap();
    assert!(matches!(err, Error::Input(ref failure) if failure.code() == "project-session-group"));
    let diagnostic = format!("{err} {err:?}");
    assert!(!diagnostic.contains("private_fixture_canary"));
    assert!(!diagnostic.contains(bad_root.to_str().unwrap()));
}
