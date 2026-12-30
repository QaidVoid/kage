//! A projection paints through the engine exactly once per distinct
//! frame: the first paint evaluates the handler, every repaint of the
//! same payload and width serves the retained body with the evaluation
//! count flat, and only a width change on an exact-width projection
//! buys exactly one more evaluation.

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use kage_plugin::projections::{
    ProjectionFrame, ProjectionGrants, ProjectionRegistry, StavProjection, snapshot_renderers,
};
use kage_plugin::typed_input::extension::{ConsentV1, Prepared, inspect};
use serde_json::json;

/// The module of the projection package: the payload struct, the
/// decode, and the `Data` wrapper `toJson` serializes.
const MODULE: &str = r#"struct Card { kind: Str, text: Str, folded: Bool, width: Int = 0 }

fn project(payload: Str) -> Str =
let decoded: Result<Card, Str> = parseJson(payload),
card: Card = match decoded { ok(value) => value, err(..) => fail("the payload is not a card") },
projected: Data = { version = 1, variants = [
  { min_width = 0, folded = card.folded, body = { kind = "key_value", entries = [{ key = "w", value = "w" ++ toStr(card.width) }] } }
] }
in toJson(projected)
"#;

/// The four files of a package whose only handler is a projection,
/// written into `root`.
fn write_package(root: &Path, descriptor: &str, entry: &str, module: &str) {
    fs::create_dir_all(root.join("modules")).unwrap();
    fs::write(
        root.join("kage.plugin.stav"),
        format!("descriptor_version = 1\napi = 1\ncapabilities = [context]\n{descriptor}\n"),
    )
    .unwrap();
    fs::write(root.join("init.stav"), entry).unwrap();
    fs::write(root.join("modules/review.stav"), module).unwrap();
    fs::write(
        root.join("stav.pkg.stav"),
        "name = \"paint\"\nversion = \"0.1.0\"\n",
    )
    .unwrap();
}

/// Check one written package exactly as the host loads it.
fn checked(root: &Path, owner: &str) -> Arc<Prepared> {
    let (_, revision) = inspect(root, owner).unwrap();
    let grants: Vec<_> = inspect(root, owner)
        .unwrap()
        .0
        .requests
        .iter()
        .cloned()
        .collect();
    let consent = ConsentV1 {
        root,
        owner,
        revision,
        grants: &grants,
    };
    Arc::new(Prepared::new(&consent, &[]).unwrap())
}

/// The granted live projection of `package`, merged as layer one.
fn projected(package: &Arc<Prepared>) -> Arc<StavProjection> {
    let mut registry = ProjectionRegistry::default();
    registry
        .merge_layer(&package.registration().projections, 1)
        .unwrap();
    let owner = package.registration().owner.as_str();
    let grants = ProjectionGrants::all(&[owner]);
    let mut projections =
        snapshot_renderers(&registry, std::slice::from_ref(package), &grants).unwrap();
    assert_eq!(projections.len(), 1, "one merged kind makes one renderer");
    projections.remove(0)
}

/// The retained frame of a paint, unwrapped from the pending option.
fn painted(projection: &StavProjection, payload: &serde_json::Value) -> ProjectionFrame {
    projection.render(payload).expect("the paint settled")
}

/// The `key_value` entries of a body frame, as `key=value` rows.
fn entries(frame: &ProjectionFrame) -> Vec<String> {
    let ProjectionFrame::Body(variants) = frame else {
        panic!("expected a body frame, got {frame:?}");
    };
    let kage_core::display::Body::KeyValue { entries } = &variants[0].body else {
        panic!("expected a key_value body, got {:?}", variants[0].body);
    };
    entries
        .iter()
        .map(|entry| format!("{}={}", entry.key, entry.value))
        .collect()
}

#[test]
fn a_projection_paints_once_and_every_repaint_is_flat() {
    let tmp = tempfile::tempdir().unwrap();
    let root: PathBuf = tmp.path().join("paint");
    write_package(
        &root,
        "projections = {\n  card = { exact_width = true },\n}",
        "import \"./modules/review.stav\" as review\nprojection card { run = review.project }\n",
        MODULE,
    );
    let package = checked(&root, "paint");
    let projection = projected(&package);
    let payload = json!({ "kind": "card", "text": "hello", "folded": false });

    let wide = |payload: &serde_json::Value, width: u16| {
        let mut payload = payload.clone();
        payload
            .as_object_mut()
            .unwrap()
            .insert("width".into(), json!(width));
        payload
    };

    let frame = painted(&projection, &wide(&payload, 80));
    assert_eq!(
        entries(&frame),
        vec!["w=w80".to_owned()],
        "the wide paint serves the width it painted at"
    );
    let first = projection.evaluation_count();
    assert_eq!(first, 1, "the first paint evaluates once");

    for paint in 2..=6 {
        let frame = painted(&projection, &wide(&payload, 80));
        assert_eq!(
            entries(&frame),
            vec!["w=w80".to_owned()],
            "repaint {paint} serves the retained body"
        );
        assert_eq!(
            projection.evaluation_count(),
            first,
            "repaint {paint} must not evaluate again"
        );
    }

    let frame = painted(&projection, &wide(&payload, 79));
    assert_eq!(
        entries(&frame),
        vec!["w=w79".to_owned()],
        "the narrow width repaints at the width it painted at"
    );
    assert_eq!(
        projection.evaluation_count(),
        first + 1,
        "a width change buys exactly one more evaluation"
    );

    for paint in 2..=4 {
        let frame = painted(&projection, &wide(&payload, 79));
        assert_eq!(entries(&frame), vec!["w=w79".to_owned()]);
        assert_eq!(
            projection.evaluation_count(),
            first + 1,
            "narrow repaint {paint} must not evaluate again"
        );
    }
}
