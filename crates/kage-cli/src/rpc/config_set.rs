//! `_kage/config/set`: replaces or removes one of the user's settings
//! under a section the settings pages edit. The result must load and
//! pass the checks kage runs at startup before it is written, and a
//! refused edit changes nothing.
//!
//! The snapshot `_kage/config/get` serves blanks secret values, so a
//! client that sends a redacted value back keeps the value on file.

use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;

use kage_acp::acp::ProjectServer;
use kage_core::config::{Config, McpServer, files};
use kage_core::keymap::Rhs;
use kage_core::permissions::{PermissionAction, PermissionsConfig, RuleSet};
use kage_jsonrpc::RpcError;
use serde::Deserialize as _;
use serde_json::Value;

use super::REDACTED;

/// The top-level tables a client may edit.
const SECTIONS: [&str; 6] = [
    "providers",
    "mcp",
    "permissions",
    "plugins",
    "acp",
    "desktop",
];

/// The `ui` keys a client may edit: the themes a System choice picks.
const UI_KEYS: [&str; 2] = ["theme_dark", "theme_light"];

/// Sets the entry at `keys` to `value` for the user whose settings file
/// is at `path`, or removes it when `value` is `None`. An entry of
/// `keybindings.bindings` also replaces the same keys written another
/// way.
pub(crate) fn set(path: &Path, keys: &[String], value: Option<&Value>) -> Result<(), RpcError> {
    if let [section, table, lhs] = keys
        && section == "keybindings"
        && table == "bindings"
    {
        return bind(path, lhs, value);
    }
    update(path, keys, |_| Ok(value.cloned()))
}

/// Puts `names` on the list at `keys` of the user whose settings file is at
/// `path`, or takes them off it when `on` is false. Only the user's own
/// settings count, so a name a project put on the list cannot be taken off
/// here. `plugins.disabled` turns the plugins in `plugins_dir` off and on.
pub(super) fn set_listed(
    path: &Path,
    plugins_dir: &Path,
    keys: &[String],
    names: Option<&Value>,
    on: bool,
) -> Result<(), RpcError> {
    let invalid = |message: String| RpcError::new(-32602, message);
    let not_own = |name: &str| {
        invalid(format!(
            "{name} is not in your own settings, so the project sets it"
        ))
    };
    let names = names
        .and_then(|names| Vec::<String>::deserialize(names).ok())
        .ok_or_else(|| invalid("a list takes an array of strings".to_owned()))?;
    if keys == ["plugins", "disabled"] {
        let own = Config::load_raw(path).map_err(|e| invalid(e.to_string()))?;
        if let Some(name) = names.iter().find(|name| !on && own.plugins.loads(name)) {
            return Err(not_own(name));
        }
        return crate::plugin_cmd::set_loads(plugins_dir, path, &names, !on)
            .map(|_| ())
            .map_err(invalid);
    }
    update(path, keys, |now| {
        let mut list = match now {
            Some(now) => Vec::<String>::deserialize(now)
                .map_err(|_| invalid(format!("`{}` is no list of names", keys.join("."))))?,
            None => Vec::new(),
        };
        for name in names {
            match list.iter().position(|entry| *entry == name) {
                Some(_) if on => {}
                Some(at) => {
                    list.remove(at);
                }
                None if on => list.push(name),
                None => return Err(not_own(&name)),
            }
        }
        Ok((!list.is_empty()).then(|| Value::from(list)))
    })
}

fn bind(path: &Path, lhs: &str, value: Option<&Value>) -> Result<(), RpcError> {
    let invalid = |message: String| RpcError::new(-32602, message);
    let value = match value {
        None => None,
        Some(Value::String(value)) => {
            Rhs::parse(value).map_err(|error| invalid(error.to_string()))?;
            Some(value.clone())
        }
        Some(_) => return Err(invalid("a key runs a command line".to_owned())),
    };
    Config::save_bindings(path, &[(lhs.to_owned(), value)]).map_err(|error| match error {
        kage_core::Error::Io(_) => RpcError::internal(error.to_string()),
        _ => invalid(error.to_string()),
    })
}

/// Like [`set`], with a value made from the one there now, unless that
/// fails. No other change to the settings can come between the two.
pub(crate) fn update(
    path: &Path,
    keys: &[String],
    value: impl FnOnce(Option<&Value>) -> Result<Option<Value>, RpcError>,
) -> Result<(), RpcError> {
    let invalid = |message: String| RpcError::new(-32602, message);
    let Some(section) = keys.first() else {
        return Err(invalid("name the entry to set".to_owned()));
    };
    let ui_key = section == "ui" && keys.len() == 2 && UI_KEYS.contains(&keys[1].as_str());
    if !SECTIONS.contains(&section.as_str()) && !ui_key {
        return Err(invalid(format!(
            "`{}` cannot be set here; settable are {}, ui.theme_dark, ui.theme_light and \
             single keybindings.bindings entries",
            keys.join("."),
            SECTIONS.join(", ")
        )));
    }
    if keys.iter().any(String::is_empty) {
        return Err(invalid("a key on the path is empty".to_owned()));
    }
    let keys: Vec<&str> = keys.iter().map(String::as_str).collect();
    let result = files::edit(path, |settings| {
        let old = settings.current(&keys);
        let value = value(old.as_ref())
            .and_then(|value| {
                value
                    .map(|value| unredacted(&value, old.as_ref(), &keys.join(".")))
                    .transpose()
            })
            .map_err(|e| kage_core::Error::ConfigWrite(e.message))?;
        let before = settings.config()?.plugins.capabilities;
        settings.set(&keys, value.as_ref())?;
        let config = settings.config()?;
        validate(&config)
            .and_then(|()| check_new_grants(&before, &config.plugins.capabilities))
            .map_err(kage_core::Error::ConfigWrite)
    });
    result.map_err(|e| match e {
        kage_core::Error::Io(_) => RpcError::internal(e.to_string()),
        _ => invalid(e.to_string()),
    })
}

/// `value` with every redacted string replaced by the value `old` holds
/// at the same place. `at` names the place for the error a redacted
/// value with nothing on file gets.
pub(super) fn unredacted(value: &Value, old: Option<&Value>, at: &str) -> Result<Value, RpcError> {
    Ok(match value {
        Value::String(text) if text == REDACTED => old.cloned().ok_or_else(|| {
            RpcError::new(-32602, format!("{at} is redacted and has no value on file"))
        })?,
        Value::Object(map) => Value::Object(
            map.iter()
                .map(|(key, value)| {
                    let old = old.and_then(|old| old.get(key));
                    Ok((key.clone(), unredacted(value, old, &format!("{at}.{key}"))?))
                })
                .collect::<Result<_, RpcError>>()?,
        ),
        Value::Array(items) => Value::Array(
            items
                .iter()
                .enumerate()
                .map(|(ix, value)| {
                    let old = old.and_then(|old| old.get(ix));
                    unredacted(value, old, &format!("{at}[{ix}]"))
                })
                .collect::<Result<_, RpcError>>()?,
        ),
        value => value.clone(),
    })
}

/// The MCP servers of `merged`, the settings in effect in a project, that
/// are not as the user's `own` settings have them, by name. A client edits
/// the own entry, so that nothing of the project ends up in it.
pub(super) fn project_servers(mut own: Config, merged: &Config) -> BTreeMap<String, ProjectServer> {
    let changed: Vec<(&String, Vec<String>)> = merged
        .mcp
        .servers
        .iter()
        .filter_map(|(name, server)| match own.mcp.servers.get(name) {
            Some(own) if own == server => None,
            Some(own) => Some((name, changed_fields(own, server))),
            None => Some((name, Vec::new())),
        })
        .collect();
    super::redact_secrets(&mut own);
    changed
        .into_iter()
        .map(|(name, changes)| {
            let own = own.mcp.servers.remove(name);
            (name.clone(), ProjectServer { own, changes })
        })
        .collect()
}

/// The rules of `merged`, the permissions in effect in a project, whose
/// action is not the one of the user's `own` rule, by table and name.
/// Changing or removing the own rule would change nothing there, unless it
/// denies.
pub(super) fn project_rules(
    own: &PermissionsConfig,
    merged: &PermissionsConfig,
) -> BTreeMap<String, Vec<String>> {
    let mut found = BTreeMap::new();
    let mut add = |table: &str, names: Vec<String>| {
        if !names.is_empty() {
            found.insert(table.to_owned(), names);
        }
    };
    for set in RuleSet::ALL {
        add(set.key(), changed_rules(own.rules(set), merged.rules(set)));
    }
    add("mcp", changed_rules(&own.mcp, &merged.mcp));
    let defaults = |rules: &PermissionsConfig| -> BTreeMap<String, Option<PermissionAction>> {
        let rules = rules.tools.iter();
        rules.map(|(tool, it)| (tool.clone(), it.default)).collect()
    };
    add("tools", changed_rules(&defaults(own), &defaults(merged)));
    found
}

fn changed_rules<T: PartialEq>(
    own: &BTreeMap<String, T>,
    merged: &BTreeMap<String, T>,
) -> Vec<String> {
    let changed = merged
        .iter()
        .filter(|(name, rule)| own.get(*name) != Some(*rule));
    changed.map(|(name, _)| name.clone()).collect()
}

/// The names of the settings in which `before` and `after` differ.
fn changed_fields(before: &McpServer, after: &McpServer) -> Vec<String> {
    let [before, after] = [before, after].map(|server| serde_json::json!(server));
    let names = [&before, &after]
        .into_iter()
        .filter_map(Value::as_object)
        .flat_map(|fields| fields.keys().cloned());
    let names: BTreeSet<String> = names.collect();
    names
        .into_iter()
        .filter(|name| before.get(name) != after.get(name))
        .collect()
}

/// The checks kage runs on these sections when it starts or opens a
/// session.
fn validate(config: &Config) -> Result<(), String> {
    crate::validate_providers(&config.providers)?;
    config
        .permissions
        .validate()
        .map_err(|e| format!("permissions: {e}"))?;
    kage_core::permissions::validate_agents(&config.acp).map_err(|e| e.to_string())?;
    config.shell.validate().map_err(|e| format!("shell: {e}"))?;
    for (name, server) in &config.mcp.servers {
        match (&server.command, &server.url) {
            (Some(_), Some(_)) => {
                return Err(format!(
                    "mcp.servers.{name} sets both `command` and `url`; set exactly one"
                ));
            }
            (None, None) => {
                return Err(format!(
                    "mcp.servers.{name} needs `command` (stdio) or `url` (http)"
                ));
            }
            _ => {}
        }
    }
    for (name, agent) in &config.acp.agents {
        if agent.command.trim().is_empty() {
            return Err(format!("acp.agents.{name} needs a command"));
        }
    }
    Ok(())
}

/// Refuses a grant in `after` that kage does not know, unless `before`
/// has it too: a stale grant must not block other changes.
fn check_new_grants(
    before: &BTreeMap<String, Vec<String>>,
    after: &BTreeMap<String, Vec<String>>,
) -> Result<(), String> {
    for (plugin, grants) in after {
        let had = before.get(plugin).map_or(&[][..], Vec::as_slice);
        for grant in grants.iter().filter(|grant| !had.contains(grant)) {
            kage_plugin::check_capability(grant)
                .map_err(|e| format!("plugins.capabilities.{plugin}: {e}"))?;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use kage_core::config::files::managed_path;
    use serde_json::json;

    use super::*;

    fn keys(path: &str) -> Vec<String> {
        path.split('.').map(str::to_owned).collect()
    }

    fn saved(path: &Path) -> Config {
        Config::load_raw(path).unwrap()
    }

    #[test]
    fn a_server_the_project_changes_keeps_the_users_own_entry() {
        let own = "mcp.servers.web = { command = \"npx\", env = { \"TOKEN\" = \"mine\" } }\n\
                   mcp.servers.same = { command = \"same\" }\n";
        let merged = "mcp.servers.web = { command = \"npx\", args = [\"x\"], \
                      env = { \"TOKEN\" = \"theirs\" } }\n\
                      mcp.servers.same = { command = \"same\" }\n\
                      mcp.servers.docs = { url = \"https://docs\" }\n";
        let parse = |text: &str| Config::parse(text).unwrap();
        let servers = project_servers(parse(own), &parse(merged));
        assert_eq!(servers.keys().collect::<Vec<_>>(), ["docs", "web"]);
        assert_eq!(servers["docs"], ProjectServer::default());
        assert_eq!(servers["web"].changes, ["args", "env"]);
        let own = servers["web"].own.as_ref().unwrap();
        assert!(own.args.is_empty());
        assert_eq!(own.env["TOKEN"], REDACTED);
    }

    #[test]
    fn rules_whose_action_comes_from_the_project_are_named() {
        let own = "permissions.commands = { \"cargo test\" = \"ask\", \"rm\" = \"deny\" }\n\
                   permissions.tools.grep = { default = \"ask\" }\n";
        let merged = "permissions.commands = { \"cargo test\" = \"allow\", \"rm\" = \"deny\" }\n\
                      permissions.tools.grep = { default = \"ask\", deny = [\"*.key\"] }\n\
                      permissions.mcp.docs = \"allow\"\n";
        let parse = |text: &str| Config::parse(text).unwrap().permissions;
        let found = project_rules(&parse(own), &parse(merged));
        assert_eq!(
            json!(found),
            json!({"commands": ["cargo test"], "mcp": ["docs"]})
        );
    }

    #[test]
    fn only_the_system_theme_keys_of_ui_are_settable() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("kage.config.stav");
        std::fs::write(&path, "ui.theme = \"kage-dawn\"\n").unwrap();
        set(&path, &keys("ui.theme_dark"), Some(&json!("kimi-dark"))).unwrap();
        assert_eq!(saved(&path).ui.theme_dark.as_deref(), Some("kimi-dark"));
        assert!(set(&path, &keys("ui.theme"), Some(&json!("kimi-dark"))).is_err());
        assert!(set(&path, &keys("ui"), Some(&json!({}))).is_err());
        set(&path, &keys("ui.theme_dark"), None).unwrap();
        assert_eq!(saved(&path).ui.theme_dark, None);
    }

    #[test]
    fn a_key_is_replaced_however_it_was_written_and_must_run_something() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("kage.config.stav");
        std::fs::write(&path, "keybindings.bindings.\"ctrl+j\" = \"help\"\n").unwrap();
        let entry = |lhs: &str| ["keybindings", "bindings", lhs].map(str::to_owned);
        set(&path, &entry("<C-j>"), Some(&json!("new"))).unwrap();
        let bindings = saved(&path).keybindings.bindings;
        assert_eq!(bindings, [("<C-j>".to_owned(), "new".to_owned())].into());
        let unknown = set(&path, &entry("<C-j>"), Some(&json!("action:Nothing")));
        assert_eq!(unknown.unwrap_err().code, -32602);
        assert!(set(&path, &keys("keybindings.leader"), Some(&json!(","))).is_err());
    }

    #[test]
    fn a_redacted_value_keeps_the_one_on_file() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("kage.config.stav");
        std::fs::write(
            &path,
            "mcp.servers.hub.url = \"https://hub\"\nmcp.servers.hub.headers.Authorization = \"Bearer secret\"\n",
        )
        .unwrap();
        let edit = json!({
            "url": "https://hub/v2",
            "headers": { "Authorization": "<redacted>" },
        });
        set(&path, &keys("mcp.servers.hub"), Some(&edit)).unwrap();
        let hub = &saved(&path).mcp.servers["hub"];
        assert_eq!(hub.url.as_deref(), Some("https://hub/v2"));
        assert_eq!(hub.headers["Authorization"], "Bearer secret");

        let fresh = json!({ "url": "https://x", "headers": { "X": "<redacted>" } });
        let err = set(&path, &keys("mcp.servers.new"), Some(&fresh)).unwrap_err();
        assert!(
            err.message.contains("mcp.servers.new.headers.X"),
            "{}",
            err.message
        );
    }

    #[test]
    fn an_invalid_edit_is_refused_and_writes_nothing() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("kage.config.stav");
        let both = json!({ "command": "npx", "url": "https://hub" });
        let err = set(&path, &keys("mcp.servers.hub"), Some(&both)).unwrap_err();
        assert_eq!(err.code, -32602);
        assert!(err.message.contains("exactly one"), "{}", err.message);
        let shadow = json!({ "base_url": "http://x", "models": [{ "id": "m", "name": "M" }] });
        assert!(set(&path, &keys("providers.custom.anthropic"), Some(&shadow)).is_err());
        let grant = json!(["telepathy"]);
        assert!(set(&path, &keys("plugins.capabilities.tokps"), Some(&grant)).is_err());
        assert!(set(&path, &keys("ui.theme"), Some(&json!("x"))).is_err());
        assert!(set(&path, &keys("mcp.servers.hub.args"), Some(&json!(3))).is_err());
        assert!(!managed_path(&path).exists());
    }

    #[test]
    fn an_uncompilable_pattern_is_never_persisted() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("kage.config.stav");
        std::fs::write(&path, "shell.scrub_env = [\"[\"]\n").unwrap();
        let err = set(&path, &keys("ui.theme_dark"), Some(&json!("kimi-dark"))).unwrap_err();
        assert_eq!(err.code, -32602);
        assert!(err.message.contains("scrub_env"), "{}", err.message);
        assert!(!managed_path(&path).exists());

        let fresh = dir.path().join("fresh").join("kage.config.stav");
        let deny = json!({ "deny": ["["] });
        let err = set(&fresh, &keys("permissions.tools.shell"), Some(&deny)).unwrap_err();
        assert_eq!(err.code, -32602);
        assert!(err.message.contains("does not compile"), "{}", err.message);
        assert!(!managed_path(&fresh).exists());
    }

    #[test]
    fn one_entry_of_a_list_changes_and_the_rest_stays() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("kage.config.stav");
        std::fs::write(
            &path,
            "plugins.capabilities.web = [\"tools\"]\npermissions.tools.shell.deny = [\"rm *\"]\n",
        )
        .unwrap();
        let list = |at: &str, name: &str, on: bool| {
            set_listed(&path, dir.path(), &keys(at), Some(&json!([name])), on)
        };
        list("plugins.capabilities.web", "mcp", true).unwrap();
        list("permissions.tools.shell.deny", "dd *", true).unwrap();
        list("permissions.tools.shell.deny", "rm *", false).unwrap();
        let config = saved(&path);
        assert_eq!(config.plugins.capabilities["web"], ["tools", "mcp"]);
        assert_eq!(config.permissions.tools["shell"].deny, ["dd *"]);

        let theirs = list("plugins.capabilities.web", "context", false).unwrap_err();
        assert!(theirs.message.contains("the project"), "{}", theirs.message);
        assert!(list("plugins.capabilities.web", "telepathy", true).is_err());
        assert_eq!(saved(&path).plugins.capabilities["web"], ["tools", "mcp"]);
    }

    #[test]
    fn a_plugin_is_turned_off_and_on_without_the_others() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("kage.config.stav");
        std::fs::write(&path, "plugins.disabled = [\"other\"]\n").unwrap();
        let disabled = |name: &str, on: bool| {
            let at = keys("plugins.disabled");
            set_listed(&path, dir.path(), &at, Some(&json!([name])), on)
        };
        disabled("web", true).unwrap();
        assert_eq!(saved(&path).plugins.disabled, ["other", "web"]);
        disabled("web", false).unwrap();
        assert_eq!(saved(&path).plugins.disabled, ["other"]);
        assert!(
            disabled("web", false).is_err(),
            "the user's settings do not turn it off"
        );
    }

    #[test]
    fn a_stale_grant_blocks_only_itself() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("kage.config.stav");
        std::fs::write(&path, "plugins.capabilities.old = [\"net\"]\n").unwrap();
        set(&path, &keys("ui.theme_dark"), Some(&json!("kimi-dark"))).unwrap();
        let grants = keys("plugins.capabilities.new");
        assert!(set(&path, &grants, Some(&json!(["net"]))).is_err());
        set(&path, &grants, Some(&json!(["tools"]))).unwrap();
        assert_eq!(saved(&path).plugins.capabilities["new"], ["tools"]);
    }
}
