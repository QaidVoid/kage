use super::*;
use crate::typed_input::{CommandIds, settings};
use kage_core::config::composition::Origin;
use std::fs;
use std::os::unix::fs::{PermissionsExt, symlink};
use tempfile::{Builder, TempDir};

fn private() -> TempDir {
    Builder::new()
        .permissions(fs::Permissions::from_mode(0o700))
        .tempdir()
        .unwrap()
}

fn request<'a>(output: &'a Path, env: &'a Environment) -> Request<'a> {
    Request {
        parent: output,
        environment: env,
        builtin: &["native"],
        overridable: &["native"],
        accept_provider_denial: true,
        authority: &|request| {
            use kage_core::config::TrustPart;
            Ok(kage_core::config::composition::project::AuthorityFacts {
                parts: [
                    TrustPart::Mcp,
                    TrustPart::Permissions,
                    TrustPart::Tools,
                    TrustPart::Shell,
                ]
                .into_iter()
                .filter(|part| request.project.contains_key(part.as_str()))
                .map(|part| (part, [0; 32]))
                .collect(),
                host_default: request.compare_host.then_some([0; 32]),
            })
        },
        verify_theme: |_, _, _, _| panic!("unexpected theme"),
    }
}

fn user(root: &Path) -> Roots<'_> {
    Roots {
        user: Some(root),
        ..Roots::default()
    }
}

fn reviewed(roots: Roots<'_>) -> Plan<'_> {
    let mut plan = Plan::inspect(roots).unwrap();
    for i in 0..plan.items().len() {
        let decision = disposition(&plan.items()[i]).unwrap();
        plan.decide(i, decision).unwrap();
    }
    plan
}

#[test]
fn explicit_defaults_restrictions_and_escaped_values_survive_without_materializing_defaults() {
    let input = private();
    let output = private();
    let original = r#"
[provider]
default_model = 'native/example'
[ui]
mouse = true
[plugins]
enabled = ['only']
disabled = ['off']
[keybindings]
bindings = {}
[acp.agents.example]
command = 'C:\Program Files\agent.exe'
args = ['hello "there"', '#{private}']
env = {TOKEN='SECRET'}
[providers.native]
image_generation = true
[tools.custom]
enabled = false
"#;
    fs::write(input.path().join("config.toml"), original).unwrap();
    let env = Environment::from_fields(
        serde_json::from_value(serde_json::json!({"ui":{"mouse":false}})).unwrap(),
    );
    let report = reviewed(user(input.path()))
        .stage(&request(output.path(), &env))
        .unwrap();
    assert!(report.effective.user.is_empty());
    assert!(report.baseline.user.is_empty());
    assert!(!format!("{report:?}").contains("SECRET"));
    let root = output.path().join("candidate/user");
    let path = root.join("kage.config.stav");
    assert_eq!(
        fs::metadata(&path).unwrap().permissions().mode() & 0o777,
        0o600
    );
    assert_eq!(
        fs::metadata(&root).unwrap().permissions().mode() & 0o777,
        0o700
    );
    assert_eq!(
        fs::read_to_string(input.path().join("config.toml")).unwrap(),
        original
    );
    assert!(!input.path().join("kage.config.stav").exists());
    let candidate = settings::Roots {
        user: Some(&root),
        ..settings::Roots::default()
    };
    let checked = candidate
        .resolve(
            &Environment::default(),
            CommandIds::default(),
            &["native"],
            &["native"],
        )
        .unwrap();
    assert_eq!(
        checked.resolved.config,
        kage_core::config::Config::parse_legacy(original).unwrap()
    );
    assert_eq!(checked.resolved.origin(&["ui", "mouse"]), Origin::User);
    assert_eq!(checked.resolved.origin(&["ui", "theme"]), Origin::Default);
    assert_eq!(
        checked.resolved.user_model.as_deref(),
        Some("native/example")
    );
    assert!(!checked.resolved.config.plugins.loads("future"));
    assert!(checked.bindings.user.is_some_and(|b| b.is_empty()));
}

#[test]
fn project_settings_stay_separate_and_lost_authority_is_reported() {
    let home = private();
    let work = private();
    let output = private();
    fs::write(
        home.path().join("config.toml"),
        "[plugins]\ndisabled=['off']\n[ui]\nmouse=true",
    )
    .unwrap();
    fs::create_dir(work.path().join(".kage")).unwrap();
    fs::write(work.path().join(".kage/config.toml"),"[plugins]\ndisabled=['local']\n[plugins.capabilities]\nnotes=['net']\n[permissions.tools.shell]\ndefault='deny'\n[ui]\nmouse=false").unwrap();
    let roots = Roots {
        user: Some(home.path()),
        project: Some(work.path()),
        ..Roots::default()
    };
    let report = reviewed(roots)
        .stage(&request(output.path(), &Environment::default()))
        .unwrap();
    assert!(report.effective.safe.is_empty());
    assert_eq!(report.effective.approved, ["plugins"]);
    let user = fs::read_to_string(output.path().join("candidate/user/kage.config.stav")).unwrap();
    let root = output.path().join("candidate/project/.kage");
    let project = fs::read_to_string(root.join("kage.config.stav")).unwrap();
    assert!(!user.contains("local"));
    assert!(project.contains("local") && project.contains("deny"));
    assert!(!project.contains("capabilities"));
    assert!(!project.contains("net"));
}

#[test]
fn grants_state_and_unrecognized_code_need_explicit_dispositions() {
    let home = private();
    let output = private();
    let roots = user(home.path());
    fs::write(home.path().join("config.toml"),"[plugins.capabilities]\nexample=['exec']\n[plugins.config.example]\ntoken='SECRET'\n[hooks]\nunknown='SECRET'").unwrap();
    fs::write(home.path().join("init.lua"), "error('SECRET')").unwrap();
    let env = Environment::default();
    let mut req = request(output.path(), &env);
    let mut plan = Plan::inspect(roots).unwrap();
    let grant = plan
        .items()
        .iter()
        .position(|r| r.kind == Kind::Grant)
        .unwrap();
    assert_eq!(
        plan.decide(grant, Decision::Convert),
        Err(Error::Unresolved)
    );
    assert_eq!(plan.stage(&req), Err(Error::Unresolved));
    req.accept_provider_denial = false;
    assert_eq!(reviewed(roots).stage(&req), Err(Error::ProviderPolicy));
    assert!(!output.path().join("candidate").exists());
    req.accept_provider_denial = true;
    let report = reviewed(roots).stage(&req).unwrap();
    assert_eq!(report.effective.user, ["plugins"]);
    let generated =
        fs::read_to_string(output.path().join("candidate/user/kage.config.stav")).unwrap();
    assert!(!generated.contains("SECRET") && !generated.contains("exec"));
    assert!(!output.path().join("candidate/user/init.stav").exists());
}

#[test]
fn stale_reviews_and_occupied_or_linked_staging_roots_never_overwrite_files() {
    let home = private();
    let output = private();
    let roots = user(home.path());
    let file = home.path().join("config.toml");
    fs::write(&file, "[ui]\nmouse=true").unwrap();
    let plan = reviewed(roots);
    fs::write(&file, "[ui]\nmouse=false").unwrap();
    let env = Environment::default();
    let req = request(output.path(), &env);
    assert_eq!(plan.stage(&req), Err(Error::Inventory));
    assert_eq!(
        reviewed(roots).stage(&request(home.path(), &env)),
        Err(Error::Storage)
    );
    symlink(home.path(), output.path().join("candidate")).unwrap();
    assert_eq!(reviewed(roots).stage(&req), Err(Error::Storage));
    assert!(!home.path().join("user").exists());
    assert_eq!(fs::read_to_string(file).unwrap(), "[ui]\nmouse=false");
}

#[test]
fn a_restrictive_project_allowlist_cannot_vanish() {
    let work = private();
    let output = private();
    fs::create_dir(work.path().join(".kage")).unwrap();
    fs::write(
        work.path().join(".kage/config.toml"),
        "[plugins]\nenabled=['local']",
    )
    .unwrap();
    let roots = Roots {
        project: Some(work.path()),
        ..Roots::default()
    };
    assert_eq!(
        reviewed(roots).stage(&request(output.path(), &Environment::default())),
        Err(Error::Check)
    );
    assert!(!output.path().join("candidate").exists());
}

#[test]
fn omitted_and_explicit_default_models_differ_even_under_a_project_override() {
    let model = kage_core::config::Config::default().provider.default_model;
    for present in [true, false] {
        let home = private();
        let project = private();
        let output = private();
        if present {
            fs::write(
                home.path().join("config.toml"),
                format!("[provider]\ndefault_model='{model}'"),
            )
            .unwrap();
        }
        fs::create_dir(project.path().join(".kage")).unwrap();
        fs::write(
            project.path().join(".kage/config.toml"),
            "[provider]\ndefault_model='native/project'\n[plugins]\ndisabled=['project']",
        )
        .unwrap();
        let roots = Roots {
            user: Some(home.path()),
            project: Some(project.path()),
            ..Roots::default()
        };
        let env = Environment::from_fields(
            serde_json::from_value(serde_json::json!({"provider":{"default_model":"native/temp"}}))
                .unwrap(),
        );
        let report = reviewed(roots)
            .stage(&request(output.path(), &env))
            .unwrap();
        assert!(report.baseline.safe.is_empty() && report.effective.safe.is_empty());
        let user = output.path().join("candidate/user");
        let work = output.path().join("candidate/project");
        assert_eq!(user.join("kage.config.stav").exists(), present);
        let candidate = settings::Roots {
            user: present.then_some(user.as_path()),
            project: Some(&work),
            managed: None,
        };
        let resolve = |env: &Environment| {
            candidate
                .resolve(env, CommandIds::default(), &["native"], &["native"])
                .unwrap()
                .resolved
        };
        let without = resolve(&Environment::default());
        assert_eq!(
            without.user_model.as_deref(),
            present.then_some(model.as_str())
        );
        assert_eq!(without.config.provider.default_model, "native/project");
        assert_eq!(resolve(&env).config.provider.default_model, "native/temp");
    }
}

#[test]
fn malformed_private_input_never_becomes_a_diagnostic_or_a_partial_edit() {
    let home = private();
    let output = private();
    let roots = user(home.path());
    fs::write(
        home.path().join("config.toml"),
        "[permissions.tools.shell]\nsecret_deny=['SECRET']",
    )
    .unwrap();
    let result = reviewed(roots).stage(&request(output.path(), &Environment::default()));
    assert_eq!(result, Err(Error::Unsupported));
    assert!(!format!("{result:?}").contains("SECRET"));
    assert!(!output.path().join("candidate").exists());
}

#[test]
fn an_explicitly_empty_user_allowlist_never_widens_a_project_restriction() {
    let home = private();
    let work = private();
    let out = private();
    fs::write(home.path().join("config.toml"), "[plugins]\nenabled=[]").unwrap();
    fs::create_dir(work.path().join(".kage")).unwrap();
    fs::write(
        work.path().join(".kage/config.toml"),
        "[plugins]\nenabled=['one']",
    )
    .unwrap();
    let roots = Roots {
        user: Some(home.path()),
        project: Some(work.path()),
        ..Roots::default()
    };
    assert_eq!(
        reviewed(roots).stage(&request(out.path(), &Environment::default())),
        Err(Error::Check)
    );
    assert!(!out.path().join("candidate").exists());
}

#[test]
fn a_user_allowlist_narrower_than_the_project_retains_future_restrictions() {
    let home = private();
    let work = private();
    let output = private();
    fs::write(
        home.path().join("config.toml"),
        "[plugins]\nenabled=['one']",
    )
    .unwrap();
    fs::create_dir(work.path().join(".kage")).unwrap();
    fs::write(
        work.path().join(".kage/config.toml"),
        "[plugins]\nenabled=['one','two']",
    )
    .unwrap();
    let roots = Roots {
        user: Some(home.path()),
        project: Some(work.path()),
        ..Roots::default()
    };
    let report = reviewed(roots)
        .stage(&request(output.path(), &Environment::default()))
        .unwrap();
    assert_eq!(report.baseline.approved, ["plugins"]);
    let user = fs::read_to_string(output.path().join("candidate/user/kage.config.stav")).unwrap();
    assert!(user.contains("one") && !user.contains("two"));
    let root = output.path().join("candidate/project/.kage");
    let project = fs::read_to_string(root.join("kage.config.stav")).unwrap();
    assert!(!project.contains("enabled"));
}

#[test]
fn configured_paths_require_a_separate_choice_and_stay_out_of_the_candidate() {
    let home = private();
    let output = private();
    fs::write(
        home.path().join("config.toml"),
        "[plugins]\ndir='/missing/SECRET'",
    )
    .unwrap();
    let mut plan = reviewed(user(home.path()));
    let row = plan
        .items()
        .iter()
        .position(|item| item.kind == Kind::CustomPath)
        .unwrap();
    assert_eq!(
        plan.decide(row, Decision::AcceptLoss),
        Err(Error::Unresolved)
    );
    plan.decide(row, Decision::LeaveCustomRoot).unwrap();
    let report = plan
        .stage(&request(output.path(), &Environment::default()))
        .unwrap();
    assert_eq!(report.baseline.user, ["plugins"]);
    let user = fs::read_to_string(output.path().join("candidate/user/kage.config.stav")).unwrap();
    assert!(!user.contains("SECRET"));
}

#[test]
fn numeric_gui_tokens_need_manual_review_before_staging() {
    let home = private();
    let output = private();
    fs::create_dir(home.path().join("themes")).unwrap();
    fs::write(home.path().join("themes/example.toml"), "[gui]\naccent = 7").unwrap();
    assert_eq!(
        reviewed(user(home.path())).stage(&request(output.path(), &Environment::default())),
        Err(Error::Palette)
    );
    assert!(!output.path().join("candidate").exists());
}

#[test]
fn unexpected_staged_inputs_or_changed_palettes_prevent_a_success_report() {
    let home = private();
    fs::create_dir(home.path().join("themes")).unwrap();
    for name in ["a", "b"] {
        fs::write(
            home.path().join("themes").join(format!("{name}.toml")),
            "base='default'",
        )
        .unwrap();
    }
    let env = Environment::default();
    for change in [
        (|root: &Path, name: &str, _: &str, _: [u8; 32]| {
            if name == "b" {
                fs::write(root.join("themes/a.theme.stav"), "base = \"other\"").unwrap();
            }
            true
        }) as fn(&Path, &str, &str, [u8; 32]) -> bool,
        |root, name, _, _| {
            if name == "b" {
                fs::write(root.join("kage.managed.stav"), "ui = { mouse = false }").unwrap();
            }
            true
        },
    ] {
        let output = private();
        let mut req = request(output.path(), &env);
        req.verify_theme = change;
        assert_eq!(reviewed(user(home.path())).stage(&req), Err(Error::Check));
    }
}

#[test]
fn one_config_cannot_supply_both_project_and_user_policy() {
    let work = private();
    let user = work.path().join(".kage");
    fs::create_dir(&user).unwrap();
    fs::write(user.join("config.toml"), "[trust]\npaths=['/']").unwrap();
    let output = private();
    let roots = Roots {
        user: Some(&user),
        project: Some(work.path()),
        ..Roots::default()
    };
    let result = reviewed(roots).stage(&request(output.path(), &Environment::default()));
    assert!(result.is_err());
    assert!(!output.path().join("candidate").exists());
}

#[test]
fn a_literal_redaction_marker_survives_in_an_authored_argument() {
    let home = private();
    let output = private();
    fs::write(
        home.path().join("config.toml"),
        "[acp.agents.example]\ncommand='example'\nargs=['<redacted>']",
    )
    .unwrap();
    let report = reviewed(user(home.path()))
        .stage(&request(output.path(), &Environment::default()))
        .unwrap();
    assert!(report.baseline.user.is_empty());
    assert!(
        fs::read_to_string(output.path().join("candidate/user/kage.config.stav"))
            .unwrap()
            .contains("<redacted>")
    );
}

#[test]
fn missing_optional_state_and_project_roots_remain_absent() {
    let home = private();
    let output = private();
    let absent = home.path().join("absent");
    fs::write(home.path().join("config.toml"), "[ui]\nmouse=true").unwrap();
    let roots = Roots {
        project: Some(&absent),
        state: Some(&absent),
        ..user(home.path())
    };
    reviewed(roots)
        .stage(&request(output.path(), &Environment::default()))
        .unwrap();
    assert!(!absent.exists());
    let user = output.path().join("candidate/user");
    assert!(user.join("kage.config.stav").is_file());
}

#[test]
fn checking_a_temporary_substitution_never_validates_the_generated_project() {
    let home = private();
    let output = private();
    fs::create_dir(home.path().join(".kage")).unwrap();
    fs::create_dir(home.path().join("themes")).unwrap();
    fs::write(home.path().join("themes/example.toml"), "base='default'").unwrap();
    fs::write(home.path().join(".kage/config.toml"), "[ui]\nmouse=true").unwrap();
    let roots = Roots {
        project: Some(home.path()),
        ..user(home.path())
    };
    let env = Environment::default();
    let mut req = request(output.path(), &env);
    req.verify_theme = |root, _, _, _| {
        let project = root.parent().unwrap().join("project/.kage");
        let target = project.join("kage.config.stav");
        fs::rename(&target, target.with_extension("original")).unwrap();
        fs::write(&target, "ui = { mouse = false }").unwrap();
        true
    };
    let restore = |_: kage_core::config::composition::project::FactRequest<'_>| {
        let project = output.path().join("candidate/project/.kage");
        let target = project.join("kage.config.stav");
        let orig = target.with_extension("original");
        if orig.exists() {
            fs::rename(orig, &target).unwrap();
        }
        Ok(kage_core::config::composition::project::AuthorityFacts::default())
    };
    req.authority = &restore;
    assert_eq!(reviewed(roots).stage(&req), Err(Error::Check));
}

#[test]
fn standing_policy_is_checked_at_the_selected_project_with_and_without_environment() {
    let work = private();
    let home = private();
    let output = private();
    fs::create_dir(work.path().join(".kage")).unwrap();
    fs::write(
        work.path().join(".kage/config.toml"),
        "[tools.shell]\nenabled=false\n[permissions.tools.agent]\ndefault='ask'",
    )
    .unwrap();
    let roots = Roots {
        project: Some(work.path()),
        ..user(home.path())
    };
    let env=Environment::from_fields(serde_json::from_value(serde_json::json!({"trust":{"parts":{(work.path().to_str().unwrap()):["permissions"]}}})).unwrap());
    let mut req = request(output.path(), &env);
    let fallback = req.authority;
    let authority = |request: kage_core::config::composition::project::FactRequest<'_>| {
        if request.compare_host
            && request.project.contains_key("permissions")
            && !request.project.contains_key("tools")
        {
            return Err(kage_core::config::composition::Error::ProjectRename);
        }
        fallback(request)
    };
    req.authority = &authority;
    assert_eq!(reviewed(roots).stage(&req), Err(Error::Check));
}

#[test]
fn dropping_a_project_directory_override_cannot_widen_user_write_access() {
    let home = private();
    let work = private();
    let a = private();
    let b = private();
    let output = private();
    let user = home.path().join("config.toml");
    fs::write(
        &user,
        format!(
            "[permissions]\nextra_dirs=[{:?},{:?}]\n[trust]\npaths=['/']",
            a.path(),
            b.path()
        ),
    )
    .unwrap();
    fs::create_dir(work.path().join(".kage")).unwrap();
    fs::write(
        work.path().join(".kage/config.toml"),
        format!("[permissions]\nextra_dirs=[{:?}]", a.path()),
    )
    .unwrap();
    let roots = Roots {
        project: Some(work.path()),
        user: Some(home.path()),
        ..Roots::default()
    };
    let env = Environment::default();
    let req = request(output.path(), &env);
    assert_eq!(reviewed(roots).stage(&req), Err(Error::Check));
    assert!(!output.path().join("candidate").exists());
    fs::write(
        &user,
        format!(
            "[permissions]\nextra_dirs=[{:?}]\n[trust]\npaths=['/']",
            a.path()
        ),
    )
    .unwrap();
    let report = reviewed(roots).stage(&req).unwrap();
    assert!(report.baseline.standing.is_empty());
}

#[test]
fn project_directory_and_descendants_cannot_be_staging_locations_under_any_case() {
    let parent = private();
    let work = parent.path().join("Project");
    let alias = parent.path().join("project");
    fs::create_dir(&work).unwrap();
    fs::create_dir(work.join("sub")).unwrap();
    let home = private();
    fs::write(home.path().join("config.toml"), "[ui]\nmouse=true").unwrap();
    let roots = Roots {
        user: Some(home.path()),
        project: Some(&work),
        ..Roots::default()
    };
    let env = Environment::default();
    let root = if alias.is_dir() { &alias } else { &work };
    for output in [root.clone(), root.join("sub")] {
        fs::set_permissions(&output, fs::Permissions::from_mode(0o700)).unwrap();
        let req = request(&output, &env);
        assert_eq!(reviewed(roots).stage(&req), Err(Error::Storage));
        assert!(!output.join("candidate").exists());
    }
}

#[test]
fn case_alias_of_a_missing_root_is_never_created_by_staging() {
    let work = private();
    fs::create_dir(work.path().join(".kage")).unwrap();
    fs::write(work.path().join(".kage/config.toml"), "[ui]\nmouse=true").unwrap();
    for suffix in ["CANDIDATE/project/.kage", "CANDIDATE"] {
        let out = private();
        let absent = out.path().join(suffix);
        let roots = Roots {
            user: Some(&absent),
            project: Some(work.path()),
            ..Roots::default()
        };
        assert_eq!(
            reviewed(roots).stage(&request(out.path(), &Environment::default())),
            Err(Error::Storage)
        );
        assert!(!out.path().join("candidate").exists());
    }
}

#[test]
fn case_alias_of_a_renamed_palette_does_not_count_as_a_discoverable_theme() {
    let home = private();
    let output = private();
    fs::create_dir(home.path().join("themes")).unwrap();
    for file in ["a.toml", "b.toml"] {
        fs::write(home.path().join("themes").join(file), "base='default'").unwrap();
    }
    let env = Environment::default();
    let mut req = request(output.path(), &env);
    req.verify_theme = |root, name, _, _| {
        if name == "b" {
            let dir = root.join("themes");
            fs::rename(dir.join("a.theme.stav"), dir.join("tmp")).unwrap();
            fs::rename(dir.join("tmp"), dir.join("a.theme.STAV")).unwrap();
        }
        true
    };
    assert_eq!(reviewed(user(home.path())).stage(&req), Err(Error::Check));
}

#[test]
fn case_alias_of_an_existing_source_theme_destination_blocks_staging() {
    let home = private();
    let output = private();
    let themes = home.path().join("themes");
    fs::create_dir(&themes).unwrap();
    fs::write(themes.join("dusk.toml"), "base='default'").unwrap();
    fs::write(themes.join("dusk.theme.STAV"), "retain").unwrap();
    let env = Environment::default();
    let mut req = request(output.path(), &env);
    req.verify_theme = |_, _, _, _| true;
    let plan = reviewed(user(home.path()));
    if themes.join("dusk.theme.stav").exists() {
        assert_eq!(plan.stage(&req), Err(Error::Unresolved));
        assert!(!output.path().join("candidate").exists());
    } else {
        assert_eq!(plan.stage(&req).unwrap().themes, 1);
    }
    assert_eq!(
        fs::read_to_string(themes.join("dusk.theme.STAV")).unwrap(),
        "retain"
    );
}

#[test]
fn only_a_current_theme_name_occupies_the_staging_destination() {
    let home = private();
    let themes = home.path().join("themes");
    fs::create_dir(&themes).unwrap();
    fs::write(themes.join("dusk.toml"), "base='default'").unwrap();
    fs::write(themes.join("dusk.stav"), "retain").unwrap();
    fs::write(home.path().join("config.stav"), "retain").unwrap();
    let env = Environment::default();
    let output = private();
    let mut req = request(output.path(), &env);
    req.verify_theme = |_, _, _, _| true;
    let plan = reviewed(user(home.path()));
    assert_eq!(plan.stage(&req).unwrap().themes, 1);
    let staged = output.path().join("candidate/user/themes");
    assert!(staged.join("dusk.theme.stav").is_file());
    assert!(!staged.join("dusk.stav").exists());
    let earlier = fs::read_to_string(themes.join("dusk.stav")).unwrap();
    assert_eq!(earlier, "retain");

    fs::write(themes.join("dusk.theme.stav"), "retain").unwrap();
    let plan = Plan::inspect(user(home.path())).unwrap();
    assert!(
        plan.items()
            .iter()
            .any(|i| i.kind == Kind::Destination && disposition(i).is_none())
    );
}

#[test]
fn an_unrelated_theme_file_with_the_longest_name_does_not_block_staging() {
    for suffix in [".stav", ".v2.stav"] {
        let home = private();
        let output = private();
        let themes = home.path().join("themes");
        fs::create_dir(&themes).unwrap();
        fs::write(home.path().join("config.toml"), "[ui]\nmouse=true").unwrap();
        let name = "a".repeat(255 - suffix.len());
        let earlier = themes.join(format!("{name}{suffix}"));
        fs::write(&earlier, "retain").unwrap();
        let report = reviewed(user(home.path()))
            .stage(&request(output.path(), &Environment::default()))
            .unwrap();
        assert_eq!(report.themes, 0);
        let staged = output.path().join("candidate/user");
        let config = fs::read_to_string(staged.join("kage.config.stav")).unwrap();
        assert!(config.contains("mouse = true"), "{config}");
        assert!(!staged.join("themes").exists());
        assert_eq!(fs::read_to_string(&earlier).unwrap(), "retain");
    }
}

#[test]
fn case_alias_of_a_palette_selected_without_discovery_needs_manual_review() {
    for suffixes in [
        &["TOML", "theme.STAV"][..],
        &["TOML"][..],
        &["theme.STAV"][..],
        &["THEME.stav"][..],
    ] {
        let home = private();
        let output = private();
        let themes = home.path().join("themes");
        fs::create_dir(&themes).unwrap();
        fs::write(home.path().join("config.toml"), "[ui]\ntheme='dusk'").unwrap();
        for suffix in suffixes {
            fs::write(themes.join(format!("dusk.{suffix}")), "base='default'").unwrap();
        }
        let result =
            reviewed(user(home.path())).stage(&request(output.path(), &Environment::default()));
        if themes.join("dusk.theme.stav").exists() || themes.join("dusk.toml").exists() {
            assert_eq!(result, Err(Error::Unresolved));
            assert!(!output.path().join("candidate").exists());
        } else {
            assert_eq!(result.unwrap().themes, 0);
        }
        for suffix in suffixes {
            assert_eq!(
                fs::read_to_string(themes.join(format!("dusk.{suffix}"))).unwrap(),
                "base='default'"
            );
        }
    }
}

#[test]
fn a_missing_source_cannot_share_the_staging_parent_under_an_alternate_spelling() {
    let project = private();
    fs::create_dir(project.path().join(".kage")).unwrap();
    fs::write(
        project.path().join(".kage/config.toml"),
        "[ui]\nmouse = true",
    )
    .unwrap();
    for spelling in ["candidate.", "Candidate..", "CANDID~1", "candidate "] {
        let stage = private();
        let absent = stage.path().join(spelling).join("project/.kage");
        let roots = Roots {
            user: Some(&absent),
            project: Some(project.path()),
            ..Roots::default()
        };
        let result = reviewed(roots).stage(&request(stage.path(), &Environment::default()));
        assert_eq!(result, Err(Error::Storage));
        assert!(!stage.path().join("candidate").exists());
        assert!(!absent.exists());
    }
}
