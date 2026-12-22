use std::{collections::BTreeSet, fs, path::Path};
use tempfile::tempdir;

use kage_core::config::composition::project::{
    Approval, Challenge, Change, Decision, Report, Status,
};
use kage_core::config::composition::{self, Environment};
use kage_core::config::{Config, TrustPart};
use kage_plugin::typed_input::CommandIds;
use kage_plugin::typed_input::settings::preflight::{Request, Source};
use kage_plugin::typed_input::settings::{Error, Roots, Settings};

use super::facts;

trait RootFixture {
    fn review_fixture(&self, request: &Request<'_>) -> Result<(Settings, Report), Error>;
}

impl RootFixture for Roots<'_> {
    fn review_fixture(&self, request: &Request<'_>) -> Result<(Settings, Report), Error> {
        self.review_in_environment(request, &Environment::default(), &facts)
    }
}

fn selected<'a>(stored: Option<&'a Approval>, decision: Decision<'a>) -> Request<'a> {
    Request {
        source: Source::Selected,
        commands: CommandIds {
            project: &["native.scroll"],
            user: &["local.review"],
        },
        stored,
        decision,
        ..Request::default()
    }
}

fn write(root: &Path, path: &str, text: &str) {
    let file = root.join(path);
    fs::create_dir_all(file.parent().unwrap()).unwrap();
    fs::write(file, text).unwrap();
}

fn project<'a>(root: &'a Path, text: &str) -> Roots<'a> {
    write(root, ".kage/kage.config.stav", text);
    Roots {
        project: Some(root),
        ..Roots::default()
    }
}

fn inspect(roots: &Roots<'_>, stored: Option<&Approval>) -> (Settings, Report) {
    roots
        .review_fixture(&selected(stored, Decision::Inspect))
        .unwrap()
}

fn pending(report: Report) -> Challenge {
    let Status::Pending(token) = report.status else {
        panic!("expected a pending project")
    };
    token
}

fn approve(roots: &Roots<'_>) -> (Settings, Approval) {
    let token = pending(inspect(roots, None).1);
    let (settings, report) = roots
        .review_fixture(&selected(None, Decision::Accept(&token)))
        .unwrap();
    let Status::Accepted(record) = report.status else {
        panic!("expected approval")
    };
    (settings, record)
}

#[test]
fn inherited_launch_and_server_rules_reapprove_on_material_endpoint_change() {
    let dir = tempdir().unwrap();
    let root = dir.path();
    for (data, field) in [
        (
            r#"mcp = { servers = { "x.y" = { args = ["fixture"] } } }"#,
            "command",
        ),
        (
            r#"mcp = { servers = { "x.y" = { headers = { private = "private" } } } }"#,
            "url",
        ),
        (r#"permissions = { mcp = { "x.y" = "allow" } }"#, "url"),
        (
            r#"permissions = { tools = { "x.y__read" = { default = "allow" } } }"#,
            "command",
        ),
    ] {
        let mut roots = project(root, data);
        roots.user = Some(root);
        let original = format!(r#"mcp = {{ servers = {{ "x.y" = {{ {field} = "private1" }} }} }}"#);
        write(root, "kage.config.stav", &original);
        let (_, record) = approve(&roots);
        write(
            root,
            "kage.config.stav",
            &original.replace("private1", "private2"),
        );
        let (settings, report) = inspect(&roots, Some(&record));
        assert!(matches!(report.status, Status::Pending(_)));
        assert!(settings.resolved.config.permissions.is_default());
        assert!(settings.resolved.config.mcp.servers["x.y"].args.is_empty());
        assert!(
            settings.resolved.config.mcp.servers["x.y"]
                .headers
                .is_empty()
        );
        assert!(!format!("{:?}", report.changes).contains("private"));
    }
}

#[test]
fn a_shell_permission_targets_the_effective_program() {
    let dir = tempdir().unwrap();
    let root = dir.path();
    let mut roots = project(
        root,
        r#"permissions = { tools = { shell = { default = "allow" } } }"#,
    );
    roots.user = Some(root);
    write(
        root,
        "kage.config.stav",
        r#"shell = { program = "initial" }"#,
    );
    let (_, record) = approve(&roots);
    write(
        root,
        "kage.config.stav",
        r#"shell = { program = "changed" }"#,
    );
    let (settings, report) = inspect(&roots, Some(&record));
    assert!(settings.resolved.config.permissions.is_default());
    assert_eq!(report.withheld, BTreeSet::from([TrustPart::Permissions]));
}

#[test]
fn media_permissions_follow_the_selected_endpoint_for_all_four_tools() {
    let dir = tempdir().unwrap();
    let root = dir.path();
    for name in [
        "generate_image",
        "edit_image",
        "generate_music",
        "generate_speech",
    ] {
        for (id, provider) in [
            (
                "fixture",
                r#"providers = { custom = { fixture = { base_url = "https://old.invalid", api_key_env = "FIXTURE_KEY_REF", models_url = "https://models.invalid" } } }"#,
            ),
            (
                "openai",
                r#"providers = { overrides = { openai = { base_url = "https://old.invalid", api_key_env = "FIXTURE_KEY_REF" } } }"#,
            ),
        ] {
            let data =
                format!(r#"permissions = {{ tools = {{ {name} = {{ default = "allow" }} }} }}"#);
            let mut roots = project(root, &data);
            roots.user = Some(root);
            let user = format!("{provider}\n{}", media(name, id, None));
            write(root, "kage.config.stav", &user);
            let request = |stored, decision| Request {
                builtin: &["openai"],
                overridable: &["openai"],
                ..selected(stored, decision)
            };
            let (_, report) = roots
                .review_fixture(&request(None, Decision::Inspect))
                .unwrap();
            let token = pending(report);
            let (_, report) = roots
                .review_fixture(&request(None, Decision::Accept(&token)))
                .unwrap();
            let Status::Accepted(record) = report.status else {
                panic!("expected record")
            };
            for changed in [
                user.replace("old.invalid", "new.invalid"),
                user.replace("FIXTURE_KEY_REF", "ANOTHER_KEY_REF"),
            ] {
                write(root, "kage.config.stav", &changed);
                let (settings, report) = roots
                    .review_fixture(&request(Some(&record), Decision::Inspect))
                    .unwrap();
                assert!(!settings.resolved.config.permissions.allows_by_default(name));
                assert_eq!(
                    report.changes.get(&TrustPart::Permissions),
                    Some(&Change::Changed)
                );
            }
        }
    }
}

fn media(name: &str, provider: &str, direct: Option<&str>) -> String {
    let url = direct.map_or_else(String::new, |url| format!(r#", base_url = "{url}""#));
    format!(r#"tools = {{ {name} = {{ provider = "{provider}", model = "fixture"{url} }} }}"#)
}

#[test]
fn unrelated_and_direct_media_provider_edits_keep_exact_approval() {
    let dir = tempdir().unwrap();
    let root = dir.path();
    let mut roots = project(
        root,
        r#"permissions = { tools = { generate_image = { default = "allow" } } }"#,
    );
    roots.user = Some(root);
    for (id, direct) in [
        ("fixture", None),
        ("fixture", Some("https://direct.invalid")),
        ("fixture", Some("   ")),
    ] {
        let tools = media("generate_image", id, direct);
        let provider = r#"providers = { custom = {
            fixture = { base_url = "https://selected.invalid", models_url = "https://models.invalid" },
            other = { base_url = "https://independent.invalid", models_url = "https://models.invalid" }
        } }"#;
        let user = format!("{provider}\n{tools}");
        write(root, "kage.config.stav", &user);
        let (_, record) = approve(&roots);
        write(
            root,
            "kage.config.stav",
            &user.replace("independent.invalid", "different.invalid"),
        );
        assert!(matches!(
            inspect(&roots, Some(&record)).1.status,
            Status::Reused
        ));
        write(
            root,
            "kage.config.stav",
            &user.replace("selected.invalid", "different.invalid"),
        );
        let report = inspect(&roots, Some(&record)).1;
        if direct.is_some_and(|url| !url.trim().is_empty()) {
            assert!(matches!(report.status, Status::Reused));
        } else {
            assert!(matches!(report.status, Status::Pending(_)));
        }
    }
}

#[test]
fn delegation_approval_binds_effective_limits_not_ui() {
    let dir = tempdir().unwrap();
    for (name, limit, before, value) in [
        ("agent", "max_depth", 0, 1),
        ("swarm", "swarm_max_items", 5, 10),
    ] {
        let permission =
            format!(r#"permissions = {{ tools = {{ {name} = {{ default = "allow" }} }} }}"#);
        let original = format!("agents = {{ {limit} = {before} }}\n{permission}");
        let roots = project(dir.path(), &original);
        let (_, record) = approve(&roots);
        let ui = format!("{original}\nui = {{ mouse = false }}");
        assert!(matches!(
            inspect(&project(dir.path(), &ui), Some(&record)).1.status,
            Status::Reused
        ));
        let changed = format!("agents = {{ {limit} = {value} }}\n{permission}");
        let roots = project(dir.path(), &changed);
        let (settings, report) = inspect(&roots, Some(&record));
        assert!(!settings.resolved.config.permissions.allows_by_default(name));
        assert_eq!(
            report.changes.get(&TrustPart::Permissions),
            Some(&Change::Changed)
        );
    }
}

#[test]
fn delegation_binds_the_fallback_model_only_when_inherited() {
    let dir = tempdir().unwrap();
    for (agent_model, reused) in [("inherit", false), ("anthropic/pinned", true)] {
        let data = format!(
            r#"agents = {{ model = "{agent_model}" }}
        provider = {{ default_model = "anthropic/one" }}
        permissions = {{ tools = {{ agent = {{ default = "allow" }} }} }}"#
        );
        let roots = project(dir.path(), &data);
        let (_, record) = approve(&roots);
        let changed = project(dir.path(), &data.replace("anthropic/one", "anthropic/two"));
        let (_, report) = inspect(&changed, Some(&record));
        assert_eq!(matches!(report.status, Status::Reused), reused);
    }
}

#[test]
fn project_native_alias_collision_is_refused_when_dispatch_and_gate_can_disagree() {
    let root = tempdir().unwrap();
    let path = root.path();
    let mut roots = project(path, r#"tools = { rename = { shell = "runner" } }"#);
    roots.user = Some(path);
    write(
        path,
        "kage.config.stav",
        r#"tools = { rename = { agent = "shell" } }
    trust = { paths = ["/"] }"#,
    );
    let mut native = Config::default();
    native.tools.rename = std::collections::BTreeMap::from([
        ("agent".to_owned(), "shell".to_owned()),
        ("shell".to_owned(), "runner".to_owned()),
    ]);
    let registry = kage_tools::configured_registry(&native.tools, &native.shell);
    assert_eq!(registry.get("runner").unwrap().name(), "shell");
    let aliases = registry.alias_map();
    assert_eq!(aliases["runner"], "shell");
    assert_eq!(aliases["shell"], "agent");

    let denied = roots
        .review_fixture(&selected(None, Decision::Inspect))
        .err()
        .unwrap();
    assert!(matches!(
        denied,
        Error::Composition(composition::Error::ProjectRename)
    ));
    assert!(!denied.to_string().contains("runner"));

    write(
        path,
        ".kage/kage.config.stav",
        r#"tools = { rename = { read = "viewer" } }"#,
    );
    assert!(matches!(inspect(&roots, None).1.status, Status::Covered));
}

#[test]
fn project_permission_follows_inherited_route_until_real_registration_shadows_it() {
    let root = tempdir().unwrap();
    let path = root.path();
    let mut roots = project(
        path,
        r#"permissions = { tools = { read = { default = "ask" } } }"#,
    );
    roots.user = Some(path);
    let policy = |enabled: bool| {
        format!(
            r#"tools = {{ rename = {{ read = "shell", shell = "fixture_runner" }}, shell = {{ enabled = {enabled} }} }}"#
        )
    };
    write(path, "kage.config.stav", &policy(false));
    let (settings, record) = approve(&roots);
    let mut native = settings.resolved.config;
    let registry = kage_tools::configured_registry(&native.tools, &native.shell);
    assert_eq!(registry.get("fixture_runner").unwrap().name(), "read");
    let aliases = registry.alias_map();
    assert_eq!(aliases["fixture_runner"], "shell");
    assert_eq!(aliases["shell"], "read");

    native.tools.shell.enabled = true;
    let registry = kage_tools::configured_registry(&native.tools, &native.shell);
    assert_eq!(registry.get("fixture_runner").unwrap().name(), "shell");
    assert_eq!(aliases, registry.alias_map());
    write(path, "kage.config.stav", &policy(true));
    let err = roots
        .review_fixture(&selected(Some(&record), Decision::Inspect))
        .err()
        .unwrap();
    assert!(matches!(
        err,
        Error::Composition(composition::Error::ProjectRename)
    ));
    assert!(!err.to_string().contains("fixture_runner"));
}

#[test]
fn public_project_review_isolated_native_acceptance() {
    const CHILD: &str = "FIXTURE_PROJECT_REVIEW_ROOT";
    if std::env::var_os(CHILD).is_some_and(|value| value == "isolated")
        && std::env::args().any(|arg| arg == "--exact")
    {
        let root = tempdir().unwrap();
        native_acceptance(root.path());
        native_partial(root.path());
        return;
    }
    let root = tempdir().unwrap();
    let exe = std::env::current_exe().unwrap();
    let mut child = std::process::Command::new(exe);
    child
        .env_clear()
        .env(CHILD, "isolated")
        .env("HOME", root.path())
        .env("TMPDIR", root.path())
        .env("TMP", root.path())
        .env("TEMP", root.path())
        .env("KAGE_UI__MOUSE", "false");
    for key in [
        "XDG_CACHE_HOME",
        "XDG_CONFIG_HOME",
        "XDG_DATA_HOME",
        "XDG_STATE_HOME",
        "XDG_RUNTIME_DIR",
        "XDG_CONFIG_DIRS",
        "XDG_DATA_DIRS",
    ] {
        child.env(key, root.path());
    }
    let result = child
        .args([
            "--exact",
            "project_review::preflight_tests::public_project_review_isolated_native_acceptance",
        ])
        .output()
        .unwrap();
    assert!(
        result.status.success(),
        "isolated fixture failed: {}\n{}",
        String::from_utf8_lossy(&result.stdout),
        String::from_utf8_lossy(&result.stderr)
    );
}

fn native_acceptance(root: &Path) {
    use kage_core::permissions::PermissionAction::{Allow, Ask};
    let user = root.join("user");
    let one = root.join("one");
    let two = root.join("two");
    let config = r#"
        ui = { mouse = true }
        shell = { program = "fictional-manual-shell" }
        mcp = { servers = { fixture = { url = "https://endpoint.invalid" } } }
        permissions = { mcp = { fixture = "allow" } }
        models = { auto_refresh = true }
    "#;
    write(
        &user,
        "kage.config.stav",
        "tools = { other = { mcp_resource = { enabled = false } } }\nmodels = { auto_refresh = false }",
    );
    let excluded_path = root.join("excluded-absent");
    let excluded = Roots {
        user: Some(&user),
        project: Some(&excluded_path),
        ..Roots::default()
    };
    let (_, ignored) = excluded
        .review(&Request::default(), &|_| {
            panic!("excluded before any fact projection")
        })
        .unwrap();
    assert!(matches!(ignored.status, Status::Excluded));
    let mut one_roots = project(&one, config);
    one_roots.user = Some(&user);
    let mut two_roots = project(&two, config);
    two_roots.user = Some(&user);
    write(&one, ".kage/AGENTS.md", "First version");
    write(&two, ".kage/AGENTS.md", "First version");
    let review =
        |roots: &Roots<'_>, stored, decision| roots.review(&selected(stored, decision), &facts);
    let (pending_config, report) = review(&one_roots, None, Decision::Inspect).unwrap();
    assert!(!pending_config.resolved.config.ui.mouse);
    assert!(report.user_only.contains("models"));
    assert!(!pending_config.resolved.config.models.auto_refresh);
    assert!(report.admitted_files.is_empty());
    assert!(pending_config.resolved.config.mcp.servers.is_empty());
    assert!(pending_config.resolved.config.shell.program.is_none());
    let token = pending(report);
    let error = review(&two_roots, None, Decision::Accept(&token))
        .err()
        .unwrap();
    assert!(matches!(
        error,
        Error::Composition(composition::Error::Stale)
    ));
    write(&one, ".kage/AGENTS.md", "Later version");
    let error = review(&one_roots, None, Decision::Accept(&token))
        .err()
        .unwrap();
    assert!(matches!(
        error,
        Error::Composition(composition::Error::Stale)
    ));
    assert!(!error.to_string().contains("endpoint.invalid"));
    let (declined, report) = review(&one_roots, None, Decision::Decline).unwrap();
    assert!(matches!(report.status, Status::Declined));
    assert!(declined.resolved.config.mcp.servers.is_empty());
    let (_, report) = review(&one_roots, None, Decision::Inspect).unwrap();
    let token = pending(report);
    let (accepted, report) = review(&one_roots, None, Decision::Accept(&token)).unwrap();
    assert!(report.admitted_files.contains_key(&TrustPart::Instructions));
    let Status::Accepted(record) = report.status else {
        panic!("expected exact approval")
    };
    let (reused, report) = review(&one_roots, Some(&record), Decision::Inspect).unwrap();
    assert!(matches!(report.status, Status::Reused));
    assert_eq!(accepted.resolved.config, reused.resolved.config);

    assert_eq!(
        observe(&one, &declined.resolved.config),
        (vec![], Some(Ask))
    );
    assert_eq!(
        observe(&one, &accepted.resolved.config),
        (vec!["fixture".to_owned()], Some(Allow))
    );

    // Reload here is a fresh snapshot + redecision, not a live host reload.
    write(
        &one,
        ".kage/kage.config.stav",
        &config.replace("endpoint.invalid", "different.invalid"),
    );
    let (updated, report) = review(&one_roots, Some(&record), Decision::Inspect).unwrap();
    assert!(matches!(report.status, Status::Pending(_)));
    assert_eq!(observe(&one, &updated.resolved.config), (vec![], Some(Ask)));
    assert!(!report.changes.is_empty());
}

fn observe(
    root: &Path,
    native: &Config,
) -> (
    Vec<String>,
    Option<kage_core::permissions::PermissionAction>,
) {
    use crate::permissions::PermissionGate;
    use kage_core::permissions::PermissionAction::Ask;
    let registry = kage_tools::configured_registry(&native.tools, &native.shell);
    let manager = kage_mcp::McpManager::unstarted(
        &native.mcp,
        vec![root.to_path_buf()],
        None,
        None,
        kage_core::environment::Environment::captured(vec![]),
    );
    let servers: Vec<_> = manager.server_names().map(str::to_owned).collect();
    assert_eq!(manager.len(), 0);
    assert!(registry.get("fixture__inspect").is_none());
    let gate = PermissionGate::new(native.permissions.clone())
        .with_fallback(Ask)
        .with_aliases(registry.alias_map())
        .with_mcp_servers(servers.clone());
    (
        servers,
        gate.configured_verdict_fixture("fixture__inspect", &serde_json::json!({})),
    )
}

fn native_partial(root: &Path) {
    use kage_core::permissions::PermissionAction::{Allow, Deny};
    use serde_json::json;
    let user = root.join("partial-user");
    let selected_root = root.join("partial-project");
    let standing_path = serde_json::to_string(&selected_root).unwrap();
    write(
        &user,
        "kage.config.stav",
        &format!(
            r#"trust = {{ parts = {{ {standing_path} = ["permissions"] }} }}
        mcp = {{ servers = {{ fixture = {{ url = "https://trusted.invalid" }} }} }}
        plugins = {{ enabled = ["fixture-only"] }}"#
        ),
    );
    let data = r#"permissions = { mcp = { fixture = "allow" } }
    tools = { shell = { enabled = false } }
    plugins = { enabled = ["must-not-be-enabled"] }"#;
    let mut roots = project(&selected_root, data);
    roots.user = Some(&user);
    let request = selected(None, Decision::Inspect);
    let env = Environment::from_fields(
        json!({"permissions":{"mcp":{"fixture":"deny"}}})
            .as_object()
            .unwrap()
            .clone(),
    );
    let (current, report) = roots.review_in_environment(&request, &env, &facts).unwrap();
    assert!(matches!(report.status, Status::Pending(_)));
    assert!(report.standing.contains(&TrustPart::Permissions));
    assert!(report.withheld.contains(&TrustPart::Tools));
    assert!(report.user_only.contains("plugins.enabled"));
    assert!(current.resolved.env_changes);
    assert!(current.resolved.config.tools.shell.enabled);
    assert_eq!(current.resolved.config.plugins.enabled, ["fixture-only"]);
    assert_eq!(
        observe(&selected_root, &current.resolved.config).1,
        Some(Deny)
    );
    let (without, report) = roots
        .review_in_environment(&request, &Environment::default(), &facts)
        .unwrap();
    assert!(matches!(report.status, Status::Pending(_)));
    assert_eq!(
        observe(&selected_root, &without.resolved.config).1,
        Some(Allow)
    );

    write(
        &selected_root,
        ".kage/kage.config.stav",
        &format!(
            "permissions = {{ extra_dirs = [{}] }}",
            serde_json::to_string(&root.join("wont-be-opened")).unwrap()
        ),
    );
    assert!(matches!(
        roots.review_in_environment(&request, &Environment::default(), &facts),
        Err(Error::Composition(composition::Error::ProjectExtraDirs))
    ));
}

#[test]
fn conversion_rejects_aliases_that_cannot_pass_native_project_review() {
    use kage_plugin::typed_input::inventory::{
        Action, Roots as Legacy,
        conversion::{Decision as Choice, Error as Failure, Plan, Request as Stage},
    };
    use std::os::unix::fs::PermissionsExt;
    for (user, project, valid) in [
        (
            "[trust.parts]\n\"/\"=['tools']",
            "[mcp.servers.fixture]\ncommand='fixture'\n[tools.fixture__inspect]\nenabled=true",
            false,
        ),
        (
            "[tools.rename]\nagent='shell'\nshell='runner'\n[trust.parts]\n\"/\"=['permissions']",
            "[tools.shell]\nenabled=false\n[permissions.tools.agent]\ndefault='ask'",
            false,
        ),
        ("", "[tools.rename]\nread='agent'", false),
        (
            "[tools.rename]\nagent='shell'\n[trust]\npaths=['/']",
            "[tools.rename]\nshell='runner'",
            false,
        ),
        (
            "",
            "[agents]\nmax_depth=0\n[tools.rename]\nread='agent'",
            true,
        ),
    ] {
        let input = tempdir().unwrap();
        let output = tempdir().unwrap();
        fs::set_permissions(output.path(), fs::Permissions::from_mode(0o700)).unwrap();
        write(input.path(), "config.toml", user);
        write(input.path(), ".kage/config.toml", project);
        let mut plan = Plan::inspect(Legacy {
            user: Some(input.path()),
            project: Some(input.path()),
            ..Legacy::default()
        })
        .unwrap();
        for i in 0..plan.items().len() {
            let decision = match plan.items()[i].action {
                Action::Validate => Choice::Convert,
                Action::Preserve => Choice::LeaveOriginal,
                Action::ReviewPolicy => Choice::ReviewPolicy,
                other => panic!("unexpected action {other:?}"),
            };
            plan.decide(i, decision).unwrap();
        }
        let result = plan.stage(&Stage {
            parent: output.path(),
            environment: &Environment::default(),
            builtin: &[],
            overridable: &[],
            accept_provider_denial: true,
            authority: &facts,
            verify_theme: |_, _, _, _| panic!("unexpected theme"),
        });
        if valid {
            result.unwrap();
        } else {
            assert_eq!(result, Err(Failure::Check));
        }
    }
}
