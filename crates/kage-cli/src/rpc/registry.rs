//! The engine option registry over rpc: `_kage/options/list` reads
//! every option with its value in effect, and `_kage/options/set`
//! validates one and saves it for the user, or takes what the user set
//! back.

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
use kage_core::config::{Config, files};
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
                toml: def.path.to_owned(),
                doc: def.doc.to_owned(),
                kind: kind.to_owned(),
                min,
                max,
                values,
                default: option_to_json(&def.default_value()),
                value: store
                    .get(def.name)
                    .map_or(serde_json::Value::Null, option_to_json),
                configured: store.source(def.name) == Some(OptionSource::File),
                live: def.live,
            }
        })
        .collect();
    OptionsResponse { options }
}

/// Validates `req` and saves it for the user whose config is at `path`. A
/// null value takes the option out of the user's settings, so its default
/// is in effect again.
pub(super) fn set(path: &std::path::Path, req: &OptionSetRequest) -> Result<(), RpcError> {
    let invalid = |message: String| RpcError::new(-32602, message);
    let def = lookup(&req.name).map_err(|e| invalid(e.to_string()))?;
    if req.value.is_null() {
        let keys: Vec<&str> = def.path.split('.').collect();
        return files::edit(path, |settings| settings.set(&keys, None))
            .map_err(|e| RpcError::internal(e.to_string()));
    }
    let value = option_from_json(&req.value)
        .ok_or_else(|| invalid(format!("{} takes {}", def.name, def.expected())))?;
    let value = def.validate(value).map_err(|e| invalid(e.to_string()))?;
    save_options(path, &[(def, value)]).map_err(|e| RpcError::internal(e.to_string()))
}

#[cfg(test)]
mod tests {
    use super::{entries, set};
    use kage_acp::acp::OptionSetRequest;
    use kage_core::config::Config;

    #[test]
    fn a_set_option_is_saved_and_listed_as_configured() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("kage.config.stav");
        std::fs::write(&path, "agents.max_depth = 1\n").unwrap();
        let req = OptionSetRequest {
            name: "agent_max_depth".into(),
            value: serde_json::json!(2),
        };
        set(&path, &req).unwrap();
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
    fn a_null_value_takes_an_option_back_to_its_default() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("kage.config.stav");
        std::fs::write(&path, "agents.max_depth = 2\n").unwrap();
        let set_to = |value: serde_json::Value| {
            let req = OptionSetRequest {
                name: "agent_max_depth".into(),
                value,
            };
            set(&path, &req).unwrap();
            let listed = entries(&Config::load(&path).unwrap()).options;
            let depth = listed.into_iter().find(|o| o.name == "agent_max_depth");
            let depth = depth.unwrap();
            (depth.value == depth.default, depth.configured)
        };
        assert_eq!(set_to(serde_json::json!(3)), (false, true));
        assert_eq!(set_to(serde_json::Value::Null), (true, false));
    }

    #[test]
    fn a_value_out_of_bounds_is_refused_and_writes_nothing() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("kage.config.stav");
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
}
