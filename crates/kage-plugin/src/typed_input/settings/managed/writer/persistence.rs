use kage_core::config::composition::Layers;
use kage_core::options::{OPTIONS, OptionEdit, OptionStore, option_to_json};
use kage_core::permissions::{PermissionAction, PermissionsConfig};
use kage_core::protocol::{EXIT_PLAN_TOOL, PermissionGrant};
use serde_json::Value;

use super::super::Change;
use super::{Edit, Environment, Error, Inspection, Origin, WriteError};

impl Inspection<'_> {
    /// Seed an edit dialog from the inspected authored and managed options.
    /// Project, environment and session choices are never editable user values.
    ///
    /// # Errors
    ///
    /// Refuses changed sources and invalid user option values.
    pub fn user_options(&self) -> Result<OptionStore, WriteError> {
        let writer = self.writer;
        let (position, data) = writer.capture(&self.directory, None)?;
        if position != self.position {
            return Err(WriteError::Changed);
        }
        let mut layers = data.compose_ready()?.layers;
        for fields in [&mut layers.user, &mut layers.managed] {
            fields.retain(|section, _| {
                OPTIONS.iter().any(|def| {
                    def.toml
                        .split_once('.')
                        .is_some_and(|(table, _)| table == section)
                })
            });
        }
        let resolved = layers
            .resolve(&Environment::default(), writer.builtin, writer.overridable)
            .map_err(Error::from)?;
        Ok(OptionStore::from_config(&resolved.config).0)
    }

    /// Publish a batch of checked registry edits as one document. Returns
    /// the winning origin of each edit, in input order. A project or
    /// environment winner leaves the saved value shadowed for this load.
    ///
    /// # Errors
    ///
    /// Rejects duplicate or excessive entries and all publication failures.
    /// An empty batch creates neither a lock nor a settings file.
    pub fn save_options(&self, edits: &[OptionEdit]) -> Result<Vec<Origin>, WriteError> {
        if edits.is_empty() {
            return Ok(Vec::new());
        }
        if edits.len() > OPTIONS.len() {
            return Err(WriteError::Scope);
        }
        let mut paths = Vec::with_capacity(edits.len());
        let mut values = Vec::with_capacity(edits.len());
        for edit in edits {
            let (def, value) = edit.parts();
            paths.push(def.toml.split('.').collect::<Vec<_>>());
            values.push(option_to_json(value));
        }
        let authorized: Vec<_> = paths.iter().map(Vec::as_slice).collect();
        let changes: Vec<_> = authorized
            .iter()
            .zip(&values)
            .map(|(path, value)| Edit {
                path,
                change: Change::Set(value),
            })
            .collect();
        let settings = self.publish(&authorized, &changes)?;
        Ok(authorized
            .iter()
            .map(|path| settings.resolved.origin(path))
            .collect())
    }

    /// Persist an explicit Always answer for the exact scope selected by
    /// the native permission gate. The caller supplies the canonical tool,
    /// actual MCP server for this call (including per-tool prompts), grant
    /// and rules used to ask. Returns the published effective policy
    /// for the same gate. This does not authorize the current call
    /// or change session state. The host must still enforce plan and deny rules.
    ///
    /// # Errors
    ///
    /// Refuses changed rules, protected defaults, wildcard server grants,
    /// shadowed destinations and publication failures. Never retry a stale
    /// answer against a fresh inspection.
    pub fn save_always(
        &self,
        tool: &str,
        server_owner: Option<&str>,
        grant: &PermissionGrant,
        rules: &PermissionsConfig,
    ) -> Result<PermissionsConfig, WriteError> {
        if tool.is_empty() || tool == EXIT_PLAN_TOOL {
            return Err(WriteError::Scope);
        }
        let path: &[&str] = match grant {
            PermissionGrant::Tool => &["permissions", "tools", tool, "default"],
            PermissionGrant::Server(server)
                if !server.is_empty() && server != "*" && server_owner == Some(server.as_str()) =>
            {
                &["permissions", "mcp", server]
            }
            PermissionGrant::Server(_) => return Err(WriteError::Scope),
        };
        let writer = self.writer;
        let (position, data) = writer.capture(&self.directory, None)?;
        if position != self.position {
            return Err(WriteError::Changed);
        }
        let data = data.compose_ready()?;
        let mut policy = Layers::default();
        for (source, target) in [
            (&data.layers.user, &mut policy.user),
            (&data.layers.managed, &mut policy.managed),
        ] {
            if let Some(permissions) = source.get("permissions") {
                target.insert("permissions".into(), permissions.clone());
            }
        }
        let stored = policy
            .resolve(&Environment::default(), writer.builtin, writer.overridable)
            .map_err(Error::from)?;
        let effective = data
            .resolve(writer.environment, writer.builtin, writer.overridable)?
            .resolved;
        if effective.config.permissions != *rules {
            return Err(WriteError::Changed);
        }
        let stored = &stored.config.permissions;
        if grant.is_tool()
            && !stored.tools.contains_key(tool)
            && server_owner.is_some_and(|name| stored.mcp_action(name) == PermissionAction::Deny)
        {
            return Err(WriteError::Scope);
        }
        if effective.origin(path) == Origin::Environment
            || [rules, stored].iter().any(|policy| match grant {
                PermissionGrant::Tool => {
                    policy.tools.get(tool).and_then(|rule| rule.default)
                        == Some(PermissionAction::Deny)
                }
                PermissionGrant::Server(server) => {
                    policy.mcp_action(server) == PermissionAction::Deny
                }
            })
        {
            return Err(WriteError::Scope);
        }
        let value = Value::String("allow".into());
        let published = self.publish(
            &[path],
            &[Edit {
                path,
                change: Change::Set(&value),
            }],
        )?;
        Ok(published.resolved.config.permissions)
    }
}

#[cfg(test)]
mod tests;
