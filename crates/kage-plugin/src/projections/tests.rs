use std::fs;
use std::path::Path;
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant};

use serde_json::{Value, json};

use super::{
    FrameCache, ProjectionDeclarations, ProjectionFrame, ProjectionRegistry, ProjectionVariant,
    StavProjection, decode_frame, pick_variant,
};
use crate::typed_input::api::{Capability, example};

use crate::typed_input::extension::{ConsentV1, Prepared, inspect};

const CONTEXT: &str = "context";
const ENTRY: &str =
    "import \"./modules/review.stav\" as review\nprojection card { run = review.project }\n";

/// The module of a projection package: the payload struct, the decode,
/// and `tail` binding the `Data` wrapper list `toJson` serializes.
/// `parseJson` fixes its type from the `Result` annotation and the
/// width defaults so payloads may omit it.
fn module(tail: &str) -> String {
    format!(
        "struct Card {{ kind: Str, text: Str, width: Int = 0 }}\n\
         fn project(payload: Str) -> Str =\n\
         let decoded: Result<Card, Str> = parseJson(payload),\n\
         card: Card = match decoded {{ ok(value) => value, err(..) => fail(\"the payload is not a card\") }},\n\
         {tail}\n\
         in toJson(projected)\n"
    )
}

/// One `key_value` body over the decoded text, in handler terms.
fn seen_body() -> &'static str {
    "{ kind = \"key_value\", entries = [{ key = \"seen\", value = card.text }] }"
}

/// The `key_value` body of a projection that answers the exact width.
fn width_body() -> &'static str {
    "{ kind = \"key_value\", entries = [{ key = \"w\", value = \"w\" ++ toStr(card.width) }] }"
}

/// The three variants the first case projects, over `body`.
fn three_variants(body: &str) -> String {
    format!(
        "projected: Data = {{ version = 1, variants = [\n\
         {{ min_width = 80, folded = false, body = {body} }},\n\
         {{ min_width = 0, folded = false, body = {body} }},\n\
         {{ min_width = 0, folded = true, body = {body} }}\n\
         ] }}"
    )
}

/// One single-variant wrapper over `body`.
fn one_variant(body: &str) -> String {
    format!(
        "projected: Data = {{ version = 1, variants = [{{ min_width = 0, folded = false, body = {body} }}] }}"
    )
}

/// The four files of a package whose only handler is a projection.
fn files(
    owner: &str,
    caps: &str,
    descriptor_projections: &str,
    entry: &str,
    module: &str,
) -> [(&'static str, String); 4] {
    let mut files = example(false);
    files[0].1 = format!(
        "descriptor_version = 1\napi = 1\ncapabilities = [{caps}]\nprojections = {descriptor_projections}\n"
    );
    files[1].1 = entry.to_owned();
    files[2].1 = module.to_owned();
    files[3].1 = format!("name = \"{owner}\"\nversion = \"0.1.0\"\n");
    files
}

fn write(root: &Path, files: &[(&'static str, String)]) {
    fs::create_dir_all(root.join("modules")).unwrap();
    for (path, body) in files {
        fs::write(root.join(path), body).unwrap();
    }
}

/// The consent for one written package: the descriptor's own requests
/// as grants, and the captured revision.
fn consent<'a>(root: &'a Path, owner: &'a str, grants: &'a [Capability]) -> ConsentV1<'a> {
    let (_, revision) = inspect(root, owner).unwrap();
    ConsentV1 {
        root,
        owner,
        revision,
        grants,
    }
}

/// The requests of the descriptor under `root`, read without a grant.
fn requests(root: &Path, owner: &str) -> Vec<Capability> {
    inspect(root, owner)
        .unwrap()
        .0
        .requests
        .iter()
        .cloned()
        .collect()
}

/// Check one projection package exactly as the host loads it, with the
/// full check error named on failure.
fn checked(owner: &str, package_files: &[(&'static str, String)]) -> Arc<Prepared> {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().join(owner);
    write(&root, package_files);
    let grants = requests(&root, owner);
    let package_consent = consent(&root, owner, &grants);
    match Prepared::new(&package_consent, &[]) {
        Ok(prepared) => Arc::new(prepared),
        Err(error) => panic!("package {owner} failed to check: {error}"),
    }
}

/// The refusal or error of checking `package_files`, named.
fn check_error(owner: &str, package_files: &[(&'static str, String)]) -> Result<(), String> {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().join(owner);
    write(&root, package_files);
    let grants = requests(&root, owner);
    let package_consent = consent(&root, owner, &grants);
    crate::typed_input::extension::check(&package_consent, &[])
        .map(|_| ())
        .map_err(|error| error.to_string())
}

/// A granted package projecting the kind `card` with the handler tail
/// `tail`, optionally keyed to the exact terminal width.
fn projection(owner: &str, tail: &str, exact_width: bool) -> Arc<Prepared> {
    let exact = if exact_width {
        " { exact_width = true }"
    } else {
        " {}"
    };
    let package_files = files(
        owner,
        CONTEXT,
        &format!("{{ card = {exact} }}"),
        ENTRY,
        &module(tail),
    );
    checked(owner, &package_files)
}

fn unwrap_variant(frame: &ProjectionFrame) -> &[ProjectionVariant] {
    match frame {
        ProjectionFrame::Body(variants) => variants,
        other => panic!("expected a body frame, got {other:?}"),
    }
}

/// The projected flat text of the first variant, for equality checks.
fn body_text(frame: &ProjectionFrame) -> String {
    let variants = unwrap_variant(frame);
    let kage_core::display::Body::KeyValue { entries } = &variants[0].body else {
        panic!("expected a key_value body, got {:?}", variants[0].body);
    };
    entries
        .iter()
        .map(|entry| format!("{}={}", entry.key, entry.value))
        .collect::<Vec<_>>()
        .join(",")
}

/// The payload the host builds for one `card` block of `text`.
fn payload(text: &str) -> serde_json::Value {
    json!({ "kind": "card", "text": text })
}

/// The granted live projection of `package` merged as layer one.
fn rendered(package: &Arc<Prepared>) -> Arc<StavProjection> {
    let mut registry = ProjectionRegistry::default();
    registry
        .merge_layer(&package.registration().projections, 1)
        .unwrap();
    let grants = super::ProjectionGrants::all(&[package.registration().owner.as_str()]);
    let mut projections =
        super::snapshot_renderers(&registry, std::slice::from_ref(package), &grants).unwrap();
    assert_eq!(projections.len(), 1, "one merged kind makes one renderer");
    projections.remove(0)
}

/// What `projection` makes of `payload`, however long the busy machine
/// takes over the first evaluation.
fn settled(projection: &StavProjection, payload: &Value) -> ProjectionFrame {
    let start = Instant::now();
    loop {
        if let Some(frame) = projection.render(payload) {
            return frame;
        }
        assert!(start.elapsed() < Duration::from_secs(10), "never rendered");
        thread::sleep(Duration::from_millis(5));
    }
}

#[test]
fn a_payload_projects_into_variants_the_client_picks_from() {
    let package = projection("card-proj", &three_variants(seen_body()), false);
    let projection = rendered(&package);
    let frame = settled(&projection, &payload("hello"));
    assert_eq!(body_text(&frame), "seen=hello");
    assert_eq!(projection.evaluation_count(), 1);
    let variants = unwrap_variant(&frame);
    assert_eq!(
        pick_variant(variants, 79, false).map(|variant| variant.min_width),
        Some(0)
    );
    assert_eq!(
        pick_variant(variants, 80, false).map(|variant| variant.min_width),
        Some(80)
    );
    assert_eq!(
        pick_variant(variants, 160, true).map(|variant| variant.min_width),
        Some(0)
    );
    assert_eq!(
        pick_variant(variants, 0, false).map(|variant| variant.min_width),
        Some(0)
    );
}

#[test]
fn a_revoked_projection_reaches_neither_package_nor_cache() {
    let package = projection("revoked-proj", &one_variant(seen_body()), false);
    let mut registry = ProjectionRegistry::default();
    registry
        .merge_layer(&package.registration().projections, 1)
        .unwrap();
    let grants = super::ProjectionGrants::all(&[package.registration().owner.as_str()]);
    let projection = super::snapshot_renderers(&registry, &[package], &grants).unwrap()[0].clone();
    assert!(projection.permitted());
    assert!(projection.render(&payload("one")).is_some());
    let owner = projection.owner().to_owned();
    grants.set_granted(&owner, false);
    assert!(!projection.permitted());
    assert_eq!(
        projection.render(&payload("one")),
        None,
        "a revoked projection must not serve its cache"
    );
    assert_eq!(
        projection.render(&payload("two")),
        None,
        "a revoked projection must not reach the package"
    );
    assert_eq!(
        projection.evaluation_count(),
        1,
        "revocation never evaluates"
    );
}

#[test]
fn a_projection_without_the_context_grant_is_refused_at_declaration() {
    let package_files = files(
        "no-context-proj",
        "draft_insert",
        "{ card = {} }",
        ENTRY,
        &module(&one_variant(seen_body())),
    );
    let error = check_error("no-context-proj", &package_files)
        .err()
        .unwrap();
    assert!(
        error.contains("declaration-projection-capability") && error.contains("context"),
        "{error}"
    );
}

#[test]
fn a_descriptor_projection_without_an_entry_handler_is_refused() {
    let package_files = files(
        "no-entry-proj",
        CONTEXT,
        "{ card = {} }",
        "",
        &module(&one_variant(seen_body())),
    );
    let error = check_error("no-entry-proj", &package_files).err().unwrap();
    assert!(error.contains("declaration-projection"), "{error}");
}

#[test]
fn an_entry_projection_without_a_descriptor_declaration_is_refused() {
    let package_files = files(
        "no-descriptor-proj",
        CONTEXT,
        "{}",
        ENTRY,
        &module(&one_variant(seen_body())),
    );
    let error = check_error("no-descriptor-proj", &package_files)
        .err()
        .unwrap();
    assert!(
        error.contains("declaration-projection") && error.contains("the descriptor does not"),
        "{error}"
    );
}

#[test]
fn an_empty_kind_is_rejected() {
    let package_files = files(
        "empty-kind-proj",
        CONTEXT,
        r#"{ "" = {} }"#,
        ENTRY,
        &module(&one_variant(seen_body())),
    );
    let error = check_error("empty-kind-proj", &package_files)
        .err()
        .unwrap();
    assert!(error.contains("empty kind"), "{error}");
    let mut registry = ProjectionRegistry::default();
    let error = registry
        .merge_layer(
            &ProjectionDeclarations {
                owner: "p".to_owned(),
                kinds: vec![super::ProjectionDecl {
                    kind: String::new(),
                    handler: Some("m.f".to_owned()),
                    exact_width: false,
                    remove: false,
                }],
            },
            1,
        )
        .err()
        .unwrap();
    assert!(error.to_string().contains("empty kind"), "{error}");
}

#[test]
fn a_second_declaration_of_one_kind_refuses_and_a_bad_kind_name_refuses() {
    let mut twice = ProjectionRegistry::default();
    let duplicated = ProjectionDeclarations {
        owner: "double-proj".to_owned(),
        kinds: vec![
            super::ProjectionDecl {
                kind: "card".to_owned(),
                handler: Some("review.project".to_owned()),
                exact_width: false,
                remove: false,
            },
            super::ProjectionDecl {
                kind: "card".to_owned(),
                handler: Some("review.project".to_owned()),
                exact_width: false,
                remove: false,
            },
        ],
    };
    let error = twice
        .merge_layer(&duplicated, 1)
        .expect_err("a duplicated kind refuses");
    assert!(error.to_string().contains("twice in one layer"), "{error}");
    let bad_kind = files(
        "bad-kind-proj",
        CONTEXT,
        "{ \"card sort\" = {} }",
        "import \"./modules/review.stav\" as review\nprojection \"card sort\" { run = review.project }\n",
        &module(&one_variant(seen_body())),
    );
    let error = check_error("bad-kind-proj", &bad_kind).err().unwrap();
    assert!(error.contains("reserved-projection"), "{error}");
}

#[test]
fn replace_removal_and_sweep_swap_the_declared_projection() {
    let mut registry = ProjectionRegistry::default();
    let declared = |exact_width: bool| ProjectionDeclarations {
        owner: "swap-proj".to_owned(),
        kinds: vec![super::ProjectionDecl {
            kind: "card".to_owned(),
            handler: Some("review.project".to_owned()),
            exact_width,
            remove: false,
        }],
    };
    registry.merge_layer(&declared(false), 1).unwrap();
    assert_eq!(registry.count(), 1);
    assert!(!registry.entry("card").unwrap().exact_width);
    registry.merge_layer(&declared(true), 2).unwrap();
    assert!(
        registry.entry("card").unwrap().exact_width,
        "a later layer replaces the kind"
    );
    let removal = ProjectionDeclarations {
        owner: "swap-proj".to_owned(),
        kinds: vec![super::ProjectionDecl::removal("card")],
    };
    registry.merge_layer(&removal, 3).unwrap();
    assert!(
        registry.entry("card").is_none(),
        "a removal restores the built-in body"
    );
    registry.merge_layer(&declared(false), 4).unwrap();
    let swept = ProjectionDeclarations {
        owner: "swap-proj".to_owned(),
        kinds: Vec::new(),
    };
    registry.merge_layer(&swept, 5).unwrap();
    assert!(
        registry.entry("card").is_none(),
        "a swept kind restores the built-in body"
    );
    let missing = ProjectionDeclarations {
        owner: "swap-proj".to_owned(),
        kinds: vec![super::ProjectionDecl::removal("card")],
    };
    let error = registry.merge_layer(&missing, 6).err().unwrap();
    assert!(
        error.to_string().contains("names no declared projection"),
        "{error}"
    );
    // Another owner's layer never sweeps this owner's kinds.
    registry.merge_layer(&declared(false), 7).unwrap();
    registry
        .merge_layer(
            &ProjectionDeclarations {
                owner: "other-proj".to_owned(),
                kinds: Vec::new(),
            },
            8,
        )
        .unwrap();
    assert!(
        registry.entry("card").is_some(),
        "another owner's reload keeps the kind"
    );
}

#[test]
fn distinct_payloads_render_distinct_frames_and_a_repeat_skips_the_rerun() {
    let package = projection("cache-proj", &one_variant(seen_body()), false);
    let projection = rendered(&package);
    let first = settled(&projection, &payload("a"));
    assert_eq!(body_text(&first), "seen=a");
    let again = settled(&projection, &payload("a"));
    assert_eq!(body_text(&again), "seen=a");
    assert_eq!(
        projection.evaluation_count(),
        1,
        "a repeat must hit the retained cache"
    );
    let other = settled(&projection, &payload("b"));
    assert_eq!(body_text(&other), "seen=b");
    assert_eq!(projection.evaluation_count(), 2);
}

#[test]
fn a_missing_width_still_renders_and_never_panics() {
    let package = projection("width-proj", &one_variant(width_body()), false);
    let projection = rendered(&package);
    assert_eq!(
        body_text(&settled(&projection, &payload("no width here"))),
        "w=w0"
    );
    assert_eq!(projection.evaluation_count(), 1, "the render is retained");
    assert_eq!(
        body_text(&settled(&projection, &payload("no width here"))),
        "w=w0"
    );
    assert_eq!(projection.evaluation_count(), 1);
}

#[test]
fn a_wrong_version_or_undecodable_output_fails_not_blanks() {
    for (name, output) in [
        (
            "wrong version",
            "projected: Data = { version = 2, variants = [] }",
        ),
        ("not json", "projected: Data = \"no\""),
        ("a bare list", "projected: Data = [1]"),
        (
            "an unknown kind",
            "projected: Data = { version = 1, variants = [{ min_width = 0, folded = false, body = { kind = \"hologram\" } }] }",
        ),
        (
            "a body that does not fit",
            "projected: Data = { version = 1, variants = [{ min_width = 0, folded = false, body = { kind = \"tree\", rows = [{ depth = 1, text = \"root\" }] } }] }",
        ),
        (
            "a negative width",
            "projected: Data = { version = 1, variants = [{ min_width = -1, folded = false, body = { kind = \"text\" } }] }",
        ),
        ("no variants list", "projected: Data = { version = 1 }"),
    ] {
        let package = projection("broken-proj", output, false);
        let projection = rendered(&package);
        assert_eq!(
            settled(&projection, &payload("x")),
            ProjectionFrame::Failed,
            "{name}"
        );
    }
}

#[test]
fn a_removing_projection_declines_and_the_decline_is_retained() {
    let package = projection(
        "remove-proj",
        "projected: Data = { version = 1, variants = [], remove = true }",
        false,
    );
    let projection = rendered(&package);
    assert_eq!(
        settled(&projection, &payload("x")),
        ProjectionFrame::Removed
    );
    assert_eq!(
        projection.evaluation_count(),
        1,
        "the decline is evaluated once"
    );
    assert_eq!(
        settled(&projection, &payload("x")),
        ProjectionFrame::Removed
    );
    assert_eq!(projection.evaluation_count(), 1);
}

#[test]
fn an_exact_width_resize_recomputes_once() {
    let package = projection("exact-proj", &one_variant(width_body()), true);
    let projection = rendered(&package);
    let narrow = json!({ "kind": "card", "text": "t", "width": 79 });
    let wide = json!({ "kind": "card", "text": "t", "width": 80 });
    assert_eq!(body_text(&settled(&projection, &narrow)), "w=w79");
    assert_eq!(projection.evaluation_count(), 1);
    assert_eq!(body_text(&settled(&projection, &narrow)), "w=w79");
    assert_eq!(
        projection.evaluation_count(),
        1,
        "the same width stays retained"
    );
    assert_eq!(body_text(&settled(&projection, &wide)), "w=w80");
    assert_eq!(
        projection.evaluation_count(),
        2,
        "the resize recomputed exactly once"
    );
    assert_eq!(body_text(&settled(&projection, &wide)), "w=w80");
    assert_eq!(projection.evaluation_count(), 2);
}

#[test]
fn a_busy_worker_answers_nothing_and_repays_the_miss() {
    let package = projection("busy-proj", &one_variant(seen_body()), false);
    let projection = rendered(&package);
    let worker = std::sync::Arc::clone(&projection.worker);
    let (tx, rx) = std::sync::mpsc::channel();
    worker
        .queue(move || {
            thread::sleep(Duration::from_millis(120));
            let _ = tx.send(());
        })
        .unwrap();
    assert_eq!(
        projection.render(&payload("late")),
        None,
        "a busy worker answers nothing"
    );
    rx.recv_timeout(Duration::from_secs(2)).unwrap();
    let frame = settled(&projection, &payload("late"));
    assert_eq!(body_text(&frame), "seen=late");
    assert_eq!(projection.evaluation_count(), 1);
}

#[test]
fn the_cache_keeps_two_generations_and_then_drops_the_oldest() {
    let mut cache = FrameCache::default();
    for index in 0..super::GENERATION {
        cache.insert(format!("k{index}"), ProjectionFrame::Removed);
    }
    cache.insert("overflow".to_owned(), ProjectionFrame::Failed);
    assert_eq!(
        cache.get("k0"),
        Some(ProjectionFrame::Removed),
        "the previous generation still answers"
    );
    assert_eq!(cache.get("overflow"), Some(ProjectionFrame::Failed));
    for round in 0..2 {
        for index in 0..super::GENERATION {
            cache.insert(format!("r{round}-{index}"), ProjectionFrame::Removed);
        }
    }
    assert_eq!(
        cache.get("k0"),
        None,
        "two churned generations drop the oldest"
    );
}

#[test]
fn decode_reads_only_version_one_wrappers() {
    let variant = |min_width: i64, folded: bool| {
        json!({
            "min_width": min_width,
            "folded": folded,
            "body": { "kind": "text" },
        })
    };
    let good = json!({
        "version": 1,
        "variants": [variant(0, false), variant(80, true)],
    });
    let ProjectionFrame::Body(variants) = decode_frame(&good.to_string()) else {
        panic!("a good wrapper decodes");
    };
    assert_eq!(variants.len(), 2);
    assert_eq!(variants[1].min_width, 80);
    assert!(variants[1].folded);
    for broken in [
        r#"{"version":2,"variants":[]}"#,
        r#"{"variants":[]}"#,
        r#"{"version":1}"#,
        r#"{"version":1,"variants":{}}"#,
        r#"{"version":2,"remove":true}"#,
        r#"{"version":1,"variants":[]}"#,
        r#"{"version":1,"variants":[{"min_width":0,"folded":false,"body":{"kind":"hologram"}}]}"#,
        r#"{"version":1,"variants":[{"min_width":"0","folded":false,"body":{"kind":"text"}}]}"#,
        r#"{"version":1,"variants":[{"min_width":0,"body":{"kind":"text"}}]}"#,
        "no",
        "[]",
    ] {
        assert_eq!(decode_frame(broken), ProjectionFrame::Failed, "{broken}");
    }
    assert_eq!(
        decode_frame(r#"{"version":1,"remove":true}"#),
        ProjectionFrame::Removed
    );
}

#[test]
fn a_projection_payload_over_the_call_limit_fails_visibly() {
    let package = projection("cap-proj", &one_variant(seen_body()), false);
    let rendered = rendered(&package);
    let over = payload(&"x".repeat(super::PAYLOAD_BYTES));
    assert_eq!(
        rendered.render(&over),
        Some(ProjectionFrame::Failed),
        "a payload over the limit fails to the marker, never renders"
    );
    let under = payload("within the cap");
    assert_eq!(
        body_text(&settled(&rendered, &under)),
        "seen=within the cap"
    );
}

#[test]
fn pick_prefers_the_largest_fitting_variant_of_the_fold_state() {
    let variant = |min_width, folded| ProjectionVariant {
        min_width,
        folded,
        body: kage_core::display::Body::Text { language: None },
    };
    let variants = vec![variant(0, false), variant(80, false), variant(0, true)];
    assert_eq!(pick_variant(&variants, 79, false).unwrap().min_width, 0);
    assert_eq!(pick_variant(&variants, 80, false).unwrap().min_width, 80);
    assert_eq!(pick_variant(&variants, 160, true).unwrap().min_width, 0);
    // A fold state without its own variant borrows the other fold's
    // widest fit, so a block never paints nothing.
    let unfolded = vec![variant(40, false)];
    assert_eq!(pick_variant(&unfolded, 80, true).unwrap().min_width, 40);
    assert_eq!(pick_variant(&[], 80, false), None);
}
