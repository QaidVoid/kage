use std::fs;
use std::os::unix::ffi::OsStringExt;
use std::sync::{Arc, Mutex};

use kage_core::highlight::HlSpec;
use kage_core::options::{OptionSource, OptionStore, OptionValue};
use kage_plugin::ThemeResolver;
use ratatui::style::{Color, Modifier};

use super::super::{ROLE_GROUPS, Slot, Themes, set_terminal_light};
use super::*;

const EMBER: &str = r##"
base = "kimi-light"
transparent = true
colors = { bg = "#123456", warning_fg = "red", tool_bg = "#c8c3f1", muted_fg = "reset", success_fg = "244" }
groups = {
    KageWarning = { link = "ZAccent" }
    KageTool = { fg = "#abcdef" }
    ZAccent = { fg = "#fe8019", bg = "blue", bold = true, italic = true, underline = true, dim = true, reverse = true }
}
gui = { accent = "#fe8019", accent_soft = "#fe80191f" }
"##;

const ORIGINAL: &str = r##"
base = "kimi-light"
transparent = true

[colors]
bg = "#123456"
warning_fg = "red"
tool_bg = "#c8c3f1"
muted_fg = "reset"
success_fg = "244"

[groups]
KageWarning = { link = "ZAccent" }
KageTool = { fg = "#abcdef" }
ZAccent = { fg = "#fe8019", bg = "blue", bold = true, italic = true, underline = true, dim = true, reverse = true }

[gui]
accent = "#fe8019"
accent_soft = "#fe80191f"
"##;

fn root() -> tempfile::TempDir {
    let dir = tempfile::tempdir().unwrap();
    fs::create_dir(dir.path().join("themes")).unwrap();
    dir
}

fn source(dir: &Path, name: &str, contents: &str) {
    let file = dir.join("themes").join(format!("{name}.theme.stav"));
    fs::write(file, contents).unwrap();
}

#[test]
fn checked_file_feeds_both_projections_after_source_changes() {
    let dir = root();
    source(dir.path(), "ember", EMBER);
    let mut terminal = None;
    let listing = scan_typed(
        &dir.path().join("themes"),
        ["ember.theme.stav".into(), "ember.theme.stav".into()],
        |name, checked| {
            assert_eq!(name, "ember");
            assert!(
                terminal.is_none(),
                "one capture and visitor per distinct filename"
            );
            source(dir.path(), "ember", "base = {");
            terminal = Some(checked.terminal_groups().unwrap());
        },
    );
    assert!(CheckedTheme::read(&dir.path().join("themes"), "ember").is_err());
    let [wire] = listing.rpc.themes.as_slice() else {
        panic!("file should still be listed from the first capture");
    };
    assert_eq!(wire.base.as_deref(), Some("kimi-light"));
    assert_eq!(wire.gui["accent"], "#fe8019");
    assert_eq!(wire.gui["accent_soft"], "#fe80191f");
    let t = Theme::from_groups(&terminal.unwrap().into_highlights("ember"));
    let original = Theme::from_toml(ORIGINAL).unwrap();
    for (role, _, _) in ROLE_GROUPS {
        assert_eq!(t.role(role), original.role(role), "{role}");
    }
    assert!(t.transparent);
    assert_eq!(t.bg, Color::Rgb(18, 52, 86));
    assert_eq!(t.user_bg, Theme::kimi_light().user_bg);
    assert_eq!(t.tool_bg, Color::Reset);
    assert_eq!(t.tool_result_fg, Color::Rgb(171, 205, 239));
    assert_eq!(t.warning_fg, Color::Rgb(254, 128, 25));
    assert_eq!(t.muted_fg, Color::Reset);
    assert_eq!(t.success_fg, Color::Indexed(244));
    assert_eq!(t.span_color("KageWarning", Slot::Bg), Some(Color::Blue));
    assert!(t.group_style("KageWarning").add_modifier.contains(
        Modifier::BOLD
            | Modifier::ITALIC
            | Modifier::UNDERLINED
            | Modifier::DIM
            | Modifier::REVERSED
    ));
}

#[test]
fn sorted_names_keep_bundled_collisions_and_failed_files_separate() {
    let dir = root();
    source(dir.path(), "z", "");
    source(dir.path(), "a-a", "");
    source(dir.path(), "a", "");
    source(dir.path(), "kage-dawn", "base = \"kimi-dark\"");
    source(dir.path(), "broken", "base = {");
    fs::create_dir(dir.path().join("themes/dir.theme.stav")).unwrap();
    fs::write(dir.path().join("themes/bytes.theme.stav"), [0xff]).unwrap();
    let names = [
        "z.theme.stav",
        "not-a-theme.toml",
        "missing.theme.stav",
        "nested/ignored.theme.stav",
        "a-a.theme.stav",
        "a.theme.stav",
        "kage-dawn.theme.stav",
        "broken.theme.stav",
        "dir.theme.stav",
        "bytes.theme.stav",
    ]
    .map(OsString::from);
    let non_utf8 = OsString::from_vec(b"caf\xe9.theme.stav".to_vec());
    let also_non_utf8 = OsString::from_vec(b"caf\xe8.theme.stav".to_vec());
    let ignored = OsString::from_vec(b"caf\xe9.stav".to_vec());
    let mut visited = Vec::new();
    let got = scan_typed(
        &dir.path().join("themes"),
        names.iter().cloned().chain([
            non_utf8.clone(),
            non_utf8.clone(),
            also_non_utf8.clone(),
            ignored.clone(),
        ]),
        |name, _| visited.push(name.to_owned()),
    );
    let reversed = scan_typed(
        &dir.path().join("themes"),
        names
            .into_iter()
            .rev()
            .chain([ignored, also_non_utf8, non_utf8.clone(), non_utf8]),
        |_, _| (),
    );
    assert_eq!(got, reversed);
    assert_eq!(visited, ["a", "a-a", "kage-dawn", "z"]);
    assert_eq!(
        got.rpc
            .themes
            .iter()
            .map(|t| t.name.as_str())
            .collect::<Vec<_>>(),
        visited
    );
    assert_eq!(
        &got.names[..Theme::bundled_names().len()],
        Theme::bundled_names()
    );
    assert_eq!(
        &got.names[Theme::bundled_names().len()..],
        ["a", "a-a", "broken", "bytes", "dir", "missing", "z"]
    );
    assert_eq!(
        got.rpc.skipped,
        [
            "broken.theme.stav: invalid",
            "bytes.theme.stav: unreadable",
            "caf\u{fffd}.theme.stav: non-utf8",
            "caf\u{fffd}.theme.stav: non-utf8",
            "dir.theme.stav: unreadable",
            "missing.theme.stav: unreadable",
        ]
    );
    assert_eq!(got.rpc.themes[2].base.as_deref(), Some("kimi-dark"));
    let bundled = resolve_typed("kage-dawn", None, |_| panic!("bundle must not load")).unwrap();
    assert_eq!(bundled, ThemeGroups::from_theme(&Theme::kage_dawn()));

    let empty = scan_typed(&dir.path().join("absent"), [], |_, _| {
        panic!("empty listing")
    });
    assert_eq!(empty.names, Theme::bundled_names());
    assert_eq!(empty.rpc, ThemesResult::default());
}

#[test]
fn only_the_full_theme_suffix_names_a_theme_and_dots_stay_in_the_name() {
    let dir = root();
    source(dir.path(), "deep.blue", "base = \"kimi-dark\"");
    let earlier = dir.path().join("themes/earlier.stav");
    fs::write(earlier, "base = \"kimi-dark\"").unwrap();
    let names = [
        "deep.blue.theme.stav",
        "earlier.stav",
        ".theme.stav",
        "theme.stav",
        "loud.THEME.stav",
    ];
    let got = scan_typed(
        &dir.path().join("themes"),
        names.map(OsString::from),
        |_, _| (),
    );
    assert_eq!(&got.names[Theme::bundled_names().len()..], ["deep.blue"]);
    assert_eq!(got.rpc.themes.len(), 1);
    assert_eq!(got.rpc.themes[0].name, "deep.blue");
    assert!(got.rpc.skipped.is_empty());
    let error = CheckedTheme::read(&dir.path().join("themes"), "earlier").unwrap_err();
    assert_eq!(error.skip_reason(), "unreadable");
}

#[test]
fn gui_data_is_typed_but_terminal_validation_does_not_filter_wire_results() {
    let dir = root();
    source(
        dir.path(),
        "nonstring",
        r##"gui = { accent = 7, bg = "#121212" }"##,
    );
    let invalid = [
        ("color", r##"colors = { bg = "#12345g" }"##),
        ("role", r#"colors = { warnng = "blue" }"#),
        ("group", r"groups = { KageUnknown = { bold = true } }"),
        ("link", r#"groups = { KageMuted = { link = "Absent" } }"#),
        ("reset", r#"groups = { KageMuted = { fg = "reset" } }"#),
    ];
    for (name, text) in invalid {
        source(dir.path(), name, text);
        let doc = CheckedTheme::read(&dir.path().join("themes"), name).unwrap();
        assert!(
            doc.terminal_groups()
                .unwrap_err()
                .starts_with(&format!("theme `{name}`:"))
        );
        assert_eq!(doc.user_theme().name, name);
    }
    assert!(matches!(
        CheckedTheme::read(&dir.path().join("themes"), "nonstring"),
        Err(ThemeReadError::Input(error)) if error.code() == "check"
    ));
    source(
        dir.path(),
        "cycle",
        r#"groups = { A = { link = "B" }, B = { link = "A" } }"#,
    );
    let doc = CheckedTheme::read(&dir.path().join("themes"), "cycle").unwrap();
    assert_eq!(
        doc.terminal_groups()
            .unwrap()
            .into_highlights("cycle")
            .resolve("A"),
        HlSpec::default()
    );
    source(
        dir.path(),
        "strings",
        r##"gui = { accent = "invalid-hex", new_token = "#010203" }"##,
    );
    let doc = CheckedTheme::read(&dir.path().join("themes"), "strings").unwrap();
    assert_eq!(doc.user_theme().gui["accent"], "invalid-hex");
    assert_eq!(doc.user_theme().gui["new_token"], "#010203");
    let out = scan_typed(
        &dir.path().join("themes"),
        ["color.theme.stav".into(), "nonstring.theme.stav".into()],
        |_, _| (),
    );
    assert_eq!(out.rpc.themes[0].name, "color");
    assert_eq!(out.rpc.skipped, ["nonstring.theme.stav: invalid"]);
}

#[test]
fn system_and_file_base_fallback_follow_background_without_overriding_explicit_theme() {
    let dir = root();
    source(dir.path(), "unknown", "base = \"unknown-base\"");
    source(dir.path(), "omitted", "");
    source(dir.path(), "auto", "base = \"default\"");
    source(dir.path(), "ember", EMBER);
    fs::write(dir.path().join("themes/ember.toml"), ORIGINAL).unwrap();
    let ember = CheckedTheme::read(&dir.path().join("themes"), "ember").unwrap();
    let lookup = |name: &str| match name {
        "ember" => ember.terminal_groups(),
        _ => Err("no matching typed palette".to_owned()),
    };
    let opts = Arc::new(Mutex::new(OptionStore::default()));
    let legacy = Themes::new(Some(dir.path().join("themes"))).with_options(opts.clone());
    for (dark, light) in [
        ("ember", "kimi-light"),
        ("absent", "absent"),
        ("kimi-dark", "ember"),
    ] {
        for (key, value) in [("theme_dark", dark), ("theme_light", light)] {
            opts.lock()
                .unwrap()
                .set(key, OptionValue::Str(value.into()), OptionSource::Runtime)
                .unwrap();
        }
        for light in [false, true] {
            set_terminal_light(light);
            let returned = resolve_typed("default", Some(&opts), lookup).unwrap();
            let want = legacy.groups("default").unwrap();
            assert_eq!(returned.groups, want.groups);
            assert_eq!(returned.transparent, want.transparent);
            let fallback = ThemeGroups::from_theme(&Theme::default_for_terminal());
            for name in ["unknown", "omitted", "auto"] {
                let doc = CheckedTheme::read(&dir.path().join("themes"), name).unwrap();
                assert_eq!(doc.terminal_groups().unwrap(), fallback);
                let base = match name {
                    "unknown" => Some("unknown-base"),
                    "auto" => Some("default"),
                    _ => None,
                };
                assert_eq!(doc.user_theme().base.as_deref(), base);
            }
            assert!(resolve_typed("absent", Some(&opts), lookup).is_err());
            assert_eq!(
                resolve_typed("ember", Some(&opts), lookup).unwrap(),
                ember.terminal_groups().unwrap()
            );
        }
    }
}

#[test]
fn checked_themes_cannot_use_expressions_or_imports() {
    let dir = root();
    for (name, body, code) in [
        (
            "imports",
            r#"import "./module.stav" as module"#,
            "imports-denied",
        ),
        ("call", r"base = sample()", "data-only"),
        ("arithmetic", r#"base = "kimi-" + "dark""#, "data-only"),
        ("function", r#"fn pick() -> Str = "kimi-dark""#, "data-only"),
    ] {
        source(dir.path(), name, body);
        assert!(
            matches!(CheckedTheme::read(&dir.path().join("themes"),name),Err(ThemeReadError::Input(e)) if e.code() == code),
            "{name}"
        );
    }
}

#[test]
fn a_converted_tree_uses_the_current_names_and_loads_completely() {
    use kage_core::config::composition::{Environment, project::AuthorityFacts};
    use kage_plugin::typed_input::inventory::{
        Action, Roots,
        conversion::{Decision, Plan, Request},
    };
    use kage_plugin::typed_input::settings;
    use std::os::unix::fs::PermissionsExt;
    let home = root();
    let work = tempfile::tempdir().unwrap();
    let stage = tempfile::Builder::new()
        .permissions(fs::Permissions::from_mode(0o700))
        .tempdir()
        .unwrap();
    fs::create_dir(work.path().join(".kage")).unwrap();
    for (dir, path, text) in [
        (&home, "config.toml", "[ui]\nmouse=false"),
        (&home, "themes/dusk.toml", "base='kage-dawn'"),
        (&home, "themes/deep.dusk.toml", "base='kimi-dark'"),
        (&work, ".kage/config.toml", "[ui]\ntheme='deep.dusk'"),
    ] {
        fs::write(dir.path().join(path), text).unwrap();
    }
    let mut plan = Plan::inspect(Roots {
        user: Some(home.path()),
        project: Some(work.path()),
        ..Roots::default()
    })
    .unwrap();
    for i in 0..plan.items().len() {
        let choice = match plan.items()[i].action {
            Action::ComparePalette | Action::Validate => Decision::Convert,
            Action::Preserve => Decision::LeaveOriginal,
            other => panic!("unexpected action {other:?}"),
        };
        plan.decide(i, choice).unwrap();
    }
    let request = Request {
        parent: stage.path(),
        environment: &Environment::default(),
        builtin: &[],
        overridable: &[],
        accept_provider_denial: true,
        authority: &|_| Ok(AuthorityFacts::default()),
        verify_theme: super::verify_converted_theme,
    };
    assert_eq!(plan.stage(&request).unwrap().themes, 2);

    let candidate = stage.path().join("candidate");
    for path in [
        "user/kage.config.stav",
        "user/themes/dusk.theme.stav",
        "user/themes/deep.dusk.theme.stav",
        "project/.kage/kage.config.stav",
    ] {
        assert!(candidate.join(path).is_file(), "{path}");
    }
    for path in [
        "user/config.stav",
        "user/themes/dusk.stav",
        "user/themes/deep.dusk.stav",
        "project/.kage/config.stav",
    ] {
        assert!(!candidate.join(path).exists(), "{path}");
    }
    let user = candidate.join("user");
    let project = candidate.join("project");
    let loaded = settings::Roots {
        user: Some(&user),
        project: Some(&project),
        managed: None,
    }
    .resolve(&Environment::default(), CommandIds::default(), &[], &[])
    .unwrap();
    assert!(!loaded.resolved.config.ui.mouse);
    assert_eq!(loaded.resolved.config.ui.theme, "deep.dusk");
    let names = fs::read_dir(user.join("themes"))
        .unwrap()
        .map(|entry| entry.unwrap().file_name());
    let listing = scan_typed(&user.join("themes"), names, |_, _| ());
    let themes = listing.rpc.themes.iter().map(|theme| theme.name.as_str());
    assert_eq!(themes.collect::<Vec<_>>(), ["deep.dusk", "dusk"]);
    assert!(listing.rpc.skipped.is_empty());
}

#[test]
fn migrating_a_palette_preserves_terminal_and_gui_data() {
    use kage_plugin::typed_input::inventory::{
        Action, Roots,
        conversion::{Decision, Plan, Request},
    };
    use std::os::unix::fs::PermissionsExt;
    let home = tempfile::tempdir().unwrap();
    let stage = tempfile::Builder::new()
        .permissions(std::fs::Permissions::from_mode(0o700))
        .tempdir()
        .unwrap();
    let legacy = r##"base="kage-dawn"
transparent=true
[colors]
muted_fg="bright-red"
[groups]
KageWarning={fg="#102030",bold=true}
KageMarkdownLink={link="KageWarning"}
[gui]
"ui.foreground"="#abcdef"
"##;
    std::fs::create_dir(home.path().join("themes")).unwrap();
    std::fs::write(home.path().join("themes/dusk.toml"), legacy).unwrap();
    let mut plan = Plan::inspect(Roots {
        user: Some(home.path()),
        ..Roots::default()
    })
    .unwrap();
    for i in 0..plan.items().len() {
        let choice = match plan.items()[i].action {
            Action::ComparePalette => Decision::Convert,
            Action::Preserve => Decision::LeaveOriginal,
            _ => panic!("unexpected palette row"),
        };
        plan.decide(i, choice).unwrap();
    }
    let request = Request {
        parent: stage.path(),
        environment: &kage_core::config::composition::Environment::default(),
        builtin: &[],
        overridable: &[],
        accept_provider_denial: true,
        authority: &|_| panic!("unexpected project"),
        verify_theme: super::verify_converted_theme,
    };
    assert_eq!(plan.stage(&request).unwrap().themes, 1);
    let root = stage.path().join("candidate/user");
    let path = root.join("themes/dusk.theme.stav");
    assert_eq!(
        std::fs::metadata(&path).unwrap().permissions().mode() & 0o777,
        0o600
    );
    let (checked, revision) = super::CheckedTheme::read_revision(&root, "dusk").unwrap();
    let mut other = revision;
    other[0] ^= 1;
    assert!(!super::verify_converted_theme(&root, "dusk", legacy, other));
    assert_eq!(checked.user_theme().gui["ui.foreground"], "#abcdef");
    assert!(checked.terminal_groups().unwrap().groups["KageWarning"].bold);
    assert!(!super::verify_converted_theme(
        &root,
        "dusk",
        &legacy.replace("#abcdef", "#123456"),
        revision
    ));
    assert!(!super::verify_converted_theme(
        &root,
        "dusk",
        &legacy.replace("#102030", "#123456"),
        revision
    ));
}
