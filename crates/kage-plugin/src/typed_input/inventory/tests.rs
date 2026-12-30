use std::collections::BTreeMap;
use std::fs;
use std::os::unix::fs::symlink;
use std::path::PathBuf;

use super::*;

fn write(base: &Path, name: &str, content: &str) {
    let path = base.join(name);
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(path, content).unwrap();
}

fn tree(root: &Path) -> BTreeMap<PathBuf, Vec<u8>> {
    let mut files = BTreeMap::new();
    for entry in fs::read_dir(root).unwrap() {
        let path = entry.unwrap().path();
        if path.is_symlink() {
            let target = fs::read_link(&path).unwrap();
            files.insert(path, target.as_os_str().as_encoded_bytes().to_vec());
        } else if path.is_dir() {
            files.extend(tree(&path));
            files.insert(path, vec![]);
        } else {
            let bytes = fs::read(&path).unwrap();
            files.insert(path, bytes);
        }
    }
    files
}

fn user(root: &Path) -> Roots<'_> {
    Roots {
        user: Some(root),
        ..Roots::default()
    }
}

#[test]
fn selected_roots_keep_private_values_and_project_authority_out_of_the_report() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    write(
        root,
        "config.toml",
        r#"
[ui]
mouse = false
future_SECRET = "SECRET"
[plugins]
dir = "custom-SECRET"
disabled = ["blocked"]
enabled = ["blocked","kept"]
[plugins.capabilities]
blocked = ["net","context"]
[plugins.config.blocked]
token = "SECRET"
[keybindings.bindings]
x = ":SECRET"
[providers.custom.SECRET.headers]
Authorization = "SECRET"
[permissions.tools.SECRET]
deny = ["SECRET"]
"#,
    );
    write(
        root,
        ".kage/config.toml",
        r#"
[sessions]
group = "SECRET"
[plugins]
enabled = ["kept"]
disabled = ["blocked"]
[trust]
paths = ["/SECRET"]
[ui]
mouse = true
"#,
    );
    write(root, "custom-SECRET/blocked.lua", "error('SECRET')");
    write(root, "custom-SECRET/other.lua", "error('SECRET')");
    write(root, "custom-SECRET/kept.lua", "error('SECRET')");
    let plain = inspect(user(root)).unwrap();
    assert!(!plain.iter().any(|i| i.kind == Kind::Script));
    let custom = root.join("custom-SECRET");
    let rows = inspect(Roots {
        user: Some(root),
        project: Some(root),
        custom_plugins: Some(&custom),
        ..Roots::default()
    })
    .unwrap();
    assert!(!format!("{rows:?}").contains("SECRET"));
    assert_eq!(
        rows.iter()
            .filter(|i| i.action == Action::RetireGrant)
            .count(),
        2
    );
    assert_eq!(
        rows.iter()
            .filter(|i| i.kind == Kind::Script && i.restricted)
            .count(),
        2
    );
    assert_eq!(
        rows.iter()
            .filter(|i| i.kind == Kind::Script && !i.restricted)
            .count(),
        1
    );
    for (section, action) in [
        ("plugins", Action::KeepAllowlist),
        ("plugins", Action::SelectRoot),
        ("plugins", Action::Preserve),
        ("permissions", Action::ReviewPolicy),
        ("providers", Action::ReviewPolicy),
        ("keybindings", Action::Rebind),
        ("ui", Action::Validate),
        ("ui", Action::Preserve),
    ] {
        assert!(
            rows.iter()
                .any(|i| i.root == Root::User && i.section == Some(section) && i.action == action),
            "{section} {action:?}"
        );
    }
    for section in ["sessions", "plugins", "trust"] {
        assert!(rows.iter().any(|i| i.root == Root::Project
            && i.section == Some(section)
            && i.action == Action::UserOnly));
    }
}

#[test]
fn mixed_trees_and_auth_are_unchanged_and_no_code_runs() {
    let dir = tempfile::tempdir().unwrap();
    let p = dir.path();
    let script = format!("io.open('{}/executed', 'w'):close()", p.display());
    for name in [
        "init.lua",
        "lua/a/b.lua",
        "plugins/test/init.lua",
        "plugins/test/lua/x.lua",
        "plugins/single.lua",
    ] {
        write(p, name, &script);
    }
    write(
        p,
        "plugins/test/plugin.toml",
        "name='test'\nversion='1.2.3'\napi=1\ncapabilities=['net']",
    );
    write(
        p,
        "plugins/kura.lock",
        "registry='https://example.invalid/SECRET'",
    );
    write(p, "plugins/.partial/other", "preserved");
    write(p, "auth.json", "SECRET");
    write(p, "plugin-state/foo.json", "SECRET");
    write(
        p,
        "themes/SECRET.toml",
        "base='default'\n[gui]\nbackground='SECRET'",
    );
    write(p, "themes/SECRET.theme.stav", "invalid");
    write(p, "kage.config.stav", "invalid");
    write(p, "kage.managed.stav", "unknown");
    let before = tree(p);
    let rows = inspect(user(p)).unwrap();
    assert_eq!(before, tree(p));
    assert_eq!(rows, inspect(user(p)).unwrap());
    assert!(!format!("{rows:?}").contains("SECRET"));
    for (kind, action, count) in [
        (Kind::Destination, Action::CheckGeneration, 3),
        (Kind::Theme, Action::ComparePalette, 1),
        (Kind::Module, Action::ReviewCode, 2),
        (Kind::Script, Action::ReviewCode, 3),
        (Kind::Manifest, Action::ReviewCode, 1),
        (Kind::Lock, Action::Preserve, 1),
    ] {
        assert_eq!(
            rows.iter()
                .filter(|i| i.kind == kind && i.action == action)
                .count(),
            count,
            "{kind:?}"
        );
    }
}

#[test]
fn absent_partial_malformed_unknown_and_conflicting_sources_remain_distinct() {
    let dir = tempfile::tempdir().unwrap();
    let p = dir.path();
    assert!(inspect(user(&p.join("missing"))).unwrap().is_empty());
    assert!(inspect(user(p)).unwrap().is_empty());
    write(p, "config.toml", "[bad SECRET");
    write(
        p,
        "plugins/foo/plugin.toml",
        "name='foo'\nversion='1.0.0'\napi=1\nfuture_SECRET=true",
    );
    write(p, "plugins/foo.lua", "script");
    write(p, "plugins/bar/init.lua", "entry only");
    write(p, "themes/bad.toml", "SECRET");
    let rows = inspect(user(p)).unwrap();
    assert!(!format!("{rows:?}").contains("SECRET"));
    for kind in [Kind::Config, Kind::Theme, Kind::Manifest, Kind::Package] {
        assert!(
            rows.iter()
                .any(|i| i.kind == kind && i.action == Action::Repair)
        );
    }
    assert_eq!(
        rows.iter()
            .filter(|i| i.action == Action::ResolveConflict)
            .count(),
        2
    );
}

#[test]
fn aliases_are_recorded_without_reading_targets() {
    let dir = tempfile::tempdir().unwrap();
    let p = dir.path();
    write(p, "user/config.toml", "[plugins]\ndisabled=['linked']");
    write(p, "private/config.toml", &"x".repeat(70_000));
    fs::create_dir(p.join("user/plugins")).unwrap();
    symlink(p.join("private"), p.join("user/plugins/linked")).unwrap();
    symlink(p.join("private"), p.join("user/themes")).unwrap();
    fs::hard_link(p.join("private/config.toml"), p.join("user/init.lua")).unwrap();
    let rows = inspect(user(&p.join("user"))).unwrap();
    assert_eq!(
        rows.iter()
            .filter(|i| i.action == Action::ReviewAlias)
            .count(),
        3
    );
    assert!(
        rows.iter()
            .any(|i| i.action == Action::ReviewAlias && i.restricted)
    );
    assert_eq!(
        inspect(user(&p.join("user/themes"))),
        Err(Error::Unreadable)
    );
}

#[test]
fn changed_code_or_new_settings_invalidate_the_entire_report() {
    let dir = tempfile::tempdir().unwrap();
    let p = dir.path();
    write(p, "plugins/test.lua", "old");
    assert_eq!(
        inspect_between(user(p), || write(p, "plugins/test.lua", "new code")),
        Err(Error::Changed)
    );
    assert_eq!(
        inspect_between(user(p), || write(p, "config.toml", "")),
        Err(Error::Changed)
    );
}

#[test]
fn limits_never_yield_a_partial_inventory() {
    let dir = tempfile::tempdir().unwrap();
    let p = dir.path();
    write(p, "config.toml", &" ".repeat(65537));
    assert_eq!(inspect(user(p)), Err(Error::Limit));
    write(p, "config.toml", &format!("a=[{}]", "1,".repeat(8200)));
    assert_eq!(inspect(user(p)), Err(Error::Limit));
    write(p, "config.toml", "");
    for n in 0..513 {
        write(p, &format!("plugins/{n}.lua"), "");
    }
    assert_eq!(inspect(user(p)), Err(Error::Limit));
}

#[test]
fn nested_misspellings_and_grants_have_distinct_private_locations() {
    let dir = tempfile::tempdir().unwrap();
    write(
        dir.path(),
        "config.toml",
        r#"
[plugins.capabilities]
SECRET=["net","exec"]
[permissions.tools."SECRET.with.dots"]
deny=["SECRET"]
denny=["SECRET"]
[trust.parts]
"/SECRET"=["plugins"]
[providers.custom.SECRET]
models=[{id="SECRET",future_SECRET=true}]
"#,
    );
    let rows = inspect(user(dir.path())).unwrap();
    let fields = &rows[1..];
    assert_eq!(fields.len(), 7);
    for (n, row) in fields.iter().enumerate() {
        assert_eq!(row.field, Some(n + 1));
        assert_eq!(row.source, rows[0].source);
        assert!(!row.action.guidance().contains("SECRET"));
    }
    assert_eq!(fields.iter().filter(|r| r.kind == Kind::Unknown).count(), 2);
    assert!(
        fields
            .iter()
            .any(|r| r.section == Some("trust") && r.action == Action::ReviewPolicy)
    );
}

#[test]
fn registry_locations_are_inert_and_special_files_are_never_opened() {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    listener.set_nonblocking(true).unwrap();
    let dir = tempfile::tempdir().unwrap();
    let p = dir.path();
    write(
        p,
        "config.toml",
        &format!(
            "[plugins]\nregistry='http://{}/index'",
            listener.local_addr().unwrap()
        ),
    );
    fs::create_dir(p.join("themes")).unwrap();
    nix::unistd::mkfifo(&p.join("themes/broken.toml"), nix::sys::stat::Mode::S_IRUSR).unwrap();
    let rows = inspect(user(p)).unwrap();
    assert!(
        rows.iter()
            .any(|r| r.kind == Kind::Theme && r.action == Action::Repair)
    );
    assert!(
        rows.iter()
            .any(|r| r.section == Some("plugins") && r.action == Action::ReviewPolicy)
    );
    assert_eq!(
        listener.accept().unwrap_err().kind(),
        std::io::ErrorKind::WouldBlock
    );
}

#[test]
fn project_restrictions_and_empty_lists_require_their_own_dispositions() {
    let dir = tempfile::tempdir().unwrap();
    let p = dir.path();
    write(p, "config.toml", "[plugins]\nenabled=[]");
    write(
        p,
        ".kage/config.toml",
        "[plugins]\nenabled=[]\ndisabled=[]\ndir='/absent'\n[tools.generate_speech]\nenabled=false",
    );
    let rows = inspect(Roots {
        user: Some(p),
        project: Some(p),
        ..Roots::default()
    })
    .unwrap();
    assert_eq!(
        rows.iter()
            .filter(|i| i.root == Root::Project && i.action == Action::UserOnly)
            .count(),
        3
    );
    assert_eq!(
        rows.iter()
            .filter(|i| i.kind == Kind::Setting && i.action == Action::Validate)
            .count(),
        2
    );
    assert!(!rows.iter().any(|i| i.action == Action::KeepAllowlist));
}

#[test]
fn oversized_aggregate_and_too_deep_trees_fail_closed() {
    let dir = tempfile::tempdir().unwrap();
    let p = dir.path();
    let doc = " ".repeat(65536);
    for i in 0..16 {
        write(p, &format!("themes/{i}.toml"), &doc);
    }
    assert_eq!(
        inspect(user(p))
            .unwrap()
            .iter()
            .filter(|r| r.kind == Kind::Theme)
            .count(),
        16
    );
    write(p, "config.toml", " ");
    assert_eq!(inspect(user(p)), Err(Error::Limit));
    let dir = tempfile::tempdir().unwrap();
    write(dir.path(), &format!("lua/{}file.lua", "a/".repeat(16)), "");
    assert_eq!(inspect(user(dir.path())), Err(Error::Limit));
}

#[test]
fn v2_destinations_include_aliases_without_inspecting_their_contents() {
    let dir = tempfile::tempdir().unwrap();
    let p = dir.path();
    write(p, "config.toml", "");
    write(p, "plugins/foo.lua", "never run");
    symlink(p.join("plugins"), p.join("plugins-v2")).unwrap();
    let rows = inspect(user(p)).unwrap();
    assert!(
        rows.iter()
            .any(|i| i.kind == Kind::Destination && i.action == Action::ReviewAlias)
    );
    fs::remove_file(p.join("plugins-v2")).unwrap();
    write(p, "plugins-v2/example/stav.pkg.stav", &"x".repeat(70000));
    let mixed = inspect(user(p)).unwrap();
    assert!(
        mixed
            .iter()
            .any(|i| i.kind == Kind::Destination && i.action == Action::CheckGeneration)
    );
    assert_eq!(rows.len(), mixed.len());
}

#[test]
fn an_unrelated_directory_does_not_conflict_with_an_installed_script() {
    let dir = tempfile::tempdir().unwrap();
    write(dir.path(), "plugins/foo.lua", "never run");
    write(dir.path(), "plugins/foo/notes.txt", "private notes");
    let rows = inspect(user(dir.path())).unwrap();
    assert!(
        rows.iter()
            .all(|i| i.action != Action::ResolveConflict && i.kind != Kind::Package)
    );
}

#[test]
fn project_directories_and_media_renames_cannot_be_approved_in_place() {
    let dir = tempfile::tempdir().unwrap();
    let p = dir.path();
    let roots = Roots {
        project: Some(p),
        ..Roots::default()
    };
    write(
        p,
        ".kage/config.toml",
        "[permissions]\nextra_dirs=['/fixture']\n[tools.rename]\ngenerate_image='paint'\nsing='generate_music'\nread='view'",
    );
    let rows = inspect(roots).unwrap();
    assert_eq!(
        rows.iter().filter(|r| r.action == Action::UserOnly).count(),
        3
    );
    assert_eq!(
        rows.iter()
            .filter(|r| r.action == Action::ReviewPolicy)
            .count(),
        1
    );
    write(p, ".kage/config.toml", "[permissions]\nextra_dirs=[]");
    let rows = inspect(roots).unwrap();
    assert!(
        rows.iter()
            .any(|r| r.section == Some("permissions") && r.action == Action::ReviewPolicy)
    );
}

#[test]
fn nested_theme_paths_require_manual_resolution() {
    let dir = tempfile::tempdir().unwrap();
    let p = dir.path();
    write(
        p,
        "config.toml",
        "[ui]\ntheme='family/dusk'\ntheme_dark='../secret'\ntheme_light='C:\\private'",
    );
    write(p, "themes/family/dusk.toml", "SECRET");
    let rows = inspect(user(p)).unwrap();
    assert_eq!(
        rows.iter()
            .filter(|i| i.section == Some("ui") && i.action == Action::ReviewThemePath)
            .count(),
        3
    );
    assert!(!format!("{rows:?}").contains("secret"));
}

#[test]
fn current_and_old_plugin_state_are_preserved_as_metadata_only() {
    let dir = tempfile::tempdir().unwrap();
    let data = dir.path().join("data");
    let state = dir.path().join("state");
    for base in [&data, &state] {
        write(base, "plugin-state/SECRET.json", &"x".repeat(70000));
        write(base, "auth.json", "SECRET");
        write(base, "config.toml", "SECRET");
    }
    let before = tree(dir.path());
    let rows = inspect(Roots {
        data: Some(&data),
        state: Some(&state),
        ..Roots::default()
    })
    .unwrap();
    assert_eq!(tree(dir.path()), before);
    assert_eq!(rows.len(), 4);
    for root in [Root::State, Root::Data] {
        assert!(rows.iter().any(|i| i.root == root
            && i.kind == Kind::PluginState
            && i.action == Action::Preserve));
    }
    assert!(!format!("{rows:?}").contains("SECRET"));
}

#[test]
fn orphaned_modules_receive_individual_dispositions_without_installation_conflicts() {
    let dir = tempfile::tempdir().unwrap();
    let p = dir.path();
    write(p, "plugins/foo.lua", "return true");
    write(p, "plugins/foo/lua/helper.lua", "error('private')");
    write(p, "plugins/foo/lua/sub/extra.lua", "return false");
    write(p, "plugins/foo/other/untouched.lua", "never loaded");
    let rows = inspect(user(p)).unwrap();
    assert_eq!(
        rows.iter()
            .filter(|r| r.kind == Kind::Module && r.action == Action::ReviewCode)
            .count(),
        2
    );
    assert!(!rows.iter().any(|r| r.action == Action::ResolveConflict));
}

#[test]
fn hard_linked_notes_are_preserved_without_conflicting_with_scripts() {
    let dir = tempfile::tempdir().unwrap();
    let p = dir.path();
    write(p, "plugins/foo.lua", "return true");
    write(p, "notes", "private");
    fs::hard_link(p.join("notes"), p.join("plugins/foo")).unwrap();
    let rows = inspect(user(p)).unwrap();
    assert!(rows.iter().any(|r| r.action == Action::ReviewAlias));
    assert!(!rows.iter().any(|r| r.action == Action::ResolveConflict));
}

#[test]
fn nested_themes_are_individually_reviewed_and_rechecked() {
    let dir = tempfile::tempdir().unwrap();
    let p = dir.path();
    write(p, "config.toml", "[ui]\ntheme='family/dusk'");
    write(p, "themes/family/dusk.toml", "base='default'");
    write(p, "themes/family/deep/late.toml", "transparent=false");
    write(p, "elsewhere/hidden.toml", "base='default'");
    symlink(p.join("elsewhere"), p.join("themes/family/link")).unwrap();
    let rows = inspect(user(p)).unwrap();
    assert_eq!(
        rows.iter()
            .filter(|i| i.kind == Kind::Theme && i.action == Action::ReviewThemePath)
            .count(),
        2
    );
    assert_eq!(
        rows.iter()
            .filter(|i| i.action == Action::ReviewAlias)
            .count(),
        1
    );
    assert_eq!(
        inspect_between(user(p), || write(
            p,
            "themes/family/dusk.toml",
            "base='changed'"
        )),
        Err(Error::Changed)
    );
}

#[test]
fn theme_directories_cannot_hide_occupied_destinations_or_broken_inputs() {
    let dir = tempfile::tempdir().unwrap();
    let p = dir.path();
    write(p, "themes/dusk.toml", "base='default'");
    write(p, "themes/dusk.theme.stav/nested.toml", "base='default'");
    write(p, "themes/broken.toml/extra.toml", "base='default'");
    let rows = inspect(user(p)).unwrap();
    assert!(
        rows.iter()
            .any(|r| r.kind == Kind::Destination && r.action == Action::CheckGeneration)
    );
    assert!(
        rows.iter()
            .any(|r| r.kind == Kind::Theme && r.action == Action::Repair)
    );
    assert_eq!(
        rows.iter()
            .filter(|r| r.kind == Kind::Theme && r.action == Action::ReviewThemePath)
            .count(),
        2
    );
}

#[test]
fn only_current_names_occupy_destinations_in_both_roots() {
    use std::os::unix::ffi::OsStrExt;
    let dir = tempfile::tempdir().unwrap();
    let p = dir.path();
    let roots = Roots {
        user: Some(p),
        project: Some(p),
        ..Roots::default()
    };
    let destinations = || {
        let rows = inspect(roots).unwrap();
        rows.iter().filter(|r| r.kind == Kind::Destination).count()
    };
    for base in ["", ".kage/"] {
        for name in ["config.stav", "managed.stav", "themes/dusk.stav"] {
            write(p, &format!("{base}{name}"), "earlier");
        }
        write(p, &format!("{base}themes/.theme.stav"), "no name");
    }
    assert_eq!(destinations(), 0);
    for base in ["", ".kage/"] {
        for name in ["kage.config.stav", "kage.managed.stav"] {
            write(p, &format!("{base}{name}"), "current");
        }
        write(p, &format!("{base}themes/deep.dusk.theme.stav"), "current");
        let bytes = std::ffi::OsStr::from_bytes(b"caf\xe9.theme.stav");
        fs::write(p.join(base).join("themes").join(bytes), "current").unwrap();
    }
    assert_eq!(destinations(), 8);
}

#[test]
fn interrupted_script_replacements_require_review_without_installing_a_backup() {
    let dir = tempfile::tempdir().unwrap();
    let p = dir.path();
    write(p, "plugins/example.lua", "return true");
    write(p, "plugins/.example.lua.kura-old-42", "never run");
    write(p, "plugins/.example.lua.kura-old-notes", "unrelated");
    let rows = inspect(user(p)).unwrap();
    assert_eq!(
        rows.iter()
            .filter(|r| r.kind == Kind::Script && r.action == Action::ReviewCode)
            .count(),
        2
    );
    assert!(!rows.iter().any(|r| r.action == Action::ResolveConflict));
}

#[test]
fn empty_bindings_and_capability_sets_are_settings_without_grants_or_commands() {
    let dir = tempfile::tempdir().unwrap();
    for empty in ["[plugins.capabilities]", "[plugins.capabilities]\nfoo=[]"] {
        write(
            dir.path(),
            "config.toml",
            &format!("[keybindings]\nbindings={{}}\n{empty}"),
        );
        let rows = inspect(user(dir.path())).unwrap();
        let settings: Vec<_> = rows.iter().filter(|r| r.field.is_some()).collect();
        assert_eq!(settings.len(), 2);
        assert!(settings.iter().all(|r| r.kind == Kind::Setting
            && !matches!(r.action, Action::RetireGrant | Action::Rebind)));
    }
    write(
        dir.path(),
        "config.toml",
        "[keybindings.bindings]\nx='help'\n[plugins.capabilities]\nfoo=[]\nbar=['net']",
    );
    let rows = inspect(user(dir.path())).unwrap();
    assert_eq!(
        rows.iter().filter(|r| r.action == Action::Rebind).count(),
        1
    );
    assert_eq!(
        rows.iter()
            .filter(|r| r.action == Action::RetireGrant)
            .count(),
        1
    );
}

#[test]
fn a_possible_linked_package_conflict_is_visible_without_following_the_link() {
    let dir = tempfile::tempdir().unwrap();
    let p = dir.path();
    write(p, "plugins/web.lua", "never run");
    write(p, "dev/plugin.toml", "name='web'\nversion='1.0.0'\napi=1");
    write(p, "dev/init.lua", "never run");
    symlink(p.join("dev"), p.join("plugins/web")).unwrap();
    let rows = inspect(user(p)).unwrap();
    assert!(rows.iter().any(|r| r.action == Action::ReviewAlias));
    assert!(!rows.iter().any(|r| r.kind == Kind::Manifest));
    assert_eq!(
        rows.iter()
            .filter(|r| r.action == Action::ResolveConflict)
            .count(),
        2
    );
}

#[test]
fn private_datetime_keys_cannot_hide_sibling_grants_or_disables() {
    let dir = tempfile::tempdir().unwrap();
    let p = dir.path();
    let text = r#"[plugins]
"$__toml_private_datetime" = "2026-12-17"
disabled = ["foo"]
[plugins.capabilities]
foo = ["net"]
"#;
    let legacy = kage_core::config::Config::parse_legacy(text).unwrap();
    assert!(!legacy.plugins.loads("foo"));
    assert_eq!(legacy.plugins.capabilities["foo"], ["net"]);
    write(p, "config.toml", text);
    write(p, "plugins/foo.lua", "never run");
    let rows = inspect(user(p)).unwrap();
    assert!(
        rows.iter()
            .any(|i| i.kind == Kind::Grant && i.action == Action::RetireGrant)
    );
    assert!(rows.iter().any(|i| i.kind == Kind::Script && i.restricted));
    assert!(
        rows.iter()
            .any(|i| i.section == Some("plugins") && i.kind == Kind::Unknown)
    );
}
