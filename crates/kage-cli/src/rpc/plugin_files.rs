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
