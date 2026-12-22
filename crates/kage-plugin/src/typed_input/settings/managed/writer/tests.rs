use std::ffi::OsStr;
use std::fs;
use std::os::unix::fs::{PermissionsExt, symlink};
use std::path::PathBuf;
use std::process::Command;
use std::sync::Barrier;

use serde_json::json;

use super::super::Change;
use super::*;

const MANAGED: &str = "kage.managed.stav";
const AUTHORED: &str = "kage.config.stav";
const THEME: &[&str] = &["ui", "theme"];
const MOUSE: &[&str] = &["ui", "mouse"];

fn writer<'a>(root: &'a Path, environment: &'a Environment) -> Writer<'a> {
    Writer {
        root,
        project: None,
        environment,
        commands: CommandIds::default(),
        builtin: &[],
        overridable: &[],
    }
}

fn set<'a>(path: &'a [&'a str], value: &'a serde_json::Value) -> Edit<'a> {
    Edit {
        path,
        change: Change::Set(value),
    }
}

fn private_fixture() -> tempfile::TempDir {
    tempfile::Builder::new()
        .permissions(fs::Permissions::from_mode(0o700))
        .tempdir()
        .unwrap()
}

fn private_directory(path: &Path) {
    use std::os::unix::fs::DirBuilderExt as _;
    fs::DirBuilder::new().mode(0o700).create(path).unwrap();
}

fn private(path: &Path, text: &str, mode: u32) {
    fs::write(path, text).unwrap();
    fs::set_permissions(path, fs::Permissions::from_mode(mode)).unwrap();
}

fn pending_names(root: &Path) -> Vec<PathBuf> {
    fs::read_dir(root)
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .filter(|path| {
            path.extension() == Some(OsStr::new("tmp"))
                && path
                    .file_name()
                    .and_then(OsStr::to_str)
                    .is_some_and(|name| name.starts_with(".kage.managed.stav."))
        })
        .collect()
}

#[test]
fn effective_validation_uses_the_selected_role_and_returns_the_disk_revision() {
    let fixture = private_fixture();
    let root = fixture.path();
    let authored = "# preserve me\nui = { theme = \"first\", editor = \"vim\" }";
    fs::write(root.join(AUTHORED), authored).unwrap();
    fs::create_dir(root.join(".kage")).unwrap();
    fs::write(
        root.join(".kage/kage.config.stav"),
        "ui = { theme = \"project\" }",
    )
    .unwrap();
    let env = Environment::default();
    let mut writer = writer(root, &env);
    writer.project = Some(root);
    let inspection = writer.inspect().unwrap();
    let edit = inspection
        .publish(&[THEME], &[set(THEME, &json!("desired"))])
        .unwrap();
    assert_eq!(edit.resolved.config.ui.theme, "project");
    assert_eq!(edit.resolved.origin(THEME), Origin::Project);
    let read = Roots {
        user: Some(root),
        managed: Some(root),
        project: Some(root),
    }
    .resolve(&env, CommandIds::default(), &[], &[])
    .unwrap();
    assert_eq!(edit.revisions, read.revisions);
    assert_eq!(edit.resolved.config, read.resolved.config);
    assert_eq!(fs::read_to_string(root.join(AUTHORED)).unwrap(), authored);
    assert_eq!(
        fs::read_to_string(root.join(MANAGED)).unwrap(),
        "ui { theme = \"desired\" }\nschema = 1\n"
    );
    assert_eq!(
        fs::metadata(root.join(MANAGED))
            .unwrap()
            .permissions()
            .mode()
            & 0o777,
        0o600
    );
    assert!(pending_names(root).is_empty());
    let inspection = writer.inspect().unwrap();
    let reset = Edit {
        path: THEME,
        change: Change::Reset,
    };
    inspection.publish(&[THEME], &[reset]).unwrap();
    assert_eq!(
        fs::read_to_string(root.join(MANAGED)).unwrap(),
        "schema = 1\n"
    );
}

#[test]
fn a_save_neither_reads_nor_replaces_files_with_earlier_names() {
    let fixture = private_fixture();
    let root = fixture.path();
    let earlier = "ui { theme = \"earlier\" }\nschema = 1\n";
    for name in ["managed.stav", "config.stav"] {
        private(&root.join(name), earlier, 0o600);
    }
    let env = Environment::default();
    let writer = writer(root, &env);
    let saved = writer
        .inspect()
        .unwrap()
        .publish(&[MOUSE], &[set(MOUSE, &json!(false))])
        .unwrap();
    assert_eq!(saved.resolved.origin(THEME), Origin::Default);
    let mut names: Vec<_> = fs::read_dir(root)
        .unwrap()
        .map(|entry| entry.unwrap().file_name().into_string().unwrap())
        .collect();
    names.sort_unstable();
    assert_eq!(
        names,
        [
            "config.stav",
            "kage.managed.stav",
            "kage.managed.stav.lock",
            "managed.stav"
        ]
    );
    for name in ["managed.stav", "config.stav"] {
        assert_eq!(fs::read_to_string(root.join(name)).unwrap(), earlier);
    }
}

#[test]
fn private_replacement_retains_owner_mode_and_unchanged_bytes_are_not_replaced() {
    use std::os::unix::fs::MetadataExt as _;
    let fixture = private_fixture();
    let root = fixture.path();
    let path = root.join(MANAGED);
    private(&path, "ui { theme = \"first\" }\nschema = 1\n", 0o400);
    let env = Environment::default();
    let writer = writer(root, &env);
    let before = fs::metadata(&path).unwrap();
    let edit = writer.inspect().unwrap();
    edit.publish(&[THEME], &[set(THEME, &json!("first"))])
        .unwrap();
    assert_eq!(fs::metadata(&path).unwrap().ino(), before.ino());
    edit.publish(&[THEME], &[set(THEME, &json!("second"))])
        .unwrap();
    assert_ne!(fs::metadata(&path).unwrap().ino(), before.ino());
    assert_eq!(
        fs::metadata(&path).unwrap().permissions().mode() & 0o777,
        0o400
    );
    assert_eq!(
        fs::read_to_string(&path).unwrap(),
        "ui { theme = \"second\" }\nschema = 1\n"
    );
}

#[test]
fn concurrent_writers_serialize_then_report_stale_without_losing_an_edit() {
    let fixture = private_fixture();
    let root = fixture.path();
    let env = Environment::default();
    let writer = writer(root, &env);
    let barrier = Barrier::new(2);
    let (theme, mouse) = std::thread::scope(|threads| {
        let theme = threads.spawn(|| {
            let edit = writer.inspect().unwrap();
            barrier.wait();
            edit.publish(&[THEME], &[set(THEME, &json!("saved"))])
        });
        let mouse = threads.spawn(|| {
            let edit = writer.inspect().unwrap();
            barrier.wait();
            edit.publish(&[MOUSE], &[set(MOUSE, &json!(false))])
        });
        (theme.join().unwrap(), mouse.join().unwrap())
    });
    let current = writer.inspect().unwrap();
    match (theme, mouse) {
        (Ok(_), Err(WriteError::Changed)) => current
            .publish(&[MOUSE], &[set(MOUSE, &json!(false))])
            .unwrap(),
        (Err(WriteError::Changed), Ok(_)) => current
            .publish(&[THEME], &[set(THEME, &json!("saved"))])
            .unwrap(),
        _ => panic!("exactly one initial writer must publish"),
    };
    assert_eq!(
        fs::read_to_string(root.join(MANAGED)).unwrap(),
        "ui { theme = \"saved\", mouse = false }\nschema = 1\n"
    );
    let latest = writer.inspect().unwrap();
    let stale = writer.inspect().unwrap();
    latest
        .publish(&[THEME], &[set(THEME, &json!("winner"))])
        .unwrap();
    assert!(matches!(
        stale.publish(&[THEME], &[set(THEME, &json!("loser"))]),
        Err(WriteError::Changed)
    ));
    assert!(
        !fs::read_to_string(root.join(MANAGED))
            .unwrap()
            .contains("loser")
    );
}

#[test]
fn final_recapture_refuses_changed_imports_and_selected_project_settings() {
    let fixture = private_fixture();
    let root = fixture.path();
    fs::create_dir(root.join("modules")).unwrap();
    fs::create_dir(root.join(".kage")).unwrap();
    let module = root.join("modules/theme.stav");
    let project = root.join(".kage/kage.config.stav");
    fs::write(&module, "let val = \"first\"").unwrap();
    fs::write(&project, "ui = { theme = \"project\" }").unwrap();
    fs::write(
        root.join(AUTHORED),
        "import \"./modules/theme.stav\" as t\nui = { theme = t.val }",
    )
    .unwrap();
    let env = Environment::default();
    let mut writer = writer(root, &env);
    writer.project = Some(root);
    for changed in [&module, &project] {
        let before = writer.inspect().unwrap();
        let existing = fs::read_to_string(changed).unwrap();
        let result =
            before.publish_at_barrier(&[THEME], &[set(THEME, &json!("proposed"))], |boundary| {
                if boundary != Boundary::Ready {
                    return;
                }
                fs::write(changed, format!("{existing}\n")).unwrap();
            });
        assert!(matches!(result, Err(WriteError::Changed)));
        assert!(!root.join(MANAGED).exists());
        assert!(pending_names(root).is_empty());
    }
}

#[test]
fn scope_effective_validation_permissions_and_corruption_do_not_clobber() {
    let fixture = private_fixture();
    let root = fixture.path();
    let path = root.join(MANAGED);
    let original = "ui { theme = \"private-fixture-value\" }\nschema = 1\n";
    private(&path, original, 0o600);
    let env = Environment::default();
    let writer = writer(root, &env);
    let ready = writer.inspect().unwrap();
    assert!(matches!(
        ready.publish(&[&["ui"]], &[set(THEME, &json!("x"))]),
        Err(WriteError::Scope)
    ));
    assert!(!root.join("kage.managed.stav.lock").exists());
    let field = &["mcp", "servers", "private-fixture-server", "args"];
    let invalid = ready
        .publish(&[field], &[set(field, &json!(["private-fixture-arg"]))])
        .err()
        .unwrap();
    assert!(matches!(invalid, WriteError::Settings(_)));
    assert!(!format!("{invalid:?} {invalid}").contains("private-fixture"));
    assert_eq!(fs::read_to_string(&path).unwrap(), original);
    assert!(pending_names(root).is_empty());
    fs::set_permissions(&path, fs::Permissions::from_mode(0o644)).unwrap();
    assert!(matches!(writer.inspect(), Err(WriteError::Private)));
    fs::set_permissions(&path, fs::Permissions::from_mode(0o600)).unwrap();

    let lock = root.join("kage.managed.stav.lock");
    fs::set_permissions(&lock, fs::Permissions::from_mode(0o644)).unwrap();
    let ready = writer.inspect().unwrap();
    assert!(matches!(
        ready.publish(&[THEME], &[set(THEME, &json!("x"))]),
        Err(WriteError::Private)
    ));
    assert_eq!(fs::read_to_string(&path).unwrap(), original);

    fs::set_permissions(&lock, fs::Permissions::from_mode(0o600)).unwrap();
    let ready = writer.inspect().unwrap();
    fs::set_permissions(root, fs::Permissions::from_mode(0o500)).unwrap();
    assert!(matches!(
        ready.publish(&[THEME], &[set(THEME, &json!("x"))]),
        Err(WriteError::Private)
    ));
    fs::set_permissions(root, fs::Permissions::from_mode(0o700)).unwrap();
    assert_eq!(fs::read_to_string(&path).unwrap(), original);

    let drift = "# editor drift\nui = { theme = \"private-fixture\" }";
    private(&path, drift, 0o600);
    let error = writer.inspect().err().unwrap();
    assert!(!format!("{error:?} {error}").contains("private-fixture"));
    assert_eq!(fs::read_to_string(&path).unwrap(), drift);
    assert!(
        Roots {
            managed: Some(root),
            ..Roots::default()
        }
        .resolve(&env, CommandIds::default(), &[], &[])
        .is_err()
    );
}

#[test]
fn redirected_root_does_not_publish_through_its_new_link() {
    let fixture = private_fixture();
    let base = fixture.path();
    let root = base.join("settings");
    let old = base.join("renamed");
    let other = base.join("other");
    private_directory(&root);
    private_directory(&other);
    let original = "ui { theme = \"other\" }\nschema = 1\n";
    private(&other.join(MANAGED), original, 0o600);
    let env = Environment::default();
    let writer = writer(&root, &env);
    let ready = writer.inspect().unwrap();
    let result =
        ready.publish_at_barrier(&[THEME], &[set(THEME, &json!("proposed"))], |boundary| {
            if boundary != Boundary::Ready {
                return;
            }
            fs::rename(&root, &old).unwrap();
            symlink(&other, &root).unwrap();
        });
    assert!(matches!(
        result,
        Err(WriteError::Private | WriteError::Changed)
    ));
    assert_eq!(fs::read_to_string(other.join(MANAGED)).unwrap(), original);
    assert!(!old.join(MANAGED).exists());
    assert!(pending_names(&old).is_empty());
}

#[test]
fn final_managed_symlink_is_neither_published_nor_followed() {
    let fixture = private_fixture();
    let root = fixture.path();
    let original = "ui { theme = \"untouched\" }\nschema = 1\n";
    let safe = root.join("not-managed.stav");
    private(&safe, original, 0o600);
    let env = Environment::default();
    let writer = writer(root, &env);
    let ready = writer.inspect().unwrap();
    let result =
        ready.publish_at_barrier(&[THEME], &[set(THEME, &json!("proposed"))], |boundary| {
            if boundary != Boundary::Ready {
                return;
            }
            symlink(&safe, root.join(MANAGED)).unwrap();
        });
    assert!(matches!(
        result,
        Err(WriteError::Private | WriteError::Changed)
    ));
    assert!(
        fs::symlink_metadata(root.join(MANAGED))
            .unwrap()
            .is_symlink()
    );
    assert_eq!(fs::read_to_string(&safe).unwrap(), original);
    assert!(pending_names(root).is_empty());
}

#[test]
fn interruption_helper() {
    let (Some(root), Some(phase)) = (
        std::env::var_os("KAGE_MANAGED_FIXTURE_ROOT"),
        std::env::var_os("KAGE_MANAGED_FIXTURE_PHASE"),
    ) else {
        return;
    };
    let root = PathBuf::from(root);
    let env = Environment::default();
    let writer = writer(&root, &env);
    let ready = writer.inspect().unwrap();
    ready
        .publish_at_barrier(&[THEME], &[set(THEME, &json!("new"))], |boundary| {
            if (boundary == Boundary::Ready && phase == "before")
                || (boundary == Boundary::Published && phase == "after")
            {
                std::process::exit(73);
            }
        })
        .unwrap();
    panic!("fixture ran past the requested interrupted boundary");
}

#[test]
fn interrupted_process_never_exposes_partial_settings_or_blocks_the_next_save() {
    for (phase, expected, temporary) in [("before", "old", 1), ("after", "new", 0)] {
        let fixture = private_fixture();
        let root = fixture.path();
        private(
            &root.join(MANAGED),
            "ui { theme = \"old\" }\nschema = 1\n",
            0o600,
        );
        let output = Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "typed_input::settings::managed::writer::tests::interruption_helper",
            ])
            .env("KAGE_MANAGED_FIXTURE_ROOT", root)
            .env("KAGE_MANAGED_FIXTURE_PHASE", phase)
            .output()
            .unwrap();
        assert_eq!(output.status.code(), Some(73), "{output:?}");
        assert_eq!(
            fs::read_to_string(root.join(MANAGED)).unwrap(),
            format!("ui {{ theme = \"{expected}\" }}\nschema = 1\n")
        );
        let temporary_files = pending_names(root);
        assert_eq!(temporary_files.len(), temporary);
        for path in temporary_files {
            assert_eq!(
                fs::metadata(&path).unwrap().permissions().mode() & 0o777,
                0o600
            );
            fs::write(path, "corrupted inert scratch").unwrap();
        }
        let env = Environment::default();
        let writer = writer(root, &env);
        writer
            .inspect()
            .unwrap()
            .publish(&[THEME], &[set(THEME, &json!("next"))])
            .unwrap();
        assert_eq!(
            fs::read_to_string(root.join(MANAGED)).unwrap(),
            "ui { theme = \"next\" }\nschema = 1\n"
        );
    }
}

#[test]
fn candidate_changed_after_validation_is_not_replaced() {
    let fixture = private_fixture();
    let root = fixture.path();
    let managed = root.join(MANAGED);
    let original = "ui { theme = \"original\" }\nschema = 1\n";
    private(&managed, original, 0o600);
    let env = Environment::default();
    let writer = writer(root, &env);
    let ready = writer.inspect().unwrap();
    let result =
        ready.publish_at_barrier(&[THEME], &[set(THEME, &json!("proposed"))], |boundary| {
            if boundary != Boundary::Ready {
                return;
            }
            let pending = pending_names(root);
            assert_eq!(pending.len(), 1);
            fs::write(&pending[0], "ui { theme = \"different\" }\nschema = 1\n").unwrap();
        });
    assert!(matches!(result, Err(WriteError::Changed)));
    assert_eq!(fs::read_to_string(&managed).unwrap(), original);
    assert!(pending_names(root).is_empty());
}

#[test]
fn initial_publication_never_overwrites_a_name_appearing_at_replace() {
    let fixture = private_fixture();
    let root = fixture.path();
    let dest = root.join(MANAGED);
    let created = "ui { theme = \"created\" }\nschema = 1\n";
    let competing = "ui { theme = \"competing\" }\nschema = 1\n";
    let dir = Directory::open(root).unwrap();
    let _lock = dir.lock().unwrap();

    let pending = dir.stage(created, None).unwrap();
    let result = pending.replace(None, created, || private(&dest, competing, 0o600));
    assert!(matches!(result, Err(WriteError::Changed)));
    assert_eq!(fs::read_to_string(&dest).unwrap(), competing);
    assert!(pending_names(root).is_empty());

    fs::remove_file(&dest).unwrap();
    let pending = dir.stage(created, None).unwrap();
    pending.replace(None, created, || {}).unwrap();
    assert_eq!(fs::read_to_string(&dest).unwrap(), created);
    assert!(pending_names(root).is_empty());
}

#[test]
fn a_project_winner_does_not_hide_an_invalid_managed_editor() {
    let fixture = private_fixture();
    let root = fixture.path();
    fs::create_dir(root.join(".kage")).unwrap();
    let project = root.join(".kage/kage.config.stav");
    fs::write(project, r#"ui = { editor = "vim" }"#).unwrap();
    let author = "# stays unchanged\nui = { theme = \"author\" }";
    fs::write(root.join(AUTHORED), author).unwrap();
    let env = Environment::default();
    let mut writer = writer(root, &env);
    writer.project = Some(root);
    let path = &["ui", "editor"];
    let invalid = writer
        .inspect()
        .unwrap()
        .publish(&[path], &[set(path, &json!("bogus-editor"))]);
    assert!(matches!(invalid, Err(WriteError::Settings(_))));
    assert!(!root.join(MANAGED).exists());
    assert!(pending_names(root).is_empty());
    assert_eq!(fs::read_to_string(root.join(AUTHORED)).unwrap(), author);

    let ready = writer.inspect().unwrap();
    let valid = ready
        .publish(&[path], &[set(path, &json!("modeless"))])
        .unwrap();
    assert_eq!(valid.resolved.origin(path), Origin::Project);
    let without_project = Roots {
        user: Some(root),
        managed: Some(root),
        project: None,
    }
    .resolve(&env, CommandIds::default(), &[], &[])
    .unwrap();
    assert_eq!(without_project.resolved.origin(path), Origin::Managed);
    assert_eq!(
        fs::read_to_string(root.join(MANAGED)).unwrap(),
        "ui { editor = \"modeless\" }\nschema = 1\n"
    );
}

#[test]
fn an_environment_winner_does_not_hide_an_invalid_managed_editor() {
    let fixture = private_fixture();
    let root = fixture.path();
    let env = Environment::from_fields(json!({"ui":{"editor":"vim"}}).as_object().unwrap().clone());
    let writer = writer(root, &env);
    let path = &["ui", "editor"];
    let invalid = writer
        .inspect()
        .unwrap()
        .publish(&[path], &[set(path, &json!("bogus-editor"))]);
    assert!(matches!(invalid, Err(WriteError::Settings(_))));
    assert!(!root.join(MANAGED).exists());
    assert!(pending_names(root).is_empty());
    let valid = writer
        .inspect()
        .unwrap()
        .publish(&[path], &[set(path, &json!("modeless"))])
        .unwrap();
    assert_eq!(valid.resolved.origin(path), Origin::Environment);
}

#[test]
fn an_unrelated_environment_repair_does_not_block_saving_a_shadowed_valid_value() {
    let fixture = private_fixture();
    let root = fixture.path();
    let author = r#"ui = { editor = "preexisting-bogus" }"#;
    fs::write(root.join(AUTHORED), author).unwrap();
    let env = Environment::from_fields(
        json!({"ui":{"editor":"vim", "theme":"env-shadow"}})
            .as_object()
            .unwrap()
            .clone(),
    );
    let writer = writer(root, &env);
    let ready = writer.inspect().unwrap();
    let valid = ready
        .publish(&[THEME], &[set(THEME, &json!("new-theme"))])
        .unwrap();
    assert_eq!(valid.resolved.config.ui.theme, "env-shadow");
    assert_eq!(valid.resolved.origin(THEME), Origin::Environment);
    assert_eq!(
        valid.resolved.origin(&["ui", "editor"]),
        Origin::Environment
    );
    assert_eq!(
        fs::read_to_string(root.join(MANAGED)).unwrap(),
        "ui { theme = \"new-theme\" }\nschema = 1\n"
    );
    assert_eq!(fs::read_to_string(root.join(AUTHORED)).unwrap(), author);
}

#[test]
fn a_replaced_real_directory_never_gets_a_stale_inspections_lock() {
    let fixture = private_fixture();
    let root = fixture.path().join("settings");
    let old = fixture.path().join("original");
    private_directory(&root);
    let env = Environment::default();
    let writer = writer(&root, &env);
    let ready = writer.inspect().unwrap();
    fs::rename(&root, &old).unwrap();
    private_directory(&root);

    let result = ready.publish(&[THEME], &[set(THEME, &json!("proposed"))]);
    assert!(matches!(result, Err(WriteError::Changed)));
    assert!(!root.join("kage.managed.stav.lock").exists());
    assert!(!root.join(MANAGED).exists());
    assert!(pending_names(&root).is_empty());
    assert!(!old.join("kage.managed.stav.lock").exists());
}

#[test]
fn both_higher_winners_are_omitted_when_validating_a_new_managed_value() {
    let fixture = private_fixture();
    let root = fixture.path();
    fs::create_dir(root.join(".kage")).unwrap();
    let project = root.join(".kage/kage.config.stav");
    fs::write(project, r#"ui = { editor = "vim" }"#).unwrap();
    let env = Environment::from_fields(
        json!({"ui":{"editor":"modeless"}})
            .as_object()
            .unwrap()
            .clone(),
    );
    let mut writer = writer(root, &env);
    writer.project = Some(root);
    let path = &["ui", "editor"];
    let invalid = writer
        .inspect()
        .unwrap()
        .publish(&[path], &[set(path, &json!("bogus-editor"))]);
    assert!(matches!(invalid, Err(WriteError::Settings(_))));
    assert!(!root.join(MANAGED).exists());
}

#[test]
fn removing_a_managed_value_does_not_remove_an_existing_environment_input() {
    let fixture = private_fixture();
    let root = fixture.path();
    let command = &["mcp", "servers", "fixture", "command"];
    private(
        &root.join(MANAGED),
        "mcp { servers = { \"fixture\" = { command = \"old\" } } }\nschema = 1\n",
        0o600,
    );
    let env = Environment::from_fields(
        json!({"mcp":{"servers":{"fixture":{"command":"synthetic", "args":["fixture-arg"]}}}})
            .as_object()
            .unwrap()
            .clone(),
    );
    let writer = writer(root, &env);
    let saved = writer
        .inspect()
        .unwrap()
        .publish(
            &[command],
            &[Edit {
                path: command,
                change: Change::Reset,
            }],
        )
        .unwrap();
    assert_eq!(saved.resolved.origin(command), Origin::Environment);
    assert_eq!(
        fs::read_to_string(root.join(MANAGED)).unwrap(),
        "schema = 1\n"
    );
}

#[test]
fn a_shadowed_leader_cannot_create_ambiguous_authored_bindings() {
    let fixture = private_fixture();
    let root = fixture.path();
    fs::write(
        root.join(AUTHORED),
        r#"keybindings = { bindings = { "<leader>x" = "local.review", ",x" = "local.review" } }"#,
    )
    .unwrap();
    let env = Environment::from_fields(
        json!({"keybindings":{"leader":"."}})
            .as_object()
            .unwrap()
            .clone(),
    );
    let mut writer = writer(root, &env);
    writer.commands.user = &["local.review"];
    let path = &["keybindings", "leader"];
    let ready = writer.inspect().unwrap();
    let invalid = ready.publish(&[path], &[set(path, &json!(","))]);
    assert!(matches!(invalid, Err(WriteError::Settings(Error::Binding))));
    assert!(!root.join(MANAGED).exists());
    let valid = ready.publish(&[path], &[set(path, &json!(";"))]).unwrap();
    assert_eq!(valid.resolved.origin(path), Origin::Environment);
}

#[test]
fn validation_must_use_the_staged_bytes_before_it_can_report_ready() {
    let fixture = private_fixture();
    let root = fixture.path();
    let env = Environment::default();
    let writer = writer(root, &env);
    let ready = writer.inspect().unwrap();
    let result =
        ready.publish_at_barrier(&[THEME], &[set(THEME, &json!("intended"))], |boundary| {
            assert!(boundary == Boundary::Staged);
            let pending = pending_names(root);
            assert_eq!(pending.len(), 1);
            fs::write(&pending[0], "ui { theme = \"other\" }\nschema = 1\n").unwrap();
        });
    assert!(matches!(result, Err(WriteError::Changed)));
    assert!(!root.join(MANAGED).exists());
    assert!(pending_names(root).is_empty());
}

#[test]
fn deleting_and_recreating_an_empty_root_invalidates_the_inspection() {
    let fixture = private_fixture();
    let root = fixture.path().join("settings");
    private_directory(&root);
    let env = Environment::default();
    let writer = writer(&root, &env);
    let ready = writer.inspect().unwrap();
    fs::remove_dir(&root).unwrap();
    private_directory(&root);
    let result = ready.publish(&[THEME], &[set(THEME, &json!("old"))]);
    assert!(matches!(result, Err(WriteError::Changed)));
    assert_eq!(fs::read_dir(root).unwrap().count(), 0);
}

#[test]
fn a_newer_managed_document_survives_inspection_and_publication() {
    let fixture = private_fixture();
    let env = Environment::default();
    let writer = writer(fixture.path(), &env);
    let path = fixture.path().join(MANAGED);
    for text in [
        "schema = 2\nunknown = true\n",
        "schema = 2\nunknown = \"unfinished\n",
        "#! edition 2\nschema = 1\n",
    ] {
        let ready = writer.inspect().unwrap();
        private(&path, text, 0o600);
        assert!(matches!(
            writer.inspect(),
            Err(WriteError::Settings(Error::Newer))
        ));
        assert!(matches!(
            ready.publish(&[THEME], &[set(THEME, &json!("night"))]),
            Err(WriteError::Settings(Error::Newer))
        ));
        assert_eq!(fs::read_to_string(&path).unwrap(), text);
        fs::remove_file(&path).unwrap();
    }
}
