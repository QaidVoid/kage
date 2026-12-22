//! The engine option registry over rpc: `_kage/options/list` reads
//! every option with its value in effect, and `_kage/options/set`
//! validates one and writes it into the user `config.toml`, keeping
//! the file's comments and layout.

#[cfg(target_os = "linux")]
#[cfg_attr(
    not(test),
    expect(
        dead_code,
        reason = "host services remain inactive until the coordinated switch"
    )
)]
mod services;

use kage_acp::acp::{OptionEntry, OptionSetRequest, OptionsResponse};
use kage_core::config::Config;
use kage_core::options::{
    OPTIONS, OptionKind, OptionSource, OptionStore, lookup, option_from_json, option_to_json,
    save_options,
};
use kage_jsonrpc::RpcError;

/// Every option with the value `config` puts in effect.
pub(super) fn entries(config: &Config) -> OptionsResponse {
    let (store, _) = OptionStore::from_config(config);
    let options = OPTIONS
        .iter()
        .map(|def| {
            let (kind, min, max, values) = match def.kind {
                OptionKind::Bool { .. } => ("bool", None, None, Vec::new()),
                OptionKind::Int { min, max, .. } => ("int", Some(min), Some(max), Vec::new()),
                OptionKind::Fraction { .. } => ("fraction", None, None, Vec::new()),
                OptionKind::Choice { values, .. } => (
                    "choice",
                    None,
                    None,
                    values.iter().map(|v| (*v).to_owned()).collect(),
                ),
                OptionKind::Str { .. } => ("str", None, None, Vec::new()),
                OptionKind::Key { .. } => ("key", None, None, Vec::new()),
            };
            OptionEntry {
                name: def.name.to_owned(),
                toml: def.toml.to_owned(),
                doc: def.doc.to_owned(),
                kind: kind.to_owned(),
                min,
                max,
                values,
                default: option_to_json(&def.default_value()),
                value: store
                    .get(def.name)
                    .map_or(serde_json::Value::Null, option_to_json),
                configured: store.source(def.name) == Some(OptionSource::Toml),
                live: def.live,
            }
        })
        .collect();
    OptionsResponse { options }
}

/// Validates `req` and writes it into the user config at `path`.
pub(super) fn set(path: &std::path::Path, req: &OptionSetRequest) -> Result<(), RpcError> {
    let invalid = |message: String| RpcError::new(-32602, message);
    let def = lookup(&req.name).map_err(|e| invalid(e.to_string()))?;
    let value = option_from_json(&req.value)
        .ok_or_else(|| invalid(format!("{} takes {}", def.name, def.expected())))?;
    let value = def.validate(value).map_err(|e| invalid(e.to_string()))?;
    save_options(path, &[(def, value)]).map_err(|e| RpcError::internal(e.to_string()))
}

/// Internal option mutation against the same inspection used for review.
/// The negotiated service projects the winning origin for the client.
#[cfg(target_os = "linux")]
fn set_managed(
    inspection: &kage_plugin::typed_input::settings::managed::writer::Inspection<'_>,
    req: &OptionSetRequest,
) -> Result<kage_core::config::composition::Origin, RpcError> {
    let edit = kage_core::options::OptionEdit::parse(&req.name, &req.value)
        .map_err(|_| RpcError::new(-32602, "invalid option name or value"))?;
    let origins = inspection
        .save_options(&[edit])
        .map_err(|e| RpcError::internal(e.to_string()))?;
    origins
        .into_iter()
        .next()
        .ok_or_else(|| RpcError::internal("missing option origin"))
}

#[cfg(test)]
mod tests {
    use super::{entries, set};
    use kage_acp::acp::OptionSetRequest;
    use kage_core::config::Config;

    #[test]
    fn a_set_writes_the_user_config_and_keeps_its_comments() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        std::fs::write(&path, "# mine\n[agents]\nmax_depth = 1 # keep\n").unwrap();
        let req = OptionSetRequest {
            name: "agent_max_depth".into(),
            value: serde_json::json!(2),
        };
        set(&path, &req).unwrap();
        let text = std::fs::read_to_string(&path).unwrap();
        assert!(
            text.contains("# mine") && text.contains("max_depth = 2 # keep"),
            "{text}"
        );

        let config = Config::load(&path).unwrap();
        let listed = entries(&config);
        let depth = listed
            .options
            .iter()
            .find(|o| o.name == "agent_max_depth")
            .unwrap();
        assert_eq!(depth.value, serde_json::json!(2));
        assert!(depth.configured);
        assert_eq!((depth.min, depth.max), (Some(0), Some(3)));
    }

    #[test]
    fn a_value_out_of_bounds_is_refused_and_writes_nothing() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        let req = OptionSetRequest {
            name: "agent_max_depth".into(),
            value: serde_json::json!(9),
        };
        let err = set(&path, &req).unwrap_err();
        assert_eq!(err.code, -32602);
        assert!(!path.exists());
        let unknown = OptionSetRequest {
            name: "nope".into(),
            value: serde_json::json!(true),
        };
        assert_eq!(set(&path, &unknown).unwrap_err().code, -32602);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn managed_set_reports_the_project_winner_and_rejects_stale_or_unknown_fields() {
        use kage_core::config::composition::{Environment, Origin};
        use kage_plugin::typed_input::CommandIds;
        use kage_plugin::typed_input::settings::{Roots, managed::writer::Writer};
        use std::os::unix::fs::PermissionsExt as _;
        let dir = tempfile::Builder::new()
            .permissions(std::fs::Permissions::from_mode(0o700))
            .tempdir()
            .unwrap();
        let root = dir.path();
        std::fs::create_dir(root.join(".kage")).unwrap();
        std::fs::write(root.join(".kage/kage.config.stav"), "ui = { mouse = true }").unwrap();
        let env = Environment::default();
        let writer = Writer {
            root,
            environment: &env,
            project: Some(root),
            commands: CommandIds::default(),
            builtin: &[],
            overridable: &[],
        };
        let inspection = writer.inspect().unwrap();
        let save = |name: &str, value| {
            super::set_managed(
                &inspection,
                &OptionSetRequest {
                    name: name.into(),
                    value,
                },
            )
        };
        for name in [
            "permissions.tools.shell.default",
            "host.share",
            "agent_max_depth",
        ] {
            assert_eq!(save(name, serde_json::json!(99)).unwrap_err().code, -32602);
        }
        assert!(!root.join("kage.managed.stav").exists());
        assert_eq!(
            save("mouse", serde_json::json!(false)).unwrap(),
            Origin::Project
        );
        assert!(save("mouse", serde_json::json!(true)).is_err());
        for (project, expected) in [(Some(root), true), (None, false)] {
            let read = Roots {
                user: None,
                managed: Some(root),
                project,
            }
            .resolve(&env, CommandIds::default(), &[], &[])
            .unwrap();
            let list = entries(&read.resolved.config);
            let mouse = list
                .options
                .iter()
                .find(|entry| entry.name == "mouse")
                .unwrap();
            assert_eq!(mouse.value, serde_json::json!(expected));
        }
        assert!(!root.join("config.toml").exists());
    }
}
