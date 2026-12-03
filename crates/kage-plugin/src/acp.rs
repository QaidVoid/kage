//! `kage.acp.add_agent` / `kage.on_acp_permission`: declarative ACP
//! client config from plugins, plus a pure-policy permission hook.
//!
//! `kage.acp.add_agent({...})` mirrors `[acp.agents.<name>]` in
//! `config.toml` so a plugin can declare upstream ACP agents at
//! runtime (the `nvim-lspconfig` analogy: plugins *configure*, core
//! spawns). `kage.on_acp_permission(fn)` registers ONE synchronous
//! decision callback the host consults when an upstream agent asks to
//! run a tool. It must return a boolean and must NOT open a dialog
//! (no coroutine suspend): it is policy, not UI. No handler, or a
//! non-boolean / erroring handler, denies - kage never auto-approves
//! an upstream agent's tools.
//!
//! Declaring an agent names a command the host will spawn, and the
//! permission callback approves the tools an upstream agent runs, so
//! both require the `exec` capability. The trusted user environment
//! holds it without asking.

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};

use kage_core::config::AcpAgent;
use kage_core::sync::lock;
use mlua::{Lua, Table, Value};

use crate::api::json_to_lua;
use crate::capabilities::{self, Capability, CapabilityRegistry, Ceilings, CurrentPlugin};
use crate::error::PluginError;

/// Shared map of plugin-declared ACP agents. The host merges these
/// with `[acp.agents.*]` from config.
pub type SharedAcpAgents = Arc<Mutex<BTreeMap<String, AcpAgent>>>;

/// Plugin that declared each ACP agent name, for conflict diagnostics.
pub(crate) type SharedAcpOwners = Arc<Mutex<BTreeMap<String, String>>>;

/// Construct an empty plugin-agent map.
#[must_use]
pub fn shared_acp_agents() -> SharedAcpAgents {
    Arc::new(Mutex::new(BTreeMap::new()))
}

/// Construct an empty agent-owner map.
pub(crate) fn shared_acp_owners() -> SharedAcpOwners {
    Arc::new(Mutex::new(BTreeMap::new()))
}

/// Registry key holding the single `on_acp_permission` handler.
const PERMISSION_KEY: &str = "kage.acp.permission_handler";

/// Registry key holding the plugin that stored the permission handler.
const PERMISSION_OWNER_KEY: &str = "kage.acp.permission_owner";

/// Install the base `kage.acp` surface: `on_acp_permission`.
///
/// The binding is reachable from every plugin, but it refuses to store
/// a callback for an owner that does not hold `exec` under the grants
/// in force. Checking at call time means a grant revoked by a reload
/// also stops an already-registered plugin from installing a new one.
pub(crate) fn install_acp(
    lua: &Lua,
    current: CurrentPlugin,
    grants: capabilities::Grants,
    ceilings: Ceilings,
) -> Result<(), PluginError> {
    let kage: Table = lua.globals().get("kage")?;
    let acp = lua.create_table()?;
    kage.set("acp", acp)?;
    kage.set(
        "on_acp_permission",
        lua.create_function(move |lua, handler: mlua::Function| {
            let owner = capabilities::current_owner(&current);
            if !capabilities::granted(&grants, owner.as_deref(), Capability::Exec) {
                return Err(mlua::Error::external(
                    "kage.on_acp_permission requires the exec capability",
                ));
            }
            if let Some(plugin) = owner.as_deref()
                && !capabilities::declared(&ceilings, plugin, Capability::Exec)
            {
                return Err(mlua::Error::external(format!(
                    "kage.on_acp_permission: {plugin} does not declare the exec capability \
                     in its plugin.toml"
                )));
            }
            lua.set_named_registry_value(PERMISSION_KEY, handler)?;
            lua.set_named_registry_value(PERMISSION_OWNER_KEY, owner)?;
            Ok(())
        })?,
    )?;
    Ok(())
}

/// Register the `exec`-capability installer that attaches
/// `kage.acp.add_agent` onto a granted plugin's `kage` proxy,
/// shadowing the base `kage.acp` table (whose `on_acp_permission`
/// stays reachable through the shadow's `__index`).
pub(crate) fn register(
    registry: &CapabilityRegistry,
    agents: SharedAcpAgents,
    owners: SharedAcpOwners,
    current: CurrentPlugin,
) {
    let mut reg = lock(registry);
    reg.entry(Capability::Exec)
        .or_default()
        .push(Box::new(move |lua: &Lua, pkage: &Table| {
            let kage: Table = lua.globals().get("kage")?;
            let base: Table = kage.get("acp")?;
            let pacp = lua.create_table()?;
            let mt = lua.create_table()?;
            mt.set("__index", base)?;
            mt.set("__metatable", false)?;
            pacp.set_metatable(Some(mt))?;
            pacp.set(
                "add_agent",
                add_agent_fn(
                    lua,
                    Arc::clone(&agents),
                    Arc::clone(&owners),
                    Arc::clone(&current),
                )?,
            )?;
            pkage.set("acp", pacp)?;
            Ok(())
        }));
}

fn add_agent_fn(
    lua: &Lua,
    agents: SharedAcpAgents,
    owners: SharedAcpOwners,
    current: CurrentPlugin,
) -> mlua::Result<mlua::Function> {
    lua.create_function(move |_lua, spec: Table| {
        let launch = crate::launch::parse_launch("kage.acp.add_agent", &spec)?;
        let owner = capabilities::current_owner(&current);
        let mut map = agents
            .lock()
            .map_err(|_| mlua::Error::external("plugin acp agents map poisoned"))?;
        let theirs = map.contains_key(&launch.name)
            && lock(&owners).get(&launch.name).map(String::as_str) != owner.as_deref();
        if !capabilities::is_trusted(owner.as_deref()) && theirs {
            let existing = lock(&owners)
                .get(&launch.name)
                .cloned()
                .unwrap_or_else(|| "another plugin".to_owned());
            let current = owner.as_deref().unwrap_or("the host");
            return Err(mlua::Error::external(format!(
                "kage.acp.add_agent: agent `{}` is already declared by {existing}, \
                 cannot also be declared by {current}",
                launch.name
            )));
        }
        map.insert(
            launch.name.clone(),
            AcpAgent {
                command: launch.command,
                args: launch.args,
                env: launch.env,
            },
        );
        lock(&owners).insert(launch.name, owner.unwrap_or_else(|| "the host".to_owned()));
        Ok(())
    })
}

/// The plugin or reserved environment that stored the permission
/// handler, or `None` when nothing vouched for it.
pub(crate) fn permission_owner(lua: &Lua) -> Option<String> {
    lua.named_registry_value::<Option<String>>(PERMISSION_OWNER_KEY)
        .ok()
        .flatten()
}

/// Consult the registered permission handler.
///
/// `Some(true)` = allow, `Some(false)` = explicit deny, `None` = no
/// handler registered or its owner no longer holds `exec` (the host
/// applies its own default, which is deny). A handler that errors or
/// returns a non-boolean denies.
#[must_use]
pub(crate) fn decide(
    lua: &Lua,
    current: &CurrentPlugin,
    grants: &capabilities::Grants,
    payload: &serde_json::Value,
) -> Option<bool> {
    let handler: mlua::Function = lua.named_registry_value(PERMISSION_KEY).ok()?;
    let owner = permission_owner(lua);
    if !capabilities::granted(grants, owner.as_deref(), Capability::Exec) {
        return None;
    }
    let arg = json_to_lua(lua, payload).ok()?;
    crate::capabilities::scoped(current, owner.as_deref(), || {
        match handler.call::<Value>(arg) {
            Ok(Value::Boolean(b)) => Some(b),
            Ok(_) | Err(_) => Some(false),
        }
    })
}

/// The `on_acp_permission` handler and its owner at one point in time.
pub(crate) struct PermissionSnapshot {
    handler: Option<mlua::Function>,
    owner: Option<String>,
}

/// Copy the current `on_acp_permission` handler, so a failed plugin
/// load can put back the one an earlier plugin installed.
///
/// # Errors
///
/// Returns [`PluginError`] if the registry value cannot be read.
pub(crate) fn snapshot_permission(lua: &Lua) -> Result<PermissionSnapshot, PluginError> {
    Ok(PermissionSnapshot {
        handler: lua.named_registry_value(PERMISSION_KEY)?,
        owner: lua.named_registry_value(PERMISSION_OWNER_KEY)?,
    })
}

/// Put back a handler copied by [`snapshot_permission`].
///
/// # Errors
///
/// Returns [`PluginError`] if the registry value cannot be written.
pub(crate) fn restore_permission(
    lua: &Lua,
    snapshot: PermissionSnapshot,
) -> Result<(), PluginError> {
    lua.set_named_registry_value(PERMISSION_KEY, snapshot.handler)?;
    lua.set_named_registry_value(PERMISSION_OWNER_KEY, snapshot.owner)?;
    Ok(())
}

/// Drop the registered `on_acp_permission` handler so a stale
/// plugin's policy callback cannot survive a hot reload.
///
/// # Errors
///
/// Returns [`PluginError`] if the registry value cannot be written.
pub(crate) fn clear_permission_handler(lua: &Lua) -> Result<(), PluginError> {
    lua.set_named_registry_value(PERMISSION_KEY, Value::Nil)?;
    lua.set_named_registry_value(PERMISSION_OWNER_KEY, Value::Nil)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn lua_with_kage() -> Lua {
        let lua = Lua::new();
        lua.globals()
            .set("kage", lua.create_table().unwrap())
            .unwrap();
        lua
    }

    fn test_slot() -> CurrentPlugin {
        Arc::default()
    }

    fn exec_grants() -> crate::capabilities::Grants {
        let mut map = std::collections::HashMap::new();
        map.insert("p".to_owned(), [Capability::Exec].into_iter().collect());
        Arc::new(Mutex::new(map))
    }

    fn granted_slot() -> CurrentPlugin {
        Arc::new(Mutex::new(Some("p".to_owned())))
    }

    /// Install the base surface and run the `exec` installer against
    /// the global `kage` table, which stands in for a granted
    /// plugin's proxy.
    fn install_for_test(lua: &Lua, agents: &SharedAcpAgents) {
        install_acp(lua, granted_slot(), exec_grants(), Ceilings::default()).unwrap();
        let registry = crate::capabilities::capability_registry();
        register(
            &registry,
            Arc::clone(agents),
            shared_acp_owners(),
            granted_slot(),
        );
        let kage: Table = lua.globals().get("kage").unwrap();
        for installer in registry
            .lock()
            .unwrap()
            .get(&Capability::Exec)
            .expect("exec installer registered")
        {
            installer(lua, &kage).unwrap();
        }
    }

    #[test]
    fn add_agent_records_into_shared_map() {
        let lua = lua_with_kage();
        let agents = shared_acp_agents();
        install_for_test(&lua, &agents);
        lua.load(
            r#"kage.acp.add_agent({
                name = "claude-code",
                command = "npx",
                args = { "-y", "@zed-industries/claude-code-acp" },
                env = { ANTHROPIC_API_KEY = "k" },
            })"#,
        )
        .exec()
        .unwrap();
        let map = agents.lock().unwrap();
        let a = map.get("claude-code").expect("agent recorded");
        assert_eq!(a.command, "npx");
        assert_eq!(a.args, ["-y", "@zed-industries/claude-code-acp"]);
        assert_eq!(
            a.env.get("ANTHROPIC_API_KEY").map(String::as_str),
            Some("k")
        );
    }

    #[test]
    fn add_agent_rejects_missing_command() {
        let lua = lua_with_kage();
        install_for_test(&lua, &shared_acp_agents());
        assert!(
            lua.load(r#"kage.acp.add_agent({ name = "x" })"#)
                .exec()
                .is_err()
        );
    }

    #[test]
    fn add_agent_stays_off_base_surface() {
        let lua = lua_with_kage();
        install_acp(&lua, test_slot(), exec_grants(), Ceilings::default()).unwrap();
        let absent: bool = lua.load("return kage.acp.add_agent == nil").eval().unwrap();
        assert!(absent, "add_agent must not resolve without the grant");
    }

    #[test]
    fn an_ungranted_owner_cannot_install_a_permission_handler() {
        let lua = lua_with_kage();
        let slot = test_slot();
        install_acp(&lua, Arc::clone(&slot), exec_grants(), Ceilings::default()).unwrap();
        let err = lua
            .load("kage.on_acp_permission(function() return true end)")
            .exec()
            .unwrap_err();
        assert!(err.to_string().contains("exec capability"), "{err}");
        assert_eq!(
            decide(&lua, &slot, &exec_grants(), &serde_json::json!({})),
            None
        );
    }

    #[test]
    fn a_package_cannot_install_a_permission_handler_it_did_not_declare() {
        let lua = lua_with_kage();
        let slot = granted_slot();
        let ceilings: Ceilings = Arc::new(Mutex::new(std::collections::HashMap::from([(
            "p".to_owned(),
            std::collections::HashSet::new(),
        )])));
        install_acp(&lua, slot, exec_grants(), ceilings).unwrap();
        let err = lua
            .load("kage.on_acp_permission(function() return true end)")
            .exec()
            .unwrap_err();
        assert!(err.to_string().contains("does not declare"), "{err}");
    }

    #[test]
    fn an_ungranted_owner_cannot_replace_a_granted_policy() {
        let lua = lua_with_kage();
        let slot = granted_slot();
        install_acp(&lua, Arc::clone(&slot), exec_grants(), Ceilings::default()).unwrap();
        lua.load("kage.on_acp_permission(function() return true end)")
            .exec()
            .unwrap();
        *slot.lock().unwrap() = Some("other".to_owned());
        assert!(
            lua.load("kage.on_acp_permission(function() return false end)")
                .exec()
                .is_err()
        );
        assert_eq!(
            decide(&lua, &slot, &exec_grants(), &serde_json::json!({})),
            Some(true),
            "the authorized policy survives the rejected overwrite"
        );
    }

    #[test]
    fn permission_handler_allow_deny_and_absent() {
        let lua = lua_with_kage();
        let slot = granted_slot();
        install_acp(&lua, Arc::clone(&slot), exec_grants(), Ceilings::default()).unwrap();
        let payload = serde_json::json!({"tool": "shell"});

        assert_eq!(
            decide(&lua, &slot, &exec_grants(), &payload),
            None,
            "no handler => None"
        );

        lua.load("kage.on_acp_permission(function(req) return req.tool == 'shell' end)")
            .exec()
            .unwrap();
        assert_eq!(decide(&lua, &slot, &exec_grants(), &payload), Some(true));
        assert_eq!(
            decide(
                &lua,
                &slot,
                &exec_grants(),
                &serde_json::json!({"tool": "rm"})
            ),
            Some(false)
        );

        lua.load("kage.on_acp_permission(function() return 'nope' end)")
            .exec()
            .unwrap();
        assert_eq!(
            decide(&lua, &slot, &exec_grants(), &payload),
            Some(false),
            "non-bool => deny"
        );

        lua.load("kage.on_acp_permission(function() error('boom') end)")
            .exec()
            .unwrap();
        assert_eq!(
            decide(&lua, &slot, &exec_grants(), &payload),
            Some(false),
            "error => deny"
        );
    }

    #[test]
    fn a_revoked_grant_stops_an_existing_handler() {
        let lua = lua_with_kage();
        let slot = granted_slot();
        install_acp(&lua, Arc::clone(&slot), exec_grants(), Ceilings::default()).unwrap();
        lua.load("kage.on_acp_permission(function() return true end)")
            .exec()
            .unwrap();
        assert_eq!(
            decide(&lua, &slot, &exec_grants(), &serde_json::json!({})),
            Some(true)
        );
        let revoked = Arc::new(Mutex::new(std::collections::HashMap::new()));
        assert_eq!(
            decide(&lua, &slot, &revoked, &serde_json::json!({})),
            None,
            "an ungranted owner cannot approve"
        );
    }

    #[test]
    fn clear_permission_handler_removes_decision() {
        let lua = lua_with_kage();
        let slot = granted_slot();
        install_acp(&lua, Arc::clone(&slot), exec_grants(), Ceilings::default()).unwrap();
        lua.load("kage.on_acp_permission(function() return true end)")
            .exec()
            .unwrap();
        assert_eq!(
            decide(&lua, &slot, &exec_grants(), &serde_json::json!({})),
            Some(true)
        );
        clear_permission_handler(&lua).unwrap();
        assert_eq!(
            decide(&lua, &slot, &exec_grants(), &serde_json::json!({})),
            None
        );
    }
}
