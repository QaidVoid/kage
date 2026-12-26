//! The plain-data view of the component catalog the composition check
//! reads, pinned against the frozen snapshot the parity harness
//! compares with.

use crate::engine::component_catalog::{Catalog, Service};
use crate::engine::composition::{CatalogFacts, ComponentFacts};

/// The service names as the check and the frozen snapshot spell them.
fn service_name(service: Service) -> &'static str {
    match service {
        Service::Approval => "approval",
        Service::Persistence => "persistence",
        Service::Credentials => "credentials",
        Service::RecoveryShell => "recovery_shell",
        Service::TodoList => "todo_list",
        Service::UserQuestions => "user_questions",
    }
}

/// The catalog subset the composition check reads, sorted by id so the
/// frozen snapshot diffs by name.
pub(crate) fn facts(catalog: &Catalog) -> CatalogFacts {
    let mut components: Vec<ComponentFacts> = catalog
        .components()
        .iter()
        .map(|component| ComponentFacts {
            id: component.id.to_string(),
            requires: component
                .requires
                .iter()
                .map(std::string::ToString::to_string)
                .collect(),
            owns: component
                .owns
                .iter()
                .map(|service| service_name(*service).to_owned())
                .collect(),
            protected: component.protected,
        })
        .collect();
    components.sort_by(|a, b| a.id.cmp(&b.id));
    CatalogFacts { components }
}

#[cfg(test)]
mod tests {
    use std::fs;

    use super::{Catalog, facts};

    #[test]
    fn the_frozen_snapshot_tracks_the_catalog() {
        let mut rendered: Vec<serde_json::Value> = facts(&Catalog::builtin())
            .components
            .iter()
            .map(|component| {
                serde_json::json!({
                    "id": component.id,
                    "requires": component.requires,
                    "owns": component.owns,
                    "protected": component.protected,
                })
            })
            .collect();
        rendered.sort_by(|a, b| a["id"].as_str().cmp(&b["id"].as_str()));
        let snapshot = serde_json::to_string_pretty(&serde_json::json!({
            "components": rendered,
        }))
        .expect("the snapshot renders")
            + "\n";
        let path = concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/tests/parity/fixtures/composition/catalog.json"
        );
        let committed = fs::read_to_string(path)
            .expect("the frozen catalog snapshot reads; regenerate it when the catalog changes");
        assert_eq!(
            committed, snapshot,
            "the frozen catalog snapshot drifted from the live catalog"
        );
    }
}
