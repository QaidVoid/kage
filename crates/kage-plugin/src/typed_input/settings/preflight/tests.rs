use std::collections::BTreeSet;
use std::fs;
use std::os::unix::fs::symlink;
use std::path::Path;

use kage_core::config::composition::project::{Challenge, Change, Status};
use kage_core::config::composition::{self, Origin};
use kage_core::config::{Config, TrustPart};
use kage_core::permissions::PermissionAction;
use tempfile::tempdir;

use super::*;

impl Roots<'_> {
    fn review_fixture(&self, request: &Request<'_>) -> Result<(Settings, Report), Error> {
        self.review_in_environment(request, &Environment::default(), &|request| {
            Ok(fixture_facts(request))
        })
    }
}

// Only this crate's capture and decision behavior is under test here.
// Semantic authority fixtures run against the native adapter in kage-cli.
fn fixture_facts(
    request: kage_core::config::composition::project::FactRequest<'_>,
) -> kage_core::config::composition::project::AuthorityFacts {
    use kage_core::config::composition::project::AuthorityFacts;
    AuthorityFacts {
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

fn stale(roots: &Roots<'_>, token: &Challenge) {
    let result = roots.review_fixture(&selected(None, Decision::Accept(token)));
    assert!(matches!(
        result,
        Err(Error::Composition(composition::Error::Stale))
    ));
}

#[test]
fn excluded_sources_are_not_opened_or_substituted_for_incomplete_selected_sources() {
    let dir = tempdir().unwrap();
    let root = dir.path();
    symlink("missing", root.join(".kage")).unwrap();
    let roots = Roots {
        project: Some(root),
        ..Roots::default()
    };
    let (settings, report) = roots.review_fixture(&Request::default()).unwrap();
    assert!(matches!(report.status, Status::Excluded));
    assert_eq!(
        report.excluded_source,
        Some("Project settings were not selected. Include this project to read its safe settings.")
    );
    assert!(settings.revisions.is_empty());
    assert!(
        Roots::default()
            .review_fixture(&Request::default())
            .unwrap()
            .1
            .excluded_source
            .is_none()
    );
    assert!(matches!(
        roots.review_fixture(&selected(None, Decision::Inspect)),
        Err(Error::Inventory)
    ));
    let empty = tempdir().unwrap();
    let roots = Roots {
        project: Some(empty.path()),
        ..Roots::default()
    };
    let (settings, report) = inspect(&roots, None);
    assert!(matches!(report.status, Status::Covered));
    assert_eq!(settings.resolved.config, Config::default());
    write(empty.path(), ".kage/agents", "not a directory");
    assert!(matches!(
        roots.review_fixture(&selected(None, Decision::Inspect)),
        Err(Error::Inventory)
    ));
}

#[test]
fn an_earlier_project_settings_name_is_not_discovered() {
    let dir = tempdir().unwrap();
    let root = dir.path();
    write(root, ".kage/config.stav", GATED);
    let roots = Roots {
        project: Some(root),
        ..Roots::default()
    };
    let (settings, report) = inspect(&roots, None);
    assert!(matches!(report.status, Status::Covered));
    assert!(settings.revisions.is_empty());
    assert_eq!(settings.resolved.config, Config::default());
}

#[test]
fn safe_data_and_fixed_reasons_survive_without_user_settings() {
    let dir = tempdir().unwrap();
    let roots = project(
        dir.path(),
        r#"ui = { theme = "mine" }
provider = { default_model = "selected" }
agents = { max_depth = 2 }
plugins = { disabled = ["off"], enabled = ["private"], dir = "private", registry = "private" }
keybindings = { leader = "x", timeoutlen = 1, bindings = { gg = "native.scroll" } }
host = { web = true }
trust = { paths = ["/"] }
models = { auto_refresh = false }
sessions = { group = "private" }
shell = { program = "private" }"#,
    );
    let (settings, report) = inspect(&roots, None);
    let cfg = &settings.resolved.config;
    assert_eq!(cfg.ui.theme, "mine");
    assert_eq!(cfg.provider.default_model, "selected");
    assert_eq!(cfg.agents.max_depth, 2);
    assert_eq!(cfg.plugins.disabled, ["off"]);
    assert!(cfg.plugins.enabled.is_empty());
    assert_eq!(cfg.shell.program, None);
    assert!(cfg.trust.is_default());
    assert_eq!(cfg.keybindings, Config::default().keybindings);
    assert!(settings.bindings.project.is_some_and(|map| map.len() == 1));
    assert_eq!(
        report.user_only,
        BTreeSet::from([
            "plugins.enabled",
            "plugins.dir",
            "plugins.registry",
            "keybindings.leader",
            "keybindings.timeoutlen",
            "host",
            "trust",
            "models",
            "sessions"
        ])
    );
    assert!(report.excluded_source.is_none());
    let reasons: std::collections::BTreeMap<_, _> = report.filtered_settings().collect();
    assert_eq!(reasons.len(), report.user_only.len());
    assert!(reasons["sessions"].contains("directory selection"));
    assert!(reasons["plugins.enabled"].contains("allowlist"));
    assert!(reasons["models"].contains("refresh"));
    assert!(reasons.values().all(|reason| !reason.contains("private")));
    assert_eq!(report.withheld, BTreeSet::from([TrustPart::Shell]));
    assert!(matches!(report.status, Status::Pending(_)));
    let (settings, _) = approve(&roots);
    assert_eq!(
        settings.resolved.config.shell.program.as_deref(),
        Some("private")
    );
    assert_eq!(
        settings.resolved.config.sessions,
        Config::default().sessions
    );
    assert!(settings.resolved.config.trust.is_default());
    assert!(settings.resolved.config.plugins.enabled.is_empty());
}

#[test]
fn full_standing_trust_never_allows_user_only_endpoints_or_package_controls() {
    let dir = tempdir().unwrap();
    let root = dir.path();
    write(
        root,
        "kage.config.stav",
        r#"trust = { paths = ["/"] }
plugins = { enabled = ["keep"] }"#,
    );
    for data in [
        r#"providers = { overrides = { private = { base_url = "private" } } }
acp = { agents = { private = { command = "private" } } }
plugins = { enabled = ["private"] }"#,
        r#"tools = { generate_music = { base_url = "private" }, edit_image = { enabled = true }, generate_image = { api_key_env = "private" }, generate_speech = { voice = "private" }, rename = { generate_music = "private" } }"#,
    ] {
        let mut roots = project(root, data);
        roots.user = Some(root);
        let (settings, report) = inspect(&roots, None);
        let cfg = settings.resolved.config;
        assert!(matches!(report.status, Status::Covered));
        assert!(!report.user_only.is_empty());
        assert!(cfg.providers.is_default());
        assert!(cfg.acp.agents.is_empty());
        assert!(cfg.tools.is_default());
        assert!(!cfg.plugins.loads("future"));
        assert!(cfg.plugins.loads("keep"));
    }
}

#[test]
fn the_project_catalog_is_not_a_safety_classifier() {
    let dir = tempdir().unwrap();
    for id in [
        "native.send",
        "help",
        "native.scroll.now",
        "local.review",
        "action:Send",
        "/quit",
    ] {
        let data = format!(r#"keybindings = {{ bindings = {{ gg = "{id}" }} }}"#);
        let roots = project(dir.path(), &data);
        let mut request = selected(None, Decision::Inspect);
        let ids = [id];
        request.commands = CommandIds {
            user: &ids,
            project: &ids,
        };
        assert!(matches!(
            roots.review_fixture(&request),
            Err(Error::Input(_))
        ));
        assert!(matches!(
            roots.resolve(&Environment::default(), request.commands, &[], &[]),
            Err(Error::Input(_))
        ));
    }
    for data in [
        r#"plugins = { capabilities = { bad = ["exec"] } }"#,
        r#"plugins = { config = { private = "private" } }"#,
        r#"import "./private.stav""#,
        r#"ui = exact({ theme = "private" })"#,
    ] {
        let roots = project(dir.path(), data);
        let err = roots
            .review_fixture(&selected(None, Decision::Inspect))
            .err()
            .unwrap();
        assert!(!format!("{err} {err:?}").contains("private"));
        assert!(err.to_string().contains("schema"));
    }
}

const GATED: &str = r#"ui = { mouse = false }
mcp = { servers = { "x.y" = { command = "private", args = ["1"] } } }
tools = { web_search = { engine = "searxng", url = "https://private.invalid" } }
permissions = { mcp = { "x.y" = "allow", "z" = "ask" } }
shell = { program = "private" }"#;

#[test]
fn decline_and_mismatch_withhold_the_whole_nonstanding_remainder() {
    let dir = tempdir().unwrap();
    let root = dir.path();
    let roots = project(root, GATED);
    for decision in [Decision::Inspect, Decision::Decline] {
        let (settings, report) = roots.review_fixture(&selected(None, decision)).unwrap();
        let cfg = settings.resolved.config;
        assert_eq!(report.withheld.len(), 4);
        assert!(cfg.mcp.servers.is_empty());
        assert_eq!(cfg.permissions.mcp_action("x.y"), PermissionAction::Ask);
        assert_eq!(cfg.shell.program, None);
        assert!(cfg.tools.web_search.url.is_none());
        assert!(!cfg.ui.mouse);
        assert!(!format!("{:?}", report.changes).contains("private"));
        assert_eq!(
            matches!(report.status, Status::Declined),
            matches!(decision, Decision::Decline)
        );
    }
    let (settings, record) = approve(&roots);
    let cfg = settings.resolved.config;
    assert_eq!(cfg.permissions.mcp_action("x.y"), PermissionAction::Allow);
    assert_eq!(cfg.mcp.servers["x.y"].args, ["1"]);
    assert_eq!(
        cfg.tools.web_search.url.as_deref(),
        Some("https://private.invalid")
    );
    let edited = GATED
        .replace("false", "true")
        .replace(
            r#""x.y" = "allow", "z" = "ask""#,
            r#""z" = "ask", "x.y" = "allow""#,
        )
        .replace(
            r#"command = "private", args = ["1"]"#,
            r#"args = ["1"], command = "private""#,
        );
    let (settings, report) = inspect(&project(root, &edited), Some(&record));
    assert!(matches!(report.status, Status::Reused));
    assert!(settings.resolved.config.ui.mouse);
    let (settings, report) = inspect(
        &project(root, &edited.replace("private.invalid", "decoy.invalid")),
        Some(&record),
    );
    assert_eq!(report.changes[&TrustPart::Tools], Change::Changed);
    assert_eq!(report.withheld.len(), 4);
    assert!(settings.resolved.config.mcp.servers.is_empty());
    assert!(settings.resolved.config.shell.program.is_none());
    let (_, report) = inspect(
        &project(root, edited.rsplit_once('\n').unwrap().0),
        Some(&record),
    );
    assert_eq!(report.changes[&TrustPart::Shell], Change::Removed);
    assert!(report.withheld.contains(&TrustPart::Mcp));
}

#[test]
fn both_sides_subtract_standing_but_new_approval_never_stores_it() {
    let dir = tempdir().unwrap();
    let root = dir.path();
    let mut roots = project(root, GATED);
    let (_, original) = approve(&roots);
    roots.user = Some(root);
    write(
        root,
        "kage.config.stav",
        r#"trust = { parts = { "/" = ["shell"] } }"#,
    );
    let (settings, report) = inspect(&roots, Some(&original));
    assert!(matches!(report.status, Status::Reused));
    assert_eq!(
        settings.resolved.origin(&["shell", "program"]),
        Origin::Project
    );
    let (_, partial) = approve(&roots);
    write(root, "kage.config.stav", "");
    let (settings, report) = inspect(&roots, Some(&partial));
    assert!(matches!(report.status, Status::Pending(_)));
    assert!(settings.resolved.config.mcp.servers.is_empty());
    assert_eq!(report.changes[&TrustPart::Shell], Change::Added);
}

#[test]
fn overlapping_canonical_paths_union_parts_without_matching_component_prefixes() {
    let dir = tempdir().unwrap();
    let base = dir.path();
    let child = base.join("repo/selected");
    let roots = project(
        &child,
        r#"shell = { program = "fixture" }
mcp = { allow_sampling = true }
permissions = { mcp = { "*" = "allow" } }"#,
    );
    let alias = base.join("alias");
    symlink(base.join("repo"), &alias).unwrap();
    write(
        base,
        "kage.config.stav",
        &format!(
            r#"trust = {{ parts = {{ "{}" = ["shell"] }} }}"#,
            alias.display()
        ),
    );
    write(
        base,
        "kage.managed.stav",
        &crate::typed_input::render::source(crate::typed_input::Role::Managed, super::super::MANAGED,
            serde_json::json!({"schema":1,"trust":{"parts":{(base.join("rep").to_str().unwrap()):["permissions"],(child.to_str().unwrap()):["mcp"]}}}).as_object().unwrap()).unwrap(),
    );
    fs::create_dir(base.join("rep")).unwrap();
    let roots = Roots {
        user: Some(base),
        managed: Some(base),
        ..roots
    };
    let (settings, report) = roots
        .review_fixture(&selected(None, Decision::Decline))
        .unwrap();
    assert_eq!(
        report.standing,
        BTreeSet::from([TrustPart::Shell, TrustPart::Mcp])
    );
    assert!(settings.resolved.config.mcp.allow_sampling);
    assert_eq!(
        settings.resolved.config.shell.program.as_deref(),
        Some("fixture")
    );
    assert_eq!(
        settings.resolved.config.permissions.mcp_action("s"),
        PermissionAction::Ask
    );
}

#[test]
fn malformed_policy_blocks_even_a_later_repair_or_full_standing_trust() {
    let dir = tempdir().unwrap();
    let root = dir.path();
    let mut roots = project(root, r#"shell = { program = "fixture" }"#);
    roots.user = Some(root);
    roots.managed = Some(root);
    write(
        root,
        "kage.managed.stav",
        "trust { paths = [\"/\"] }\nschema = 1\n",
    );
    write(
        root,
        "kage.config.stav",
        r#"trust = { paths = ["private"] }"#,
    );
    let err = roots
        .review_fixture(&selected(None, Decision::Inspect))
        .err()
        .unwrap();
    assert!(matches!(
        err,
        Error::Composition(composition::Error::Policy(Origin::User))
    ));
    write(root, "kage.config.stav", "");
    write(
        root,
        ".kage/kage.config.stav",
        r#"permissions = { tools = { private = { deny = ["[private"] } } }"#,
    );
    let err = roots
        .review_fixture(&selected(None, Decision::Inspect))
        .err()
        .unwrap();
    assert!(matches!(
        err,
        Error::Composition(composition::Error::Policy(Origin::Project))
    ));
    assert!(!format!("{err} {err:?}").contains("private"));
}

#[test]
fn fresh_consent_binds_safe_edits_trusted_inputs_and_the_selected_root() {
    let dir = tempdir().unwrap();
    let other = tempdir().unwrap();
    let root = dir.path();
    let mut roots = project(root, GATED);
    let token = pending(inspect(&roots, None).1);
    let mut unavailable = selected(None, Decision::Accept(&token));
    unavailable.commands.project = &[];
    assert!(matches!(
        roots.review_fixture(&unavailable),
        Err(Error::Composition(composition::Error::Stale))
    ));
    stale(&project(other.path(), GATED), &token);
    stale(&project(root, &GATED.replace("false", "true ")), &token);
    stale(&project(root, &GATED.replace("private", "changed")), &token);
    project(root, GATED);
    let (_, record) = approve(&roots);
    assert!(matches!(
        inspect(&project(other.path(), GATED), Some(&record))
            .1
            .status,
        Status::Pending(_)
    ));
    let alias = root.join(".kage/..");
    let roots_alias = Roots {
        project: Some(&alias),
        ..roots
    };
    assert!(matches!(
        inspect(&roots_alias, Some(&record)).1.status,
        Status::Pending(_)
    ));
    roots.user = Some(root);
    write(root, "kage.config.stav", r#"ui = { theme = "one" }"#);
    let token = pending(inspect(&roots, None).1);
    write(root, "kage.config.stav", r#"ui = { theme = "two" }"#);
    stale(&roots, &token);
    write(root, "kage.config.stav", r#"trust = { paths = ["/"] }"#);
    stale(&roots, &token);
}

#[test]
fn both_homes_and_all_shadowed_files_are_bound_even_without_config() {
    let dir = tempdir().unwrap();
    let root = dir.path();
    let roots = Roots {
        project: Some(root),
        ..Roots::default()
    };
    for home in [".agents", ".kage"] {
        for path in ["AGENTS.md", "agents/private.MD", "skills/private/SKILL.md"] {
            write(root, &format!("{home}/{path}"), "private1");
        }
    }
    let token = pending(inspect(&roots, None).1);
    let (_, report) = roots
        .review_fixture(&selected(None, Decision::Accept(&token)))
        .unwrap();
    let Status::Accepted(record) = report.status else {
        panic!("expected approval")
    };
    assert_eq!(report.admitted_files.len(), 3);
    assert!(report.admitted_files.values().all(|files| files.len() == 2));
    for (path, part) in [
        (".agents/AGENTS.md", TrustPart::Instructions),
        (".kage/agents/private.MD", TrustPart::Agents),
        (".agents/skills/private/SKILL.md", TrustPart::Skills),
    ] {
        write(root, path, "private2");
        stale(&roots, &token);
        let (_, report) = inspect(&roots, Some(&record));
        assert!(report.admitted_files.is_empty());
        assert_eq!(report.changes[&part], Change::Changed);
        assert_eq!(report.withheld.len(), 3);
        assert!(!format!("{:?}", report.changes).contains("private"));
        write(root, path, "private1");
    }
    fs::rename(
        root.join(".agents/agents/private.MD"),
        root.join(".agents/agents/other.MD"),
    )
    .unwrap();
    stale(&roots, &token);
    fs::write(root.join(".agents/AGENTS.md"), [0xff]).unwrap();
    assert!(matches!(
        roots.review_fixture(&selected(Some(&record), Decision::Inspect)),
        Err(Error::Inventory)
    ));
}

#[test]
fn pending_consent_includes_the_standing_inventory_and_the_previous_record() {
    let dir = tempdir().unwrap();
    let root = dir.path();
    let mut roots = project(root, r#"shell = { program = "initial" }"#);
    roots.user = Some(root);
    write(
        root,
        "kage.config.stav",
        r#"trust = { parts = { "/" = ["instructions"] } }"#,
    );
    write(root, ".kage/AGENTS.md", "old");
    let (_, record) = approve(&roots);
    write(root, ".kage/AGENTS.md", "new");
    let (_, report) = inspect(&roots, Some(&record));
    assert!(matches!(report.status, Status::Reused));
    write(
        root,
        ".kage/kage.config.stav",
        r#"shell = { program = "changed" }"#,
    );
    let (_, report) = inspect(&roots, Some(&record));
    assert!(report.admitted_files.contains_key(&TrustPart::Instructions));
    let token = pending(report);
    stale(&roots, &token);
    write(root, ".kage/AGENTS.md", "old");
    assert!(matches!(
        roots.review_fixture(&selected(Some(&record), Decision::Accept(&token))),
        Err(Error::Composition(composition::Error::Stale))
    ));
}

#[test]
fn selected_settings_share_one_checked_batch_and_never_skip_an_oversized_inventory() {
    let dir = tempdir().unwrap();
    let root = dir.path();
    let name = "a".repeat(1_500);
    let data =
        format!(r#"ui = {{ theme = "{name}", theme_dark = "{name}", theme_light = "{name}" }}"#);
    let mut roots = project(root, &data);
    inspect(&roots, None);
    write(root, "kage.config.stav", &data);
    roots.user = Some(root);
    let err = roots
        .review_fixture(&selected(None, Decision::Inspect))
        .err()
        .unwrap();
    assert!(err.to_string().contains("decoded-limit"));
    roots.user = None;
    write(
        root,
        ".agents/AGENTS.md",
        &"a".repeat(crate::typed_input::syntax::FILE_BYTES + 1),
    );
    assert!(matches!(
        roots.review_fixture(&selected(None, Decision::Inspect)),
        Err(Error::Inventory)
    ));
}

#[test]
fn project_directory_expansion_is_refused_without_losing_user_policy_or_a_clear() {
    let dir = tempdir().unwrap();
    let root = dir.path();
    let user = r#"permissions = { extra_dirs = ["/fixture-user"], tools = { edit = { deny = ["fixture-only"] } } }
        trust = { paths = ["/"] }"#;
    write(root, "kage.config.stav", user);
    let mut roots = project(
        root,
        r#"permissions = { extra_dirs = ["/fixture-project-private"] }"#,
    );
    roots.user = Some(root);
    let err = roots
        .review_fixture(&selected(None, Decision::Inspect))
        .err()
        .expect("project paths must be refused even under standing trust");
    assert!(err.to_string().contains("user or managed"));
    assert!(!format!("{err} {err:?}").contains("fixture-project-private"));
    write(root, ".kage/kage.config.stav", "ui = { mouse = false }");
    assert_eq!(
        inspect(&roots, None)
            .0
            .resolved
            .config
            .permissions
            .extra_dirs,
        ["/fixture-user"]
    );
    write(
        root,
        ".kage/kage.config.stav",
        "permissions = { extra_dirs = [] }",
    );
    let (settings, report) = inspect(&roots, None);
    assert!(matches!(report.status, Status::Covered));
    let permissions = settings.resolved.config.permissions;
    assert!(permissions.extra_dirs.is_empty());
    assert_eq!(
        permissions.check("edit", "fixture-only"),
        PermissionAction::Deny
    );
}

#[test]
fn selected_config_is_checked_only_against_the_inventoried_project_root() {
    let dir = tempdir().unwrap();
    let other = tempdir().unwrap();
    let roots = project(dir.path(), "ui = { mouse = false }");
    let selected_root = inventory::capture(dir.path()).unwrap().root;
    let different_root = inventory::capture(other.path()).unwrap().root;
    assert_ne!(selected_root, different_root);
    let err = roots
        .check(
            CommandIds::default(),
            super::super::USER,
            Some(different_root),
            None,
        )
        .err()
        .unwrap();
    assert!(matches!(&err, Error::Input(input) if input.is_source_unavailable()));
    assert!(err.to_string().contains("project-root-changed"));
    assert!(!err.to_string().contains(other.path().to_str().unwrap()));
    assert!(
        roots
            .check(
                CommandIds::default(),
                super::super::USER,
                Some(selected_root),
                None,
            )
            .is_ok()
    );
    let root_without_config = Roots {
        project: Some(other.path()),
        ..Roots::default()
    };
    assert!(matches!(
        inspect(&root_without_config, None).1.status,
        Status::Covered
    ));
}
