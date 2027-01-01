//! `_kage/plugins/remove`: removes a package from the plugins directory.
//! The change shows in the next session.

use std::path::Path;

use kage_acp::acp::PluginRemoveRequest;
use kage_jsonrpc::RpcError;
use kage_plugin::package;

fn invalid(message: impl Into<String>) -> RpcError {
    RpcError::new(-32602, message.into())
}

/// Removes plugin `req.name` from `dir` as `kage plugin remove` does, with
/// its grants in the settings at `config`.
pub(super) fn remove(dir: &Path, config: &Path, req: &PluginRemoveRequest) -> Result<(), RpcError> {
    package::check_name(&req.name).map_err(invalid)?;
    match crate::plugin_cmd::remove(dir, config, &req.name) {
        Ok(true) => Ok(()),
        Ok(false) => Err(invalid(format!(
            "no plugin named {} is installed",
            req.name
        ))),
        Err(e) => Err(RpcError::internal(e)),
    }
}

#[cfg(test)]
mod tests {
    use kage_core::config::PluginsConfig;

    #[test]
    fn an_enabled_plugin_that_cannot_load_says_why() {
        let dir = tempfile::tempdir().unwrap();
        for (name, entry) in [
            ("asks", "# nothing yet\n"),
            ("broken", "def ("),
            ("off", "def ("),
        ] {
            let package = dir.path().join(name);
            std::fs::create_dir(&package).unwrap();
            let hosts = if name == "asks" {
                "hosts = [\"example.com\"]\n"
            } else {
                ""
            };
            for (file, text) in [
                (
                    "stav.pkg.stav",
                    format!("name = \"{name}\"\nversion = \"1.0.0\"\n"),
                ),
                (
                    "kage.plugin.stav",
                    format!("descriptor_version = 1\napi = 1\ncapabilities = []\n{hosts}"),
                ),
                ("init.stav", entry.to_owned()),
            ] {
                std::fs::write(package.join(file), text).unwrap();
            }
        }
        let mut plugins = PluginsConfig {
            disabled: vec!["off".to_owned()],
            ..PluginsConfig::default()
        };

        let found = crate::rpc::installed_plugins(dir.path(), &plugins);
        let [asks, broken, off] = &found[..] else {
            panic!("three plugins: {found:?}");
        };
        assert_eq!(asks.requests, ["net:example.com"]);
        assert!(asks.problem.is_some(), "it has no grant");
        assert!(broken.problem.is_some(), "its entry does not parse");
        assert_eq!(off.problem, None, "a disabled plugin is not loaded");

        plugins
            .capabilities
            .insert("asks".to_owned(), asks.requests.clone());
        let found = crate::rpc::installed_plugins(dir.path(), &plugins);
        assert_eq!(found[0].problem, None);
    }
}
