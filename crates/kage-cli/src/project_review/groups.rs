//! Conservative, typed per-part receipt groups. The native safety guard is
//! independent of this projection. It decides whether a route can be used.

use super::*;
use crate::rpc::FS_READ_RULE;

/// Borrow only selected entries. Distinct namespaces join only through a
/// rename or a qualified-prefix family, not through a global capability.
struct Members<'a> {
    tools: BTreeSet<&'a str>,
    servers: BTreeSet<&'a str>,
}

impl<'a> Members<'a> {
    fn close(
        &mut self,
        native: &'a Routes<'_>,
        trusted: &'a Config,
        prior: &'a ToolRegistry,
        settings: &'a Fields,
    ) {
        let config = native.config;
        let dormant = trusted.tools.disabled();
        let historic = prior.renames().iter().filter(|(real, alias)| {
            !dormant.contains(*real)
                && (!native.disabled.contains(*alias) || native.registry.get(alias).is_some())
        });
        let links = native.registry.renames().iter().chain(historic);
        let servers: BTreeMap<_, _> = config
            .mcp
            .servers
            .keys()
            .chain(trusted.mcp.servers.keys())
            .map(|id| (id.as_str(), qualified_tool_name(id, "")))
            .collect();
        let names = settings
            .keys()
            .chain(config.permissions.tools.keys())
            .chain(trusted.permissions.tools.keys())
            .map(String::as_str)
            .chain(
                links
                    .clone()
                    .flat_map(|(from, to)| [from.as_str(), to.as_str()]),
            );
        loop {
            let size = (self.tools.len(), self.servers.len());
            include_aliases(&mut self.tools, links.clone());
            for (&name, prefix) in &servers {
                if self.tools.iter().any(|tool| mcp_suffix(name, tool))
                    || self
                        .servers
                        .iter()
                        .filter_map(|id| servers.get(id))
                        .any(|other| prefix.starts_with(other) || other.starts_with(prefix))
                {
                    self.servers.insert(name);
                }
            }
            for name in names.clone() {
                if self.servers.iter().any(|id| mcp_suffix(id, name)) {
                    self.tools.insert(name);
                }
            }
            if (self.tools.len(), self.servers.len()) == size {
                break;
            }
        }
    }
}

fn include_aliases<'a>(
    names: &mut BTreeSet<&'a str>,
    links: impl Iterator<Item = (&'a String, &'a String)>,
) {
    for (from, to) in links {
        if names.contains(from.as_str()) || names.contains(to.as_str()) {
            names.extend([from.as_str(), to.as_str()]);
        }
    }
}

pub(super) fn material(
    native: &Routes<'_>,
    trusted: &Config,
    part: TrustPart,
    value: &Value,
    roots: BTreeSet<&str>,
) -> Result<[u8; 32], Error> {
    let config = native.config;
    let rules = &config.permissions;
    let Value::Object(settings) =
        serde_json::to_value(&config.tools).map_err(|_| Error::Invalid)?
    else {
        return Err(Error::Invalid);
    };
    let mut group = Members {
        tools: roots,
        servers: BTreeSet::new(),
    };
    let authored_servers = authored_servers(part, value);
    let explicit_sampling = part == TrustPart::Mcp && value.get("allow_sampling").is_some();
    let active_servers = enabled_servers(&config.mcp);
    if let Some(ids) = authored_servers {
        group.servers.extend(
            ids.keys()
                .map(String::as_str)
                .filter(|id| part != TrustPart::Permissions || *id != ANY_SERVER),
        );
        if part == TrustPart::Permissions && ids.contains_key(ANY_SERVER) {
            group.servers.extend(
                enabled_servers(&config.mcp)
                    .map(|(id, _)| id.as_str())
                    .filter(|id| project_server(config, Some(ids), id)),
            );
        }
    }
    if explicit_sampling && config.mcp.allow_sampling != trusted.mcp.allow_sampling {
        group
            .servers
            .extend(active_servers.map(|(id, _)| id.as_str()));
    }
    let prior = ToolRegistry::new().with_renames(&trusted.tools.rename);
    group.close(native, trusted, &prior, &settings);
    let resources = !native.disabled.contains(RESOURCE_TOOL);
    let all_resources = resources && group.tools.contains(RESOURCE_TOOL);
    if all_resources {
        group
            .servers
            .extend(enabled_servers(&config.mcp).map(|(id, _)| id.as_str()));
        group.close(native, trusted, &prior, &settings);
    }

    let (tools, endpoints) = tool_rows(native, &group, &settings)?;
    let renames: BTreeMap<_, _> = native
        .registry
        .renames()
        .iter()
        .filter(|(from, to)| {
            group.tools.contains(from.as_str()) || group.tools.contains(to.as_str())
        })
        .collect();
    let native_fs = part == TrustPart::Permissions
        && field_map(Some(value), "tools").is_some_and(|tools| tools.contains_key(FS_READ_RULE));
    let tool_policy: BTreeMap<_, _> = rules
        .tools
        .iter()
        .filter(|(name, _)| {
            (native_fs && name.as_str() == FS_READ_RULE)
                || group.tools.contains(name.as_str())
                    && (!native.disabled.contains(*name)
                        || native.registry.get(name).is_some()
                        || group.servers.iter().any(|server| mcp_suffix(server, name)))
        })
        .collect();
    let model_shell =
        (group.tools.contains("shell") && live_member(native, "shell")).then_some(&config.shell);
    let manual = (part == TrustPart::Shell && value.get("program").is_some())
        .then_some(&config.shell.program);
    let outside = (part == TrustPart::Permissions && value.get("extra_dirs").is_some()
        || ["write", "edit"].into_iter().any(|name| {
            group.tools.contains(name)
                && live_member(native, name)
                && directory_boundary(rules, name)
        }))
    .then_some(&rules.extra_dirs);
    let delegation = (group.tools.contains("agent") && live_member(native, "agent")
        || group.tools.contains("swarm") && live_member(native, "swarm"))
    .then(|| {
        delegation_target(
            config,
            trusted,
            group.tools.contains("swarm") && live_member(native, "swarm"),
        )
        .ok()
    });
    digest((
        "configured-group-v1",
        part.as_str(),
        tools,
        endpoints,
        renames,
        tool_policy,
        server_rows(native, trusted, part, value, &group),
        (model_shell, manual, outside, delegation),
    ))
}

fn authored_servers(part: TrustPart, value: &Value) -> Option<&Fields> {
    let key = match part {
        TrustPart::Mcp => "servers",
        TrustPart::Permissions => "mcp",
        _ => return None,
    };
    field_map(Some(value), key)
}

/// The resource endpoint has one real name, but a scoped server receipt
/// must not import the other servers just to record that advertisement.
#[derive(Serialize)]
enum Resources<'a> {
    OutsideScope,
    Disabled,
    Enabled {
        rule: Option<&'a kage_core::permissions::ToolPermissionRules>,
        list: Option<kage_core::permissions::PermissionAction>,
        #[serde(skip_serializing_if = "Option::is_none")]
        listing_peers: Option<Vec<&'a str>>,
        renames: BTreeMap<&'a String, &'a String>,
        disabled: BTreeSet<&'a str>,
        descriptions: BTreeMap<String, String>,
    },
}

fn resources<'a>(
    native: &'a Routes<'_>,
    relevant: bool,
    list_action: bool,
    list_peers: bool,
) -> Resources<'a> {
    if !relevant {
        return Resources::OutsideScope;
    }
    if native.disabled.contains(RESOURCE_TOOL) {
        return Resources::Disabled;
    }
    let config = native.config;
    let mut names = BTreeSet::from([RESOURCE_TOOL]);
    loop {
        let count = names.len();
        include_aliases(&mut names, native.registry.renames().iter());
        if names.len() == count {
            break;
        }
    }
    Resources::Enabled {
        rule: config.permissions.tools.get(RESOURCE_TOOL),
        list: list_action.then(|| config.permissions.mcp_action(ANY_SERVER)),
        listing_peers: list_peers.then(|| native.server_names().collect()),
        renames: native
            .registry
            .renames()
            .iter()
            .filter(|(from, _)| names.contains(from.as_str()))
            .collect(),
        disabled: names
            .iter()
            .copied()
            .filter(|name| native.disabled.contains(*name))
            .collect(),
        descriptions: config
            .tools
            .descriptions()
            .into_iter()
            .filter(|(name, _)| names.contains(name.as_str()) && native.eligible_real(name))
            .collect(),
    }
}

fn server_rows<'a>(
    native: &Routes<'a>,
    trusted: &Config,
    part: TrustPart,
    value: &Value,
    group: &Members<'a>,
) -> impl Serialize {
    let config = native.config;
    let rules = &config.permissions;
    let authored_servers = authored_servers(part, value);
    let explicit_sampling = part == TrustPart::Mcp && value.get("allow_sampling").is_some();
    let direct_resource = group.tools.contains(RESOURCE_TOOL);
    let active: BTreeMap<_, _> = enabled_servers(&config.mcp)
        .filter(|(name, _)| group.servers.contains(name.as_str()))
        .collect();
    let mut server_policy: BTreeMap<_, _> = group
        .servers
        .iter()
        .map(|id| (*id, rules.mcp_action(id)))
        .collect();
    let login: BTreeMap<_, _> = config
        .mcp
        .servers
        .iter()
        .filter_map(|(id, spec)| {
            let own =
                part == TrustPart::Mcp && authored_servers.is_some_and(|ids| ids.contains_key(id));
            if !own || !spec.disabled {
                return None;
            }
            Some((id, (spec.url.as_deref()?, &spec.oauth)))
        })
        .collect();
    let scope_has_resources = direct_resource
        || !active.is_empty()
        || part == TrustPart::Permissions && authored_servers.is_some();
    let policies = authored_servers.filter(|_| part == TrustPart::Permissions);
    let wildcard = policies.is_some_and(|ids| ids.contains_key(ANY_SERVER));
    let list_action = direct_resource || part == TrustPart::Mcp && !active.is_empty() || wildcard;
    let available = !native.disabled.contains(RESOURCE_TOOL);
    // The gate uses the requested server name even when it is absent. A
    // literal resource rule combines with each action. An explicit name
    // masks the project wildcard regardless of its own action.
    if available && direct_resource {
        let fallback = rules.mcp_action(ANY_SERVER);
        server_policy.extend(
            rules.mcp.iter().filter_map(|(name, &action)| {
                (action != fallback).then_some((name.as_str(), action))
            }),
        );
    }
    let masked_names = (available && wildcard).then(|| {
        rules
            .mcp
            .keys()
            .map(String::as_str)
            .filter(|&key| key != ANY_SERVER)
            .collect::<Vec<_>>()
    });
    // A named lookup can also list peers when its server has no resources.
    // Preflight knows which servers are enabled, not their live capabilities.
    let list_peers = policies.is_some_and(|ids| {
        ids.keys().any(|id| {
            id == ANY_SERVER
                || rules.mcp_action(id) != kage_core::permissions::PermissionAction::Deny
        })
    });
    let sampling = (explicit_sampling || !active.is_empty()).then_some(config.mcp.allow_sampling);
    let host = (sampling == Some(true)).then(|| configured_default(trusted).ok());
    (
        active,
        server_policy,
        masked_names,
        login,
        resources(native, scope_has_resources, list_action, list_peers),
        sampling,
        host,
    )
}

/// Tool knobs for a known dormant real name are not live merely
/// because the receipt contains its prefix family.
fn live_member(native: &Routes<'_>, name: &str) -> bool {
    native.eligible_real(name) || native.uncertain_media(name)
}

type EndpointRows<'a> = BTreeMap<&'a str, Option<[u8; 32]>>;

fn tool_rows<'a>(
    native: &Routes<'_>,
    group: &Members<'a>,
    settings: &Fields,
) -> Result<(Fields, EndpointRows<'a>), Error> {
    let config = native.config;
    let mut tools = Fields::new();
    let mut endpoints = BTreeMap::new();
    for &name in &group.tools {
        if !live_member(native, name) {
            let inactive_namespace = group.servers.iter().any(|id| mcp_suffix(id, name))
                && !native.server_names().any(|id| mcp_suffix(id, name));
            if !inactive_namespace && native.disabled.contains(name) {
                tools.insert(name.to_owned(), serde_json::json!({"enabled":false}));
            }
            continue;
        }
        if let Some(tool) = media(config, name) {
            endpoints.insert(name, media_provider(tool, &config.providers).ok().flatten());
        }
        tools.insert(
            name.to_owned(),
            tool_settings(config, name, settings.get(name))?,
        );
    }
    Ok((tools, endpoints))
}

/// Typed configured inputs for one real tool, shared by material and the
/// narrow affected-target check. No name lookup or route selection here.
pub(super) fn tool_settings(
    config: &Config,
    name: &str,
    setting: Option<&Value>,
) -> Result<Value, Error> {
    let row = if name == "web_search" {
        web_search_settings(config)?
    } else {
        setting.cloned()
    };
    // A present default row records positive live membership.
    let mut row = row.unwrap_or_else(|| Value::Object(Fields::new()));
    if let Some(tool) = media(config, name) {
        if let Some(table) = row.as_object_mut() {
            let voice = (name == engine::GENERATE_SPEECH_TOOL)
                .then(|| engine::media_tool::speech_voice(&config.tools.generate_speech))
                .flatten();
            let _ = media_settings(table, tool, voice);
        }
    } else if config.tools.other.contains_key(name)
        && let Some(table) = row.as_object_mut()
        && table.get("enabled").and_then(Value::as_bool) == Some(true)
    {
        table.remove("enabled");
    }
    Ok(row)
}
