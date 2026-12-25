//! Staging and fingerprint behavior of a checked reload: identical
//! inputs hash the same, any changed resolved input moves the
//! fingerprint into staging, and a failed input refuses the whole
//! staging.

use std::fs;
use std::path::Path;

use kage_core::config::composition::Environment;
use kage_plugin::typed_input::CommandIds;
use kage_plugin::typed_input::api::{Capability, example};
use kage_plugin::typed_input::extension::{ConsentV1, Prepared, inspect};
use kage_plugin::typed_input::settings::Roots;

use super::StagedReload;

/// The checked settings document one staging resolves, with an empty
/// project layer beside it.
fn roots<'a>(root: &'a Path, user: &'a str) -> Roots<'a> {
    fs::write(root.join("kage.config.stav"), user).unwrap();
    fs::create_dir_all(root.join(".kage")).unwrap();
    fs::write(root.join(".kage/kage.config.stav"), "").unwrap();
    Roots {
        user: Some(root),
        managed: None,
        project: Some(root),
    }
}

/// One prepared package with the example module under `parent/<owner>`,
/// its sources kept on disk so a test can change the bytes and prepare
/// again.
fn prepare_at(parent: &Path, owner: &str) -> Prepared {
    let example = example(false);
    let module = example[2].1.replace("local-review", owner);
    prepare_with_module(parent, owner, &module)
}

/// One prepared package whose review module carries `module` instead of
/// the example body.
fn prepare_with_module(parent: &Path, owner: &str, module: &str) -> Prepared {
    let root = parent.join(owner);
    fs::create_dir_all(root.join("modules")).unwrap();
    for (name, body) in example(false) {
        let body = body.replace("local-review", owner);
        fs::write(root.join(name), body).unwrap();
    }
    fs::write(root.join("modules/review.stav"), module).unwrap();
    let (descriptor, revision) = inspect(&root, owner).unwrap();
    let grants: Vec<Capability> = descriptor.requests.iter().copied().collect();
    Prepared::new(
        &ConsentV1 {
            root: &root,
            owner,
            revision,
            grants: &grants,
        },
        &[],
    )
    .unwrap()
}

/// Stage from `root` with no granted commands and, per package, no
/// default shortcuts.
fn stage(
    root: &Path,
    user: &str,
    theme_root: Option<&Path>,
    packages: Vec<Prepared>,
) -> Result<StagedReload, String> {
    let defaults = packages.iter().map(|_| Vec::new()).collect();
    StagedReload::stage(
        &roots(root, user),
        &Environment::default(),
        CommandIds::default(),
        &[],
        &[],
        theme_root,
        0,
        packages,
        defaults,
    )
}

/// Write one minimal checked theme document.
fn theme(root: &Path, name: &str, groups: &str) {
    fs::create_dir_all(root.join("themes")).unwrap();
    fs::write(
        root.join("themes").join(format!("{name}.theme.stav")),
        groups,
    )
    .unwrap();
}

#[test]
fn identical_inputs_hash_one_fingerprint_and_changed_inputs_move_it() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("config");
    fs::create_dir_all(&root).unwrap();
    let package_dir = dir.path().join("packages");
    fs::create_dir_all(&package_dir).unwrap();
    let staged = stage(&root, "", None, vec![prepare_at(&package_dir, "alpha")]).unwrap();
    let first = staged.fingerprint();

    // The same resolved inputs stage to the same fingerprint.
    let again = stage(&root, "", None, vec![prepare_at(&package_dir, "alpha")]).unwrap();
    assert_eq!(again.fingerprint(), first);

    // A changed package byte moves the fingerprint.
    let changed = stage(
        &root,
        "",
        None,
        vec![prepare_with_module(
            &package_dir,
            "alpha",
            "fn summarize(scope: Str) -> List<CommandEffect> = [insert(\"Now #{scope}\")]\n\
             fn finished(count: Int) -> List<StatusEffect> = [badge(\"Finished #{count} runs\")]\n",
        )],
    )
    .unwrap();
    assert_ne!(changed.fingerprint(), first);

    // A changed settings document moves the fingerprint.
    let changed = stage(
        &root,
        "keybindings = {bindings = {}}\n",
        None,
        vec![prepare_at(&package_dir, "alpha")],
    )
    .unwrap();
    assert_ne!(changed.fingerprint(), first);

    // A changed plugin loads decision moves the fingerprint.
    let changed = stage(
        &root,
        "plugins = {disabled = [\"alpha\"]}\n",
        None,
        vec![prepare_at(&package_dir, "alpha")],
    )
    .unwrap();
    assert_ne!(changed.fingerprint(), first);

    // A changed theme document moves the fingerprint.
    theme(
        &root,
        "ember",
        "groups = { KageMuted = {fg = \"#123456\"} }",
    );
    let themed = stage(
        &root,
        "ui = {theme = \"ember\"}\n",
        Some(&root),
        vec![prepare_at(&package_dir, "alpha")],
    )
    .unwrap();
    assert_ne!(themed.fingerprint(), first);
    fs::write(
        root.join("themes/ember.theme.stav"),
        "groups = { KageMuted = {fg = \"#654321\"} }",
    )
    .unwrap();
    let recolored = stage(
        &root,
        "ui = {theme = \"ember\"}\n",
        Some(&root),
        vec![prepare_at(&package_dir, "alpha")],
    )
    .unwrap();
    assert_ne!(recolored.fingerprint(), themed.fingerprint());
}

#[test]
fn a_grant_decision_below_the_requests_refuses_the_package_before_staging() {
    let dir = tempfile::tempdir().unwrap();
    let package_dir = dir.path().join("packages");
    fs::create_dir_all(&package_dir).unwrap();
    let root = package_dir.join("alpha");
    fs::create_dir_all(root.join("modules")).unwrap();
    for (name, body) in example(false) {
        let body = body.replace("local-review", "alpha");
        fs::write(root.join(name), body).unwrap();
    }
    let (_descriptor, revision) = inspect(&root, "alpha").unwrap();
    let error = Prepared::new(
        &ConsentV1 {
            root: &root,
            owner: "alpha",
            revision,
            grants: &[Capability::DraftInsert],
        },
        &[],
    )
    .err()
    .expect("grants below the requests must refuse the package");
    assert_eq!(error.code(), "extension-grants");
}

#[test]
fn an_unreadable_theme_refuses_the_whole_staging() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("config");
    fs::create_dir_all(&root).unwrap();
    let package_dir = dir.path().join("packages");
    fs::create_dir_all(&package_dir).unwrap();
    let error = stage(
        &root,
        "ui = {theme = \"ember\"}\n",
        None,
        vec![prepare_at(&package_dir, "alpha")],
    )
    .err()
    .expect("a missing theme must refuse the staging");
    assert!(error.contains("theme"), "{error}");
    theme(
        &root,
        "ember",
        "groups = { KageMuted = {fg = \"#123456\"} }",
    );
    let staged = stage(
        &root,
        "ui = {theme = \"ember\"}\n",
        Some(&root),
        vec![prepare_at(&package_dir, "alpha")],
    )
    .unwrap();
    assert_eq!(staged.theme().name, "ember");
}

#[test]
fn a_malformed_settings_document_refuses_the_whole_staging() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("config");
    fs::create_dir_all(&root).unwrap();
    let package_dir = dir.path().join("packages");
    fs::create_dir_all(&package_dir).unwrap();
    let error = stage(
        &root,
        "ui = {theme = ",
        None,
        vec![prepare_at(&package_dir, "alpha")],
    )
    .err()
    .expect("a malformed settings document must refuse the staging");
    assert!(error.starts_with("settings:"), "{error}");
    assert!(stage(&root, "", None, vec![prepare_at(&package_dir, "alpha")]).is_ok());
}

#[test]
fn the_staged_theme_builds_the_shell_highlights() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("config");
    fs::create_dir_all(&root).unwrap();
    let package_dir = dir.path().join("packages");
    fs::create_dir_all(&package_dir).unwrap();
    theme(
        &root,
        "ember",
        "groups = { KageMuted = {fg = \"#123456\"} }",
    );
    let staged = stage(
        &root,
        "ui = {theme = \"ember\"}\n",
        Some(&root),
        vec![prepare_at(&package_dir, "alpha")],
    )
    .unwrap();
    let shell = staged.build_shell().unwrap();
    assert_eq!(
        shell.highlights.resolve("KageMuted").fg.as_deref(),
        Some("#123456")
    );
}

#[test]
fn a_bundled_theme_with_a_custom_option_pick_builds_the_picked_groups() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("config");
    fs::create_dir_all(&root).unwrap();
    let package_dir = dir.path().join("packages");
    fs::create_dir_all(&package_dir).unwrap();
    theme(
        &root,
        "ember",
        "groups = { KageMuted = {fg = \"#123456\"} }",
    );
    let staged = stage(
        &root,
        "ui = {theme = \"default\", theme_dark = \"ember\", theme_light = \"ember\"}\n",
        Some(&root),
        vec![prepare_at(&package_dir, "alpha")],
    )
    .unwrap();
    // The build closure is asked for the option pick, not for the
    // configured bundled name, so the staged groups must load there.
    assert_eq!(staged.theme().name, "ember");
    let shell = staged.build_shell().unwrap();
    assert_eq!(
        shell.highlights.resolve("KageMuted").fg.as_deref(),
        Some("#123456")
    );
}
