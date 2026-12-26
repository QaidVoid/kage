use std::fs;

use serde_json::json;

use super::{Composition, Roots, entry, locations, resolve};

fn user_root(template: &str) -> tempfile::TempDir {
    let dir = tempfile::tempdir().unwrap();
    fs::write(dir.path().join(entry(false)), template).unwrap();
    dir
}

fn project_root(template: &str) -> tempfile::TempDir {
    let dir = tempfile::tempdir().unwrap();
    fs::create_dir_all(dir.path().join(".kage")).unwrap();
    fs::write(dir.path().join(entry(true)), template).unwrap();
    dir
}

fn user(template: &str) -> Composition {
    let dir = user_root(template);
    resolve(&Roots {
        user: Some(dir.path()),
        project: None,
    })
    .unwrap()
    .user
    .unwrap()
    .composition
}

#[test]
fn a_document_decodes_every_section() {
    let doc = user(
        r#"
component "tool:grep" { enable = false }
component "tool:find" { after = "tool:grep", settings = { depth = 3 } }
preset "reader" {
    component "tool:agent" { enable = false }
}
preset "deep" { base = "reader" }
mode "plan" { preset = "reader" }
packages = { web = { level = 3, tags = ["a"] } }
"#,
    );
    assert_eq!(doc.components.len(), 2);
    assert!(!doc.components["tool:grep"].enable);
    assert_eq!(doc.components["tool:find"].after, "tool:grep");
    assert_eq!(doc.components["tool:find"].settings, json!({ "depth": 3 }));
    assert!(!doc.presets["reader"].components["tool:agent"].enable);
    assert_eq!(doc.presets["deep"].base, "reader");
    assert_eq!(doc.modes["plan"].preset, "reader");
    assert_eq!(doc.packages["web"], json!({ "level": 3, "tags": ["a"] }));
}

#[test]
fn locations_name_the_declared_entries() {
    let text = r#"
component "tool:grep" { enable = false, settings = { depth = 3 } }
preset "reader" { base = "", component "tool:agent" { enable = false } }
mode "plan" { preset = "reader" }
packages = { web = { level = 3 } }
"#;
    let found = locations(text);
    let points_at = |path: &str, needle: &str| {
        found
            .get(path)
            .is_some_and(|start| text[*start..].starts_with(needle))
    };
    assert!(points_at("component:tool:grep", "\"tool:grep\""));
    assert!(points_at("component:tool:grep/enable", "false"));

    assert!(points_at("component:tool:grep/settings/depth", "depth"));
    assert!(points_at("preset:reader", "\"reader\""));
    assert!(
        points_at("preset:reader/component:tool:agent", "\"tool:agent\""),
        "{found:?}"
    );
    assert!(points_at("mode:plan", "\"plan\""));
    assert!(points_at("mode:plan/preset", "\"reader\""));
    assert!(points_at("package:web", "web"));
    assert!(points_at("package:web/level", "level"));
}

#[test]
fn a_missing_root_contributes_nothing() {
    let documents = resolve(&Roots::default()).unwrap();
    assert!(documents.user.is_none());
    assert!(documents.project.is_none());
}

#[test]
fn a_selected_root_without_a_document_contributes_nothing() {
    let empty = tempfile::tempdir().unwrap();
    let user = user_root("component \"tool:grep\" { enable = false }\n");
    let documents = resolve(&Roots {
        user: Some(user.path()),
        project: Some(empty.path()),
    })
    .unwrap();
    assert!(documents.user.is_some());
    assert!(documents.project.is_none());
}

#[test]
fn both_layers_decode_together() {
    let user = user_root("component \"tool:grep\" { enable = false }\n");
    let project = project_root("packages = { web = { level = 1 } }\n");
    let documents = resolve(&Roots {
        user: Some(user.path()),
        project: Some(project.path()),
    })
    .unwrap();
    assert!(!documents.user.unwrap().composition.components["tool:grep"].enable);
    assert_eq!(
        documents.project.unwrap().composition.packages["web"],
        json!({ "level": 1 })
    );
}

#[test]
fn the_project_layer_refuses_mode_bindings_with_a_location() {
    let dir = project_root("mode \"plan\" { preset = \"reader\" }\n");
    let error = resolve(&Roots {
        user: None,
        project: Some(dir.path()),
    })
    .unwrap_err();
    assert_eq!(error.code(), "check");
    assert!(
        !error.is_source_unavailable(),
        "a schema violation is not an availability failure"
    );
}

#[test]
fn duplicate_declarations_refuse_with_a_location() {
    let dir = user_root(
        "component \"tool:a\" { enable = false }\ncomponent \"tool:a\" { enable = false }\n",
    );
    let error = resolve(&Roots {
        user: Some(dir.path()),
        project: None,
    })
    .unwrap_err();
    assert_eq!(error.code(), "check");
    assert!(error.locations.iter().any(|&(_, _, offset)| offset > 0));
}

#[test]
fn a_bad_value_refuses_with_a_location() {
    let dir = user_root("component \"tool:x\" { enable = 1 }\n");
    let error = resolve(&Roots {
        user: Some(dir.path()),
        project: None,
    })
    .unwrap_err();
    assert_eq!(error.code(), "check");
    assert!(!error.locations.is_empty());
}
