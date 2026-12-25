#![cfg(target_os = "linux")]
//! Reload-churn memory budget for the native shell, measured in this
//! process against its private memory before anything mounts. The
//! churned case drives repeated changed and identical staged reloads
//! plus command-spec rebuilds and must detach near its baseline. The
//! pinned case keeps one owner attached to its generation across an
//! install and legitimately retains both generations until the
//! attachment is revoked.

use std::fmt::Write as _;
use std::fs;
use std::path::Path;
use std::sync::mpsc;

use kage_core::SessionId;
use kage_core::config::composition::Environment;
use kage_plugin::SharedUiState;
use kage_plugin::typed_input::CommandIds;
use kage_plugin::typed_input::api::example;
use kage_plugin::typed_input::extension::dispatch::Dispatcher;
use kage_plugin::typed_input::extension::{ConsentV1, Prepared, inspect};
use kage_plugin::typed_input::settings::Roots;
use kage_tui::app::shell::StagedReload;
use kage_tui::command::{OwnedArgSpec, PluginCommand};
use kage_tui::{App, RunRequest, shared_buffer};
use sha2::{Digest, Sha256};

/// Repetitions of each measurement, so a re-measurement sees the
/// spread the budgets absorb.
const RUNS: usize = 3;

/// Changed plus identical staged reloads and command rebuilds per run.
const CHURN_ROUNDS: usize = 64;

/// SHA-256 over the example package bytes the churn mounts. The
/// budgets are only meaningful for this fixture; a change here means
/// re-measure, then reset the constants deliberately.
const FROZEN_FIXTURE: &str = "efb7b25c4c8fbb485a835aa7590328f189de2cd4575e927f2d153fe0fa588542";

/// Retention while the shell stays mounted after the churn. Release
/// runs on one machine (Linux `x86_64`) measured 728 to 1000 KiB on
/// the first run in the process and 16 to 32 KiB once warm, over the
/// run's own baseline. The budget covers the cold first run.
const ATTACHED_BUDGET_KIB: u64 = 2 * 1024;

/// Retention after the app drops. The churn stops growing and a warm
/// run returns to within 16 to 32 KiB of its baseline; the cold first
/// run measured 728 to 1000 KiB kept by allocator arenas. The budget
/// covers that cold run.
const DETACHED_BUDGET_KIB: u64 = 2 * 1024;

/// Retention while one owner keeps its generation pinned across an
/// install: both generations' checked programs stay alive. Release
/// runs measured 260 to 720 KiB on the cold first run and 0 to 4 KiB
/// once warm. The budget covers the cold run.
const PINNED_BUDGET_KIB: u64 = 2 * 1024;

/// Retention after the pinned attachment is revoked and the host
/// drops. Release runs measured 12 to 816 KiB over baseline; the
/// budget covers the cold run.
const RELEASED_BUDGET_KIB: u64 = 2 * 1024;

/// Private memory of this process, in KiB.
fn rss_anon_kib() -> u64 {
    std::fs::read_to_string("/proc/self/status")
        .unwrap()
        .lines()
        .find_map(|line| line.strip_prefix("RssAnon:"))
        .and_then(|value| value.trim().trim_end_matches("kB").trim().parse().ok())
        .unwrap()
}

/// The fixture fingerprint: the example package documents in file
/// order, length-prefixed, under the churn owner name.
fn fixture_fingerprint() -> String {
    let mut hash = Sha256::new();
    for (name, body) in example(false) {
        hash.update((name.len() as u64).to_le_bytes());
        hash.update(name.as_bytes());
        hash.update((body.len() as u64).to_le_bytes());
        hash.update(body.as_bytes());
    }
    let digest: [u8; 32] = hash.finalize().into();
    let mut text = String::with_capacity(64);
    for byte in digest {
        let _ = write!(text, "{byte:02x}");
    }
    text
}

/// One prepared package of the frozen example under `parent/<owner>`.
fn prepare(parent: &Path, owner: &str) -> Prepared {
    let root = parent.join(owner);
    fs::create_dir_all(root.join("modules")).unwrap();
    for (name, body) in example(false) {
        let body = body.replace("local-review", owner);
        fs::write(root.join(name), body).unwrap();
    }
    let (descriptor, revision) = inspect(&root, owner).unwrap();
    let grants = descriptor.requests.iter().copied().collect::<Vec<_>>();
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

/// Write the settings document naming `theme` into `root`, the way
/// the host resolves the checked settings.
fn write_settings(root: &Path, theme: &str) {
    fs::create_dir_all(root.join(".kage")).unwrap();
    fs::write(
        root.join("kage.config.stav"),
        format!("ui = {{ theme = \"{theme}\" }}\n"),
    )
    .unwrap();
    fs::write(root.join(".kage/kage.config.stav"), "").unwrap();
}

/// Stage one reload from `root` over `packages`.
fn stage(root: &Path, packages: Vec<Prepared>) -> StagedReload {
    StagedReload::stage(
        &Roots {
            user: Some(root),
            managed: None,
            project: Some(root),
        },
        &Environment::default(),
        CommandIds {
            user: &["alpha.summarize"],
            project: &[],
        },
        &[],
        &[],
        None,
        0,
        packages,
        vec![Vec::new()],
    )
    .unwrap()
}

/// A mounted native shell over one staged reload of the fixture.
fn mounted(root: &Path, packages: &Path) -> (App, mpsc::Receiver<RunRequest>) {
    write_settings(root, "kage-shadow");
    let staged = stage(root, vec![prepare(packages, "alpha")]);
    let (tx, rx) = mpsc::channel();
    let mut app = App::from_shell(
        shared_buffer(),
        tx,
        staged.build_shell().unwrap(),
        SharedUiState::default(),
    );
    app.mount_commands(vec![prepare(packages, "alpha")], SessionId::new())
        .unwrap();
    app.reload_native_shell(stage(root, vec![prepare(packages, "alpha")]))
        .unwrap();
    (app, rx)
}

/// One command-spec rebuild offering a fresh command, so the reuse
/// cache either evicts (bounded) or grows this round.
fn churn_commands(round: usize) -> Vec<PluginCommand> {
    vec![PluginCommand {
        name: format!("churn{round}"),
        aliases: Vec::new(),
        is_override: false,
        description: format!("churn command {round}"),
        args: vec![OwnedArgSpec::Text {
            name: "input".into(),
            optional: false,
            hint: "<input>".into(),
        }],
    }]
}

/// Repeated changed and identical staged reloads plus command rebuilds
/// stay within their mounted budget, and after the shell drops the
/// process returns near its baseline. Each run starts from its own
/// directories, and the spread of the three runs is printed.
#[test]
#[ignore = "measures a release build: cargo test --release -p kage-cli --test reload_churn -- --ignored"]
fn reload_churn_detaches_near_its_baseline() {
    assert_eq!(
        fixture_fingerprint(),
        FROZEN_FIXTURE,
        "the churn fixture changed: re-measure the budgets, then reset them deliberately"
    );
    let mut attached = Vec::new();
    let mut detached = Vec::new();
    for run in 1..=RUNS {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("config");
        let packages = dir.path().join("packages");
        fs::create_dir_all(&root).unwrap();
        fs::create_dir_all(&packages).unwrap();
        let baseline = rss_anon_kib();
        let held = {
            let (mut app, _rx) = mounted(&root, &packages);
            for round in 0..CHURN_ROUNDS {
                let theme = if round % 2 == 0 {
                    "kimi-dark"
                } else {
                    "kage-shadow"
                };
                write_settings(&root, theme);
                let changed = stage(&root, vec![prepare(&packages, "alpha")]);
                assert!(
                    app.reload_native_shell(changed).unwrap(),
                    "run {run} round {round}: a changed reload swaps"
                );
                let identical = stage(&root, vec![prepare(&packages, "alpha")]);
                assert!(
                    !app.reload_native_shell(identical).unwrap(),
                    "run {run} round {round}: an identical reload reports"
                );
                app.set_plugin_commands(churn_commands(round));
            }
            rss_anon_kib().saturating_sub(baseline)
        };
        let released = rss_anon_kib().saturating_sub(baseline);
        eprintln!("run {run}: attached {held} KiB, detached {released} KiB over {baseline} KiB");
        assert!(
            held <= ATTACHED_BUDGET_KIB,
            "run {run} retained {held} KiB mounted, over the {ATTACHED_BUDGET_KIB} KiB budget"
        );
        assert!(
            released <= DETACHED_BUDGET_KIB,
            "run {run} retained {released} KiB detached, over the {DETACHED_BUDGET_KIB} KiB budget"
        );
        attached.push(held);
        detached.push(released);
    }
    let attached_min = attached.iter().min().unwrap();
    let attached_max = attached.iter().max().unwrap();
    let detached_min = detached.iter().min().unwrap();
    let detached_max = detached.iter().max().unwrap();
    eprintln!(
        "summary: attached {attached_min} to {attached_max} KiB, detached \
         {detached_min} to {detached_max} KiB"
    );
}

/// One owner that stays pinned to its generation across an install
/// retains both generations within its budget, further installs are
/// refused while the pin holds, and revoking the attachment releases
/// the retired generation.
#[test]
#[ignore = "measures a release build: cargo test --release -p kage-cli --test reload_churn -- --ignored"]
fn a_pinned_owner_retains_within_its_budget_and_releases_on_revoke() {
    let mut pinned = Vec::new();
    let mut released = Vec::new();
    for run in 1..=RUNS {
        let dir = tempfile::tempdir().unwrap();
        let packages = dir.path().join("packages");
        fs::create_dir_all(&packages).unwrap();
        let baseline = rss_anon_kib();
        let held = {
            let mut dispatcher = Dispatcher::start().unwrap();
            dispatcher
                .install(vec![prepare(&packages, "alpha")])
                .unwrap();
            let binding = dispatcher.bind(SessionId::new()).unwrap();
            // The owner keeps the first generation alive across this
            // install, so both stay retained.
            dispatcher
                .install(vec![prepare(&packages, "alpha")])
                .unwrap();
            let held = rss_anon_kib().saturating_sub(baseline);
            assert!(
                dispatcher
                    .install(vec![prepare(&packages, "alpha")])
                    .is_err(),
                "run {run}: an install over a pinned generation is refused"
            );
            dispatcher.revoke(&binding);
            dispatcher
                .install(vec![prepare(&packages, "alpha")])
                .unwrap();
            held
        };
        let after = rss_anon_kib().saturating_sub(baseline);
        eprintln!("run {run}: pinned {held} KiB, released {after} KiB over {baseline} KiB");
        assert!(
            held <= PINNED_BUDGET_KIB,
            "run {run} retained {held} KiB pinned, over the {PINNED_BUDGET_KIB} KiB budget"
        );
        assert!(
            after <= RELEASED_BUDGET_KIB,
            "run {run} retained {after} KiB after revoke, over the {RELEASED_BUDGET_KIB} KiB budget"
        );
        pinned.push(held);
        released.push(after);
    }
    let pinned_min = pinned.iter().min().unwrap();
    let pinned_max = pinned.iter().max().unwrap();
    let released_min = released.iter().min().unwrap();
    let released_max = released.iter().max().unwrap();
    eprintln!(
        "summary: pinned {pinned_min} to {pinned_max} KiB, released \
         {released_min} to {released_max} KiB"
    );
}
