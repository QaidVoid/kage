//! `_kage/plugins/remove`: removes a package from the plugins directory.
//! The change shows in the next session.

use std::path::Path;

use kage_acp::acp::PluginRemoveRequest;
use kage_jsonrpc::RpcError;
use kage_plugin::package;

fn invalid(message: impl Into<String>) -> RpcError {
    RpcError::new(-32602, message.into())
}

/// Removes plugin `req.name` from `dir` with its lock entry.
pub(super) fn remove(dir: &Path, req: &PluginRemoveRequest) -> Result<(), RpcError> {
    package::check_name(&req.name).map_err(invalid)?;
    match kage_kura::remove(dir, &req.name) {
        Ok(true) => Ok(()),
        Ok(false) => Err(invalid(format!(
            "no plugin named {} is installed",
            req.name
        ))),
        Err(e) => Err(RpcError::internal(e.to_string())),
    }
}
