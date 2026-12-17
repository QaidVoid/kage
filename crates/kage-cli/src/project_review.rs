//! Configured authority for dormant project review. This code does not
//! prepare a session, resolve credentials or call a tool.

use std::cell::OnceCell;
use std::collections::{BTreeMap, BTreeSet};

use kage_core::ThinkingLevel;
use kage_core::config::composition::project::{AuthorityFacts, FactRequest};
use kage_core::config::composition::{Error, Fields};
use kage_core::config::{Config, LoopSettings, McpConfig, McpServer, MediaToolConfig, TrustPart};
use kage_mcp::RESOURCE_TOOL;
use kage_mcp::manager::{
    configured_tool_disabled, enabled_servers, qualified_suffix, qualified_tool_name,
};
use kage_tools::ToolRegistry;
use serde::Serialize;
use serde_json::Value;
use sha2::{Digest, Sha256};

use crate::engine::{self, AgentSetup, Background, MEDIA_TOOLS};
use crate::permissions::{
    ANY_SERVER, ConfiguredRule, canonical_tool, configured_rule_source, longest_mcp_owner,
};

mod groups;
#[cfg(all(test, target_os = "linux"))]
mod preflight_tests;
#[cfg(test)]
mod tests;

/// Construct only configured facts. Runtime discovery and credentials stay
/// unavailable. A touched ambiguous route is refused rather than guessed.
pub(crate) fn facts(input: FactRequest<'_>) -> Result<AuthorityFacts, Error> {
    let FactRequest {
        project,
        effective,
        trusted,
        compare_host,
    } = input;
    let mut facts = AuthorityFacts::default();
    let tools = project.get("tools");
    let permissions = project.get("permissions");
    let mcp_declarations = field_map(project.get("mcp"), "servers");
    let delegation = project.contains_key("agents")
        || project
            .get("provider")
            .and_then(|p| p.get("default_model"))
            .is_some()
        || project.contains_key("loop")
        || project
            .get("ui")
            .and_then(|ui| ui.get("thinking_level"))
            .is_some();
    let routes_needed = project.contains_key("mcp")
        || tools.is_some()
        || permissions.is_some()
        || project.contains_key("shell")
        || delegation;
    if routes_needed {
        let native = Routes::new(effective);
        if let Some(tools) = tools {
            let roots = tool_guard(&native, tools, trusted)?;
            facts.parts.insert(
                TrustPart::Tools,
                groups::material(&native, trusted, TrustPart::Tools, tools, roots)?,
            );
        }
        if let Some(permissions) = permissions {
            let roots = permission_guard(&native, permissions, trusted)?;
            facts.parts.insert(
                TrustPart::Permissions,
                groups::material(&native, trusted, TrustPart::Permissions, permissions, roots)?,
            );
        }
        if let Some(mcp) = project.get("mcp") {
            if let Some(declarations) = mcp_declarations {
                check_declared_mcp(&native, declarations, trusted)?;
            }
            let own_enabled = mcp_declarations.is_some_and(|names| {
                enabled_servers(&effective.mcp).any(|(name, _)| names.contains_key(name))
            });
            if effective.mcp.allow_sampling && (own_enabled || mcp.get("allow_sampling").is_some())
            {
                configured_default(trusted)?;
            }
            facts.parts.insert(
                TrustPart::Mcp,
                groups::material(&native, trusted, TrustPart::Mcp, mcp, BTreeSet::new())?,
            );
        }
        if let Some(shell) = project.get("shell") {
            let mut roots = BTreeSet::new();
            if effective.tools.shell.enabled {
                roots.insert("shell");
                native.check_advertisements(|real, alias| {
                    real == "shell"
                        || (effective.shell != trusted.shell
                            && native.reaches_target(alias, |target| target == "shell"))
                })?;
                native.check_paths(&roots, &BTreeSet::new(), NamespaceScope::None, trusted)?;
            }
            facts.parts.insert(
                TrustPart::Shell,
                groups::material(&native, trusted, TrustPart::Shell, shell, roots)?,
            );
        }
        if delegation {
            check_delegation(&native, trusted)?;
        }
    }
    if compare_host {
        facts.host_default = configured_default(trusted).ok();
    }
    Ok(facts)
}

/// Compare configured child inputs, not live parent/session state.
/// An authored swarm limit does not change the agent tool's inputs.
fn check_delegation(native: &Routes<'_>, trusted: &Config) -> Result<(), Error> {
    let current = delegation_setup(native.config);
    let old = delegation_setup(trusted);
    let before_disabled = trusted.tools.disabled();
    let affected: BTreeSet<_> = ["agent", "swarm"]
        .into_iter()
        .filter(|name| {
            let swarm = *name == "swarm";
            let live = root_registration(native.config, &native.disabled, name) == Some(true);
            let lost_depth = current.max_depth == 0
                && root_registration(trusted, &before_disabled, name) == Some(true);
            (live || lost_depth)
                && DelegationInputs::new(native.config, &current, swarm)
                    != DelegationInputs::new(trusted, &old, swarm)
        })
        .collect();
    if affected.is_empty() {
        return Ok(());
    }
    let before = OnceCell::new();
    native.check_advertisements(|real, alias| {
        affected.contains(real)
            || native.reaches_target(alias, |name| {
                affected.contains(name) && native.known_late(name)
            })
            || native.incoming_changed(
                before.get_or_init(|| Routes::new(trusted)),
                alias,
                &affected,
            )
    })?;
    native.check_paths(&affected, &affected, NamespaceScope::None, trusted)
}

fn tool_guard<'a>(
    native: &'a Routes<'a>,
    tools: &'a Value,
    trusted: &'a Config,
) -> Result<BTreeSet<&'a str>, Error> {
    let names = tool_names(Some(tools)).filter(|name| *name != "rename");
    let renames = tool_names(tools.get("rename"));
    let mut direct = BTreeSet::new();
    let trusted_routes = OnceCell::new();
    let before = || trusted_routes.get_or_init(|| Routes::new(trusted));
    let rename_names: BTreeSet<_> = renames
        .flat_map(|from| {
            let effective_alias = native
                .registry
                .renames()
                .get(from)
                .map(String::as_str)
                .filter(|alias| native.attributed_alias(from, alias));
            let old_forward = trusted
                .tools
                .rename
                .get(from)
                .map(String::as_str)
                .filter(|alias| {
                    before()
                        .registry
                        .renames()
                        .get(from)
                        .is_some_and(|name| name == alias)
                });
            let trusted_alias =
                old_forward.filter(|alias| native.released_alias_affected(before(), from, alias));
            let retired = old_forward.is_some()
                && !native.registry.renames().contains_key(from)
                && native.eligible_real(from);
            let changes_route = effective_alias.is_some() || trusted_alias.is_some() || retired;
            if changes_route && native.eligible_real(from) {
                direct.insert(from);
            }
            [
                changes_route.then_some(from),
                effective_alias,
                trusted_alias,
            ]
            .into_iter()
            .flatten()
        })
        .collect();
    let trusted_disabled = trusted.tools.disabled();
    let mut changed = rename_names;
    let mut changed_targets = BTreeSet::new();
    let settings = names
        .clone()
        .next()
        .map(|_| {
            Ok::<_, Error>((
                serde_json::to_value(&native.config.tools).map_err(|_| Error::ProjectAuthority)?,
                serde_json::to_value(&trusted.tools).map_err(|_| Error::ProjectAuthority)?,
            ))
        })
        .transpose()?;
    for name in names {
        let active = native.eligible_real(name);
        if active {
            direct.insert(name);
            if let Some((current, prior)) = &settings
                && groups::tool_settings(native.config, name, current.get(name))?
                    != groups::tool_settings(trusted, name, prior.get(name))?
            {
                changed_targets.insert(name);
            }
        }
        if native.disabled.contains(name) != trusted_disabled.contains(name)
            && (active || before().eligible_real(name))
        {
            changed.insert(name);
        } else if !native.disabled.contains(name)
            && !native.configured_name(name)
            && !native.connected(name)
        {
            return Err(Error::ProjectAuthority);
        }
    }
    native.check_advertisements(|real, alias| {
        direct.contains(real)
            || (!changed.is_empty() && native.incoming_changed(before(), alias, &changed))
            || (!changed_targets.is_empty()
                && native.reaches_target(alias, |target| changed_targets.contains(target)))
    })?;
    let roots = direct.union(&changed).copied().collect();
    native.check_paths(&roots, &changed, NamespaceScope::None, trusted)?;
    Ok(roots)
}

fn permission_guard<'a>(
    native: &'a Routes<'a>,
    permission: &'a Value,
    trusted: &Config,
) -> Result<BTreeSet<&'a str>, Error> {
    let names: BTreeSet<_> = tool_names(permission.get("tools")).collect();
    let boundary_changed = permission.get("extra_dirs").is_some()
        && native.config.permissions.extra_dirs != trusted.permissions.extra_dirs;
    let writers = ["write", "edit"].into_iter().filter(|name| {
        boundary_changed
            && native.eligible_real(name)
            && directory_boundary(&native.config.permissions, name)
    });
    let scope =
        field_map(Some(permission), "mcp").map_or(NamespaceScope::None, NamespaceScope::Rules);
    native.check_paths(&names, &BTreeSet::new(), scope, trusted)?;
    if boundary_changed {
        native.check_directory_paths()?;
    }
    if !names.is_empty() || !matches!(scope, NamespaceScope::None) {
        let before = OnceCell::new();
        native.check_advertisements(|_, alias| {
            let mut path = Vec::new();
            let gate = canonical_tool(&native.aliases, alias, |name| path.push(name));
            if !path.iter().any(|name| names.contains(name))
                && !scope.affects_path(native, gate, &path)
            {
                return false;
            }
            let before = before.get_or_init(|| Routes::new(trusted));
            native.route_changed(
                before,
                alias,
                gate,
                canonical_tool(&before.aliases, alias, |_| {}),
            ) || gate.is_some_and(|name| native.rule_value_changed(before, name, &names, scope))
        })?;
    }
    Ok(names
        .into_iter()
        .filter(|name| {
            native.eligible_real(name)
                || native.uncertain_media(name)
                || native.aliases.contains_key(*name)
                || (*name == RESOURCE_TOOL && !native.disabled.contains(*name))
        })
        .chain(writers)
        .collect())
}

/// Configured write/edit rules can require the outside-directory prompt.
/// A staged projection never resolves the paths themselves.
fn directory_boundary(rules: &kage_core::permissions::PermissionsConfig, name: &str) -> bool {
    matches!(name, "write" | "edit")
        && !rules.allows_by_default(name)
        && rules
            .tools
            .get(name)
            .is_none_or(|rule| rule.default.is_none() || !rule.allow.is_empty())
}

fn check_declared_mcp(
    native: &Routes<'_>,
    declarations: &Fields,
    trusted: &Config,
) -> Result<(), Error> {
    let scope = NamespaceScope::Declared(declarations, &trusted.mcp);
    native.check_paths(&BTreeSet::new(), &BTreeSet::new(), scope, trusted)?;
    let before = OnceCell::new();
    let changed = |id: &String, spec: &McpServer| {
        declarations.contains_key(id) && trusted.mcp.servers.get(id) != Some(spec)
    };
    let resource_changed = native.available(RESOURCE_TOOL)
        && enabled_servers(&native.config.mcp).any(|(id, spec)| changed(id, spec));
    native.check_advertisements(|real, alias| {
        if scope.declared_supplier(native, real)
            || native.reaches_target(alias, |target| {
                if target == RESOURCE_TOOL {
                    resource_changed
                } else {
                    native.suppliers(target).any(|(id, spec)| changed(id, spec))
                }
            })
        {
            return true;
        }
        let mut path = Vec::new();
        let gate = canonical_tool(&native.aliases, alias, |name| path.push(name));
        if !scope.affects_path(native, gate, &path) {
            return false;
        }
        let before = before.get_or_init(|| Routes::new(trusted));
        native.route_changed(
            before,
            alias,
            gate,
            canonical_tool(&before.aliases, alias, |_| {}),
        )
    })
}

fn field_map<'a>(value: Option<&'a Value>, key: &str) -> Option<&'a Fields> {
    value?.get(key)?.as_object().filter(|map| !map.is_empty())
}

fn tool_names(value: Option<&Value>) -> impl Clone + Iterator<Item = &str> {
    value
        .and_then(Value::as_object)
        .into_iter()
        .flat_map(Fields::keys)
        .map(String::as_str)
}

fn digest(input: impl Serialize) -> Result<[u8; 32], Error> {
    let mut value = serde_json::to_value(input).map_err(|_| Error::ProjectAuthority)?;
    value.sort_all_objects();
    Ok(Sha256::digest(serde_json::to_vec(&value).map_err(|_| Error::ProjectAuthority)?).into())
}

struct Routes<'a> {
    config: &'a Config,
    registry: ToolRegistry,
    aliases: BTreeMap<String, String>,
    disabled: BTreeSet<String>,
}

#[derive(Clone, Copy)]
enum NamespaceScope<'a> {
    None,
    Rules(&'a Fields),
    Declared(&'a Fields, &'a McpConfig),
}

impl NamespaceScope<'_> {
    /// Any selected server can supply the shared resource tool. The gate
    /// uses the requested name even if that server is absent or disabled.
    /// An alias must not change the policy for those lookups either.
    fn affects_resource_dispatch(&self, native: &Routes<'_>) -> bool {
        if !native.available(RESOURCE_TOOL) {
            return false;
        }
        match self {
            Self::None => false,
            Self::Rules(rules) => !rules.is_empty(),
            Self::Declared(names, _) => native.server_names().any(|id| names.contains_key(id)),
        }
    }

    fn declared_supplier(&self, native: &Routes<'_>, name: &str) -> bool {
        let Self::Declared(declared, _) = self else {
            return false;
        };
        if name == RESOURCE_TOOL {
            return self.affects_resource_dispatch(native);
        }
        native
            .suppliers(name)
            .any(|(id, _)| declared.contains_key(id))
    }

    fn affects_path(&self, native: &Routes<'_>, gate: Option<&str>, path: &[&str]) -> bool {
        gate.is_some_and(|name| self.affects(native, name))
            || path
                .iter()
                .any(|name| gate != Some(*name) && self.affects_dispatch(native, name))
    }

    /// A qualified alias may later register as a real MCP name even
    /// if the base registry cannot follow its gate path.
    fn affects_dispatch(&self, native: &Routes<'_>, name: &str) -> bool {
        if name == RESOURCE_TOOL {
            return self.affects_resource_dispatch(native);
        }
        match self {
            Self::None => false,
            Self::Rules(_) => self.affects(native, name) && native.suppliers(name).next().is_some(),
            Self::Declared(declarations, before) => {
                let owns = |servers: &McpConfig| {
                    longest_mcp_owner(enabled_servers(servers).map(|(id, _)| id.as_str()), name)
                        .is_some_and(|id| declarations.contains_key(id))
                };
                let owned = owns(&native.config.mcp) || owns(before);
                native
                    .suppliers(name)
                    .any(|(id, _)| owned || declarations.contains_key(id))
            }
        }
    }

    /// A declared terminal supplier matters even if an inherited
    /// literal or a different server still determines its gate rule.
    fn affects(&self, native: &Routes<'_>, name: &str) -> bool {
        if self.declared_supplier(native, name) {
            return true;
        }
        let config = native.config;
        let rule = configured_rule_source(&config.permissions, native.server_names(), name);
        match (self, rule) {
            (Self::Rules(rules), ConfiguredRule::Server(owner)) => {
                project_server(config, Some(rules), owner)
            }
            (Self::Rules(_), ConfiguredRule::Resource) => true,
            (Self::Declared(declared, before), ConfiguredRule::Resource) => {
                enabled_servers(&config.mcp)
                    .chain(enabled_servers(before))
                    .any(|(server, _)| declared.contains_key(server))
            }
            (
                Self::Declared(declared, before),
                ConfiguredRule::Server(_) | ConfiguredRule::Fallback,
            ) => {
                // The same canonical name and current literal rules select
                // its native owner with either set of configured servers.
                let old = configured_rule_source(
                    &config.permissions,
                    enabled_servers(before).map(|(name, _)| name.as_str()),
                    name,
                );
                matches!(rule, ConfiguredRule::Server(owner) if declared.contains_key(owner))
                    || matches!(old, ConfiguredRule::Server(owner) if declared.contains_key(owner))
            }
            _ => false,
        }
    }
}

fn root_registration(config: &Config, disabled: &BTreeSet<String>, name: &str) -> Option<bool> {
    engine::configured_root_tool(config, name).map(|enabled| enabled && !disabled.contains(name))
}

impl<'a> Routes<'a> {
    fn new(config: &'a Config) -> Self {
        let registry = kage_tools::configured_registry(&config.tools, &config.shell);
        let aliases = registry.alias_map();
        Self {
            config,
            registry,
            aliases,
            disabled: config.tools.disabled(),
        }
    }

    fn known_late(&self, name: &str) -> bool {
        root_registration(self.config, &self.disabled, name).unwrap_or_else(|| {
            !self.disabled.contains(name)
                && media(self.config, name).is_some_and(|tool| {
                    engine::media_tool::configured_registration(tool, self.config) == Some(true)
                })
        })
    }

    fn eligible_real(&self, real: &str) -> bool {
        self.registry
            .get(real)
            .is_some_and(|tool| tool.name() == real)
            || self.known_late(real)
            || (real == RESOURCE_TOOL && self.available(real))
            || self.suppliers(real).next().is_some()
    }

    fn attributed_alias(&self, real: &str, alias: &str) -> bool {
        self.aliases.get(alias).is_some_and(|winner| winner == real)
            || (self
                .registry
                .renames()
                .get(real)
                .is_some_and(|name| name == alias)
                && self.eligible_real(real))
    }

    fn released_alias_affected(&self, before: &Routes<'_>, real: &str, alias: &str) -> bool {
        let connected = self.connected(alias);
        let actual = self.registry.get(alias).map(|tool| tool.name());
        if !connected
            && (self.disabled.contains(alias)
                || (actual.is_none() && !(self.configured_name(alias) && self.available(alias))))
        {
            return false;
        }
        // A configured forward entry is not an old gate edge when it lost
        // the reverse map and its real source did not advertise it.
        before.attributed_alias(real, alias)
            && (connected
                || before.registry.get(alias).map(|tool| tool.name()) != actual
                || canonical_tool(&before.aliases, alias, |_| {})
                    != canonical_tool(&self.aliases, alias, |_| {}))
    }

    fn uncertain_media(&self, name: &str) -> bool {
        !self.disabled.contains(name)
            && media(self.config, name).is_some_and(|tool| {
                engine::media_tool::configured_registration(tool, self.config).is_none()
            })
    }

    /// The native listing uses each eligible real tool's forward name.
    /// Only check an advertisement in the affected current scope.
    fn check_advertisements(
        &self,
        mut related: impl FnMut(&str, &str) -> bool,
    ) -> Result<(), Error> {
        for (real, alias) in self.registry.renames() {
            if !related(real, alias) {
                continue;
            }
            let possible_only = self.uncertain_media(real);
            if (self.eligible_real(real) || possible_only)
                && (canonical_tool(&self.aliases, alias, |_| {}) != Some(real)
                    || self
                        .registry
                        .get(alias)
                        .is_some_and(|tool| tool.name() != real))
            {
                return Err(if possible_only {
                    Error::ProjectAuthority
                } else {
                    Error::ProjectRename
                });
            }
        }
        Ok(())
    }

    /// A configured input can change without changing the route. Check
    /// both the actual static recipient and the bounded gate destination.
    fn reaches_target(&self, alias: &str, changed: impl Fn(&str) -> bool) -> bool {
        self.registry
            .get(alias)
            .is_some_and(|tool| changed(tool.name()))
            || canonical_tool(&self.aliases, alias, |_| {}).is_some_and(changed)
    }

    fn incoming_changed(&self, before: &Routes<'_>, alias: &str, touched: &BTreeSet<&str>) -> bool {
        let mut related = false;
        let mut visit = |name: &str| related |= touched.contains(name);
        let gate = canonical_tool(&self.aliases, alias, &mut visit);
        let old_gate = canonical_tool(&before.aliases, alias, visit);
        related && self.route_changed(before, alias, gate, old_gate)
    }

    fn route_changed(
        &self,
        before: &Routes<'_>,
        alias: &str,
        gate: Option<&str>,
        old_gate: Option<&str>,
    ) -> bool {
        gate != old_gate
            || self.registry.get(alias).map(|tool| tool.name())
                != before.registry.get(alias).map(|tool| tool.name())
            || gate.is_some_and(|real| {
                self.eligible_real(real) != before.eligible_real(real)
                    || configured_rule_source(&self.config.permissions, self.server_names(), real)
                        != configured_rule_source(
                            &before.config.permissions,
                            before.server_names(),
                            real,
                        )
            })
    }

    fn rule_value_changed(
        &self,
        before: &Routes<'_>,
        name: &str,
        names: &BTreeSet<&str>,
        scope: NamespaceScope<'_>,
    ) -> bool {
        let rules = &self.config.permissions;
        let old = &before.config.permissions;
        let boundary_changed =
            rules.extra_dirs != old.extra_dirs && directory_boundary(rules, name);
        match configured_rule_source(rules, self.server_names(), name) {
            ConfiguredRule::Literal => {
                rules.tools.get(name) != old.tools.get(name) || boundary_changed
            }
            ConfiguredRule::Server(owner) => rules.mcp_action(owner) != old.mcp_action(owner),
            ConfiguredRule::Resource => {
                if rules.tools.get(name) != old.tools.get(name) {
                    return true;
                }
                let changed = |id| rules.mcp_action(id) != old.mcp_action(id);
                let explicit = match scope {
                    NamespaceScope::Rules(ids) => Some(ids),
                    _ => None,
                };
                let exact_resource = names.contains(name);
                (exact_resource || explicit.is_some_and(|ids| ids.contains_key(ANY_SERVER)))
                    && changed(ANY_SERVER)
                    || explicit
                        .into_iter()
                        .flat_map(Fields::keys)
                        .any(|id| changed(id))
                    || exact_resource && self.server_names().any(changed)
            }
            ConfiguredRule::Fallback => boundary_changed,
        }
    }

    fn connected(&self, name: &str) -> bool {
        self.aliases.contains_key(name) || self.aliases.values().any(|other| other == name)
    }

    fn server_names(&self) -> impl Iterator<Item = &str> {
        enabled_servers(&self.config.mcp).map(|(name, _)| name.as_str())
    }

    fn available(&self, name: &str) -> bool {
        if let Some(available) = root_registration(self.config, &self.disabled, name) {
            return available;
        }
        if self.disabled.contains(name) {
            return false;
        }
        if let Some(tool) = media(self.config, name) {
            return engine::media_tool::configured_registration(tool, self.config) != Some(false);
        }
        if name == RESOURCE_TOOL {
            return self.server_names().next().is_some();
        }
        let candidates = self
            .config
            .mcp
            .servers
            .keys()
            .any(|server| mcp_suffix(server, name));
        !candidates || self.suppliers(name).next().is_some()
    }

    fn configured_name(&self, name: &str) -> bool {
        self.registry.was_registered(name)
            || engine::configured_root_tool(self.config, name).is_some()
            || media(self.config, name).is_some()
            || name == RESOURCE_TOOL
            || self
                .config
                .mcp
                .servers
                .keys()
                .any(|server| mcp_suffix(server, name))
    }

    fn potential_suppliers<'r>(
        &'r self,
        tool: &'r str,
    ) -> impl Iterator<Item = (&'r String, &'r McpServer)> {
        enabled_servers(&self.config.mcp).filter(move |(name, spec)| {
            mcp_suffix(name, tool) && !configured_tool_disabled(name, tool, &spec.disabled_tools)
        })
    }

    fn eligible_suppliers<'r>(
        &'r self,
        tool: &'r str,
    ) -> impl Iterator<Item = (&'r String, &'r McpServer)> {
        self.potential_suppliers(tool)
            .filter(move |_| self.registry.get(tool).is_none())
    }

    fn suppliers<'r>(&'r self, tool: &'r str) -> impl Iterator<Item = (&'r String, &'r McpServer)> {
        self.eligible_suppliers(tool)
            .filter(move |_| !self.disabled.contains(tool))
    }

    /// The directory rule follows the terminal gate, not a writer
    /// spelling passed through on the way to a different tool.
    fn check_directory_paths(&self) -> Result<(), Error> {
        let applies = |name: &str| directory_boundary(&self.config.permissions, name);
        for start in self.aliases.keys() {
            let mut path = Vec::new();
            let gate = canonical_tool(&self.aliases, start, |name| path.push(name));
            if gate.is_some_and(applies) {
                self.check_dispatch(start, gate, &path)?;
            }
        }
        self.check_advertisements(|_, alias| {
            canonical_tool(&self.aliases, alias, |_| {}).is_some_and(applies)
        })
    }

    fn check_dispatch(&self, start: &str, gate: Option<&str>, path: &[&str]) -> Result<(), Error> {
        if self
            .registry
            .get(start)
            .is_some_and(|tool| gate != Some(tool.name()))
            || path.iter().any(|name| {
                gate != Some(*name)
                    && (self
                        .registry
                        .get(name)
                        .is_some_and(|tool| tool.name() == *name)
                        || self.known_late(name))
            })
        {
            return Err(Error::ProjectRename);
        }
        if gate.is_some_and(|name| !self.configured_name(name))
            || path.iter().any(|name| {
                gate != Some(*name)
                    && ((*name == RESOURCE_TOOL && self.available(name))
                        || self.suppliers(name).next().is_some()
                        || self.uncertain_media(name))
            })
        {
            return Err(Error::ProjectAuthority);
        }
        Ok(())
    }

    /// Observe the native bounded permission path and concrete dispatch,
    /// only for affected names. A discovered late registration is not
    /// simulated. An ambiguous relevant collision is refused.
    fn check_paths(
        &self,
        seeds: &BTreeSet<&str>,
        restricted_media: &BTreeSet<&str>,
        servers: NamespaceScope<'_>,
        trusted: &Config,
    ) -> Result<(), Error> {
        if seeds.is_empty() && matches!(servers, NamespaceScope::None) {
            return Ok(());
        }
        let starts = self.aliases.keys().map(String::as_str).chain(
            seeds
                .iter()
                .copied()
                .filter(|name| !self.aliases.contains_key(*name)),
        );
        for start in starts {
            let mut path = Vec::new();
            let gate = canonical_tool(&self.aliases, start, |name| path.push(name));
            let server_affected = servers.affects_path(self, gate, &path);
            let named = path.iter().any(|name| seeds.contains(name));
            if !server_affected && !named {
                continue;
            }
            if path.iter().any(|name| restricted_media.contains(name))
                && path.iter().any(|name| MEDIA_TOOLS.contains(name))
            {
                return Err(Error::ProjectRename);
            }
            self.check_dispatch(start, gate, &path)?;
            if let Some(tool) = gate.filter(|tool| named && self.available(tool)) {
                match tool {
                    "agent" | "swarm" => {
                        delegation_target(self.config, trusted, tool == "swarm")?;
                    }
                    _ => {
                        if let Some(media) = media(self.config, tool) {
                            media_provider(media, &self.config.providers)?;
                        }
                    }
                }
            }
        }
        Ok(())
    }
}

fn mcp_suffix(server: &str, tool: &str) -> bool {
    qualified_suffix(server, tool).is_some_and(|tool| !tool.is_empty())
}

fn project_server(config: &Config, rules: Option<&Fields>, server: &str) -> bool {
    rules.is_some_and(|table| {
        table.contains_key(server)
            || (table.contains_key(ANY_SERVER) && !config.permissions.mcp.contains_key(server))
    })
}

fn media<'a>(config: &'a Config, name: &str) -> Option<&'a MediaToolConfig> {
    match name {
        engine::GENERATE_IMAGE_TOOL => Some(&config.tools.generate_image),
        engine::EDIT_IMAGE_TOOL => Some(&config.tools.edit_image),
        engine::GENERATE_MUSIC_TOOL => Some(&config.tools.generate_music),
        engine::GENERATE_SPEECH_TOOL => Some(&config.tools.generate_speech.endpoint),
        _ => None,
    }
}

fn media_settings(
    tool: &mut Fields,
    cfg: &MediaToolConfig,
    speech_voice: Option<&str>,
) -> Result<(), Error> {
    use engine::media_tool;
    if let Some((_, selector)) = media_tool::direct_endpoint(cfg) {
        tool.remove("provider");
        if selector.is_none() {
            tool.remove("api_key_env");
        }
    } else {
        for key in ["base_url", "api_key_env", "headers"] {
            tool.remove(key);
        }
        if tool.get("provider").and_then(Value::as_str) == Some("") {
            tool.remove("provider");
        }
    }
    let model = media_tool::model(cfg).map_err(|_| Error::ProjectAuthority)?;
    let timeout = media_tool::timeout(cfg).map_err(|_| Error::ProjectAuthority)?;
    tool.insert("model".into(), Value::String(model));
    tool.insert("timeout_secs".into(), Value::from(timeout.as_secs()));
    if let Some(voice) = speech_voice {
        tool.insert("voice".into(), Value::from(voice));
    } else {
        tool.remove("voice");
    }
    Ok(())
}

fn web_search_settings(config: &Config) -> Result<Option<Value>, Error> {
    let mut tool = config.tools.web_search.clone();
    let (url, selector) = tool.endpoint_options();
    (tool.url, tool.api_key_env) = (url.map(str::to_owned), selector.map(str::to_owned));
    (!tool.is_default())
        .then(|| serde_json::to_value(tool).map_err(|_| Error::Invalid))
        .transpose()
}

fn configured_default(config: &Config) -> Result<[u8; 32], Error> {
    configured_model(config, &config.provider.default_model)
}

/// Record the configured destination using registry model syntax and the
/// selected config entry. This does not resolve credentials, look up cached
/// models or elect a fallback from session state. A keyless custom always
/// replaces the catalog slot. Otherwise keep a same-ID override when
/// the credential selectors can give them different availability.
fn configured_model(config: &Config, id: &str) -> Result<[u8; 32], Error> {
    let (provider, model) = kage_core::split_model(id).ok_or(Error::ProjectAuthority)?;
    if provider == "acp" {
        let agent = config
            .acp
            .agents
            .get(model)
            .ok_or(Error::ProjectAuthority)?;
        return digest((provider, model, agent));
    }
    let custom = config.providers.custom.get(provider);
    if custom.is_none() && !crate::providers::is_compiled_provider(provider) {
        return Err(Error::ProjectAuthority);
    }
    let selector = custom.map(|entry| entry.key_env(provider));
    let configured = custom.map(|entry| {
        (
            entry.kind,
            &entry.base_url,
            &selector,
            &entry.headers,
            entry.thinking,
            entry.tool_use,
            entry.caching,
            crate::providers::custom_input_cache(entry),
            &entry.models_url,
            entry
                .models
                .iter()
                .filter(|item| item.id == model)
                .collect::<Vec<_>>(),
        )
    });
    let overrides = config.providers.overrides.get(provider);
    let catalog = crate::providers::catalog_may_supply(provider, selector.as_deref(), overrides)
        .then(|| {
            let mut base = overrides.and_then(|entry| entry.base_url.as_deref());
            if base.is_some() && base == crate::providers::compiled_default_base(provider) {
                base = None;
            }
            let headers = overrides
                .map(|entry| &entry.headers)
                .filter(|headers| !headers.is_empty());
            let patch: Vec<_> = overrides
                .into_iter()
                .flat_map(|entry| &entry.models)
                .filter(|item| item.id == model)
                .collect();
            (
                base,
                crate::providers::configured_key_env(provider, overrides),
                headers,
                overrides.is_some_and(|entry| crate::providers::hosted_images(provider, entry)),
                patch,
            )
        });
    digest((provider, model, configured, catalog))
}

/// Media calls use a nonblank direct URL first, then a custom provider before
/// a compiled provider. Bind only the provider's endpoint inputs, never
/// resolve credentials, inspect auth state or contact the provider.
fn media_provider(
    tool: &MediaToolConfig,
    providers: &kage_core::config::ProvidersConfig,
) -> Result<Option<[u8; 32]>, Error> {
    let Some(id) = tool.provider.as_deref().filter(|id| !id.is_empty()) else {
        return Ok(None);
    };
    if engine::media_tool::direct_endpoint(tool).is_some() {
        return Ok(None);
    }
    if let Some(provider) = providers.custom.get(id) {
        return digest((
            id,
            provider.kind,
            &provider.base_url,
            provider.key_env(id),
            &provider.headers,
        ))
        .map(Some);
    }
    let catalog = engine::media_tool::catalog_endpoint_inputs(id, providers)
        .map_err(|_| Error::ProjectAuthority)?;
    digest((id, catalog)).map(Some)
}

fn delegation_setup(config: &Config) -> AgentSetup {
    AgentSetup::from_config(
        kage_core::agents::AgentDefs::default(),
        config,
        Background::Hold,
    )
}

type DelegationLimits = (
    (u8, usize, u32, Option<std::time::Duration>, u64),
    Option<(usize, u64)>,
);

fn delegation_limits(setup: &AgentSetup, swarm: bool) -> DelegationLimits {
    (
        (
            setup.max_depth,
            setup.max_running,
            setup.max_turns,
            setup.timeout,
            setup.budget,
        ),
        swarm.then_some((setup.swarm_max_items, setup.swarm_timeout_ms)),
    )
}

#[derive(PartialEq)]
struct DelegationInputs<'a> {
    limits: DelegationLimits,
    model: String,
    inherits_model: bool,
    inherits_thinking: bool,
    thinking: Option<ThinkingLevel>,
    loop_settings: &'a LoopSettings,
}

impl<'a> DelegationInputs<'a> {
    fn new(config: &'a Config, setup: &'a AgentSetup, swarm: bool) -> Self {
        Self {
            limits: delegation_limits(setup, swarm),
            model: kage_core::canonical_model(
                setup
                    .model
                    .as_deref()
                    .unwrap_or(&config.provider.default_model),
            ),
            inherits_model: setup.model.is_none(),
            inherits_thinking: setup.thinking.is_none(),
            thinking: setup.thinking.or_else(|| {
                config
                    .ui
                    .thinking_level
                    .as_deref()
                    .and_then(ThinkingLevel::parse)
            }),
            loop_settings: &config.loop_settings,
        }
    }
}

fn delegation_target(config: &Config, trusted: &Config, swarm: bool) -> Result<[u8; 32], Error> {
    let setup = delegation_setup(config);
    let inputs = DelegationInputs::new(config, &setup, swarm);
    let model = configured_model(config, &inputs.model)?;
    let inherits_model = inputs.inherits_model;
    let inherited_host = inherits_model
        .then(|| configured_default(trusted))
        .transpose()?
        .filter(|host| *host != model);
    let (controls, swarm) = inputs.limits;
    digest((
        controls,
        swarm,
        inherits_model,
        model,
        inherited_host,
        inputs.inherits_thinking,
        inputs.thinking,
        inputs.loop_settings,
    ))
}
