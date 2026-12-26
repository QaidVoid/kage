//! Hook rehearsal proofs: the view rows of the merged hook registry
//! and the fixture-level request-change indicator over a two-package
//! transform turn.

use std::fmt::Write as _;
use std::fs;

use kage_plugin::hooks::{Fuel, HookMode, HookRegistry, RequestChangeIndicator};
use kage_plugin::typed_input::api::example;
use kage_plugin::typed_input::extension::{ConsentV1, Prepared, inspect};
use stav::CancelToken;

use super::hook_rows;

type Files = [(&'static str, String); 4];

/// The example package extended with the `hook_events` capability, one
/// declared transform hook on `before_provider_request` and the entry
/// block whose handler `grow_body` writes.
fn files(grow_body: &str) -> Files {
    let mut files = example(false);
    files[0].1 = files[0].1.replace(
        "capabilities = [draft_insert, session_status]",
        "capabilities = [draft_insert, session_status, hook_events, context]",
    );
    files[0].1 = files[0].1.replace(
        "api = 1",
        "api = 1\nhooks = { grow = { event = \"before_provider_request\" } }\n",
    );
    files[1]
        .1
        .push_str("transform grow { run = review.grow }\n");
    writeln!(files[2].1, "fn grow(text: Str) -> Str = {grow_body}")
        .expect("append the grow handler");
    files
}

/// Check `files` as a package under `owner`, exactly as the host loads
/// one: the manifest owner and the directory must agree, and the
/// grants come from the descriptor's own requests.
fn package(owner: &str, grow_body: &str) -> Prepared {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join(owner);
    fs::create_dir_all(root.join("modules")).unwrap();
    let mut files = files(grow_body);
    files[3].1 = files[3].1.replace("local-review", owner);
    for (name, body) in files {
        fs::write(root.join(name), body).unwrap();
    }
    let (descriptor, revision) = inspect(&root, owner).unwrap();
    let grants = descriptor.requests.iter().copied().collect::<Vec<_>>();
    let consent = ConsentV1 {
        root: &root,
        owner,
        revision,
        grants: &grants,
    };
    Prepared::new(&consent, &[]).unwrap()
}

/// Merge every package's checked hook declarations, one layer per
/// package in the order given, exactly as the host assembles a reload.
fn merged(packages: &[Prepared]) -> HookRegistry {
    let mut registry = HookRegistry::default();
    for (index, package) in packages.iter().enumerate() {
        registry
            .merge_layer(&package.registration().hooks, index as u64 + 1)
            .unwrap();
    }
    registry
}

#[test]
fn hook_rows_list_every_merged_handler_in_load_order() {
    let packages = [
        package("alpha", "\"#{text}+a\""),
        package("beta", "\"#{text}+b\""),
    ];
    let registry = merged(&packages);
    let rows = hook_rows(&registry);
    assert_eq!(rows.len(), 2);
    assert_eq!(rows[0].id, "alpha.grow");
    assert_eq!(rows[0].owner, "alpha");
    assert_eq!(rows[0].layer, 1);
    assert_eq!(rows[0].event, "before_provider_request");
    assert_eq!(rows[0].mode, "transform");
    assert_eq!(rows[0].group, "");
    assert_eq!(rows[0].pattern, "*");
    assert!(!rows[0].once);
    assert_eq!(rows[0].priority, 0);
    assert_eq!(rows[1].id, "beta.grow");
    assert_eq!(rows[1].owner, "beta");
    assert_eq!(rows[1].layer, 2);
    assert!(rows[1].order > rows[0].order);
}

#[test]
fn a_two_package_transform_turn_names_every_change_and_an_unchanged_turn_names_none() {
    let packages = [
        package("alpha", "\"#{text}+a\""),
        package("beta", "\"#{text}+b\""),
    ];
    let mut registry = merged(&packages);
    let cancel = CancelToken::new();
    let dispatch = registry.begin("before_provider_request", None);
    let outcome = dispatch.run("req", None, 7, Fuel::budget(), |entry, payload, fuel| {
        let package = packages
            .iter()
            .find(|package| package.registration().owner == entry.provenance.owner)
            .expect("the declaring package");
        package.call_hook(
            &entry.handler,
            HookMode::Transform,
            payload,
            fuel.deadline,
            &cancel,
        )
    });
    assert!(outcome.failures.is_empty());
    assert_eq!(outcome.payload, "req+a+b");
    let changes: Vec<_> = outcome
        .changes
        .iter()
        .map(|change| {
            (
                change.owner.as_str(),
                change.before_bytes,
                change.after_bytes,
            )
        })
        .collect();
    assert_eq!(changes, [("alpha", 3, 5), ("beta", 5, 7)]);
    let indicator = RequestChangeIndicator::for_changes(7, &outcome.changes).unwrap();
    assert_eq!(indicator.turn, 7);
    assert_eq!(indicator.owners, ["alpha", "beta"]);
    assert_eq!(
        indicator.details,
        ["alpha.grow: 3 -> 5 bytes", "beta.grow: 5 -> 7 bytes"]
    );
    assert_eq!(
        indicator.summary(),
        "request changed by alpha, beta (2 changes)"
    );

    let idle = [package("alpha", "text"), package("beta", "text")];
    let mut registry = merged(&idle);
    let dispatch = registry.begin("before_provider_request", None);
    let outcome = dispatch.run("req", None, 8, Fuel::budget(), |entry, payload, fuel| {
        let package = idle
            .iter()
            .find(|package| package.registration().owner == entry.provenance.owner)
            .expect("the declaring package");
        package.call_hook(
            &entry.handler,
            HookMode::Transform,
            payload,
            fuel.deadline,
            &cancel,
        )
    });
    assert_eq!(outcome.payload, "req");
    assert!(outcome.changes.is_empty());
    assert_eq!(
        RequestChangeIndicator::for_changes(8, &outcome.changes),
        None,
        "an unchanged turn produces no indicator"
    );
}
