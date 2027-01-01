//! Close serde's intentionally permissive legacy tables before merging. In
//! particular, a misspelled deny rule must never become an empty allow rule.

use serde::Deserialize;
use serde_json::{Map, Value};

use super::{Error, Fields, Origin};
use crate::config::{PermissionsConfig, ShellConfig, TrustConfig};

pub(super) fn section(key: &str) -> bool {
    matches!(
        key,
        "provider"
            | "ui"
            | "plugins"
            | "keybindings"
            | "loop"
            | "agents"
            | "acp"
            | "mcp"
            | "providers"
            | "permissions"
            | "shell"
            | "tools"
            | "trust"
            | "host"
            | "sessions"
            | "models"
            | "desktop"
    )
}

pub(super) fn safe_project(key: &str, value: &Value) -> bool {
    match key {
        "provider" | "ui" | "loop" | "agents" => true,
        "plugins" => value
            .as_object()
            .is_some_and(|table| table.keys().all(|key| key == "disabled")),
        _ => false,
    }
}

pub(super) fn check_shape(source: Origin, key: &str, value: &Value) -> Result<(), Error> {
    if !section(key) || !table(key, value) {
        return Err(Error::Unsupported(source));
    }
    Ok(())
}

pub(super) fn check(source: Origin, fields: &Fields) -> Result<(), Error> {
    for (key, value) in fields {
        check_shape(source, key, value)?;
        let valid = match key.as_str() {
            "permissions" => {
                PermissionsConfig::deserialize(value).is_ok_and(|v| v.validate().is_ok())
            }
            "shell" => ShellConfig::deserialize(value).is_ok_and(|v| v.validate().is_ok()),
            "trust" => TrustConfig::deserialize(value).is_ok_and(|v| v.validate().is_ok()),
            _ => true,
        };
        if !valid {
            return Err(Error::Policy(source));
        }
    }
    Ok(())
}

/// A copy of `fields` with every key the whitelist refuses removed,
/// recursively, so a reader of real files composes the rest instead of
/// failing, together with the dotted paths of everything dropped (names
/// only, no values). The keys the typed extraction drops carry no
/// effective value, so their provenance is moot; a table that survives
/// the whitelist but fails a policy validation still fails the resolve.
pub(super) fn admitted(fields: &Fields) -> (Fields, Vec<String>) {
    let mut dropped = Vec::new();
    let mut out = Map::new();
    for (key, value) in fields {
        if section(key)
            && let Some(table) = value.as_object()
        {
            let mut prefix = vec![key.clone()];
            let filtered = filter_table(key, table, &mut prefix, &mut dropped);
            if !filtered.is_empty() {
                out.insert(key.clone(), Value::Object(filtered));
            }
        } else {
            dropped.push(key.clone());
        }
    }
    dropped.sort();
    (out, dropped)
}

/// The value kept under `key` in a table of `kind`, when the check
/// admits it. Nested tables lose their refused entries entry by entry
/// first, so one bad server does not drop the others.
fn keep(
    kind: &str,
    key: &str,
    value: &Value,
    prefix: &mut Vec<String>,
    dropped: &mut Vec<String>,
) -> Option<Value> {
    let filtered = match (kind, key, value) {
        ("tools", _, Value::Object(settings)) if key != "rename" => {
            let fits = |field: &str, value: &Value| {
                tool(
                    key,
                    &Map::from_iter([(field.to_owned(), value.clone())]).into(),
                )
            };
            let kept: Fields = settings
                .iter()
                .filter(|(field, value)| {
                    let fits = fits(field, value);
                    if !fits {
                        dropped.push(join_dotted(&[prefix, &[(*field).clone()][..]].concat()));
                    }
                    fits
                })
                .map(|(field, value)| (field.clone(), value.clone()))
                .collect();
            Some((kept.is_empty() && !settings.is_empty(), Value::Object(kept)))
        }
        ("custom" | "builtin", "models", Value::Array(models)) => {
            let models = models
                .iter()
                .map(|model| match model {
                    Value::Object(model) => {
                        Value::Object(filter_table("model", model, prefix, dropped))
                    }
                    model => model.clone(),
                })
                .collect();
            Some((false, Value::Array(models)))
        }
        _ => None,
    };
    if let Some((empty, kept)) = filtered {
        if !empty && !allowed(kind, key, &kept) {
            dropped.push(join_dotted(prefix));
            return None;
        }
        return (!empty).then_some(kept);
    }
    let kept = match (child_kind(kind, key), value.as_object()) {
        (Some(nested), Some(table)) => {
            let filtered = filter_table(nested, table, prefix, dropped);
            if filtered.is_empty() {
                return None;
            }
            Value::Object(filtered)
        }
        _ => value.clone(),
    };
    if allowed(kind, key, &kept) {
        Some(kept)
    } else {
        dropped.push(join_dotted(prefix));
        None
    }
}

fn filter_table(
    kind: &str,
    table: &Fields,
    prefix: &mut Vec<String>,
    dropped: &mut Vec<String>,
) -> Fields {
    table
        .iter()
        .filter_map(|(key, value)| {
            prefix.push(key.clone());
            let kept = keep(kind, key, value, prefix, dropped);
            prefix.pop();
            kept.map(|kept| (key.clone(), kept))
        })
        .collect()
}

/// The dotted form of a key path, as [`crate::config::files`] spells it.
fn join_dotted(prefix: &[String]) -> String {
    prefix.join(".")
}

/// The kind the check applies to the entries of `key` in a table of
/// `kind`, mirroring the nesting in [`allowed`].
fn child_kind(kind: &str, key: &str) -> Option<&'static str> {
    match (kind, key) {
        ("permissions", "tools") => Some("rules"),
        ("permissions", "mcp" | "commands" | "edit" | "read" | "hosts")
        | ("keybindings", "bindings")
        | ("tools", "rename")
        | ("models", "instructions")
        | ("agent" | "server", "env")
        | ("server" | "builtin" | "custom" | "media" | "speech", "headers") => Some("strings"),
        ("agent", "permissions") => Some("agent_rules"),
        ("agent_rules", _) => Some("agent_rule"),
        ("rules", _) => Some("rule"),
        ("mcp", "servers") => Some("servers"),
        ("servers", _) => Some("server"),
        ("server", "oauth") => Some("oauth"),
        ("acp", "agents") => Some("agents_map"),
        ("agents_map", _) => Some("agent"),
        ("providers", "custom") => Some("custom_map"),
        ("custom_map", _) => Some("custom"),
        ("providers", _) => Some("builtin"),
        ("plugins", "capabilities") => Some("grants"),
        ("trust", "parts") => Some("parts"),
        ("model", "cost") => Some("cost"),
        _ => None,
    }
}

fn table(kind: &str, value: &Value) -> bool {
    value
        .as_object()
        .is_some_and(|fields| fields.iter().all(|(key, value)| allowed(kind, key, value)))
}

fn strings(value: &Value) -> bool {
    value
        .as_array()
        .is_some_and(|a| a.iter().all(Value::is_string))
}

fn integer(value: &Value) -> bool {
    value.is_i64() || value.is_u64()
}

fn allowed(kind: &str, key: &str, value: &Value) -> bool {
    match (kind, key) {
        ("provider", "default_model")
        | (
            "ui",
            "theme" | "theme_dark" | "theme_light" | "editor" | "thinking_level"
            | "transcript_on_exit",
        )
        | ("plugins", "dir" | "registry")
        | ("keybindings", "leader")
        | ("agents", "model" | "thinking")
        | ("shell", "program")
        | ("sessions", "group" | "title_instructions")
        | ("host", "bind")
        | ("permissions", "mode")
        | ("desktop", "theme" | "channel")
        | ("strings", _)
        | ("rule", "default")
        | ("agent" | "server", "command")
        | ("server", "url")
        | ("oauth", "client_id" | "scope")
        | ("custom", "kind" | "display_name" | "models_url")
        | ("builtin" | "custom", "base_url" | "api_key_env")
        | ("model", "name" | "id" | "interleaved")
        | ("media" | "speech", "description" | "provider" | "base_url" | "api_key_env" | "model")
        | ("speech", "voice") => value.is_string(),
        ("ui", "mouse" | "motion")
        | ("host", "share" | "web")
        | ("models", "auto_refresh")
        | ("sessions", "checkpoints")
        | (
            "desktop",
            "enter_sends" | "group_by_project" | "confirm_swarm" | "constellation"
            | "context_gauge" | "timeline" | "smooth_stream" | "vim",
        )
        | ("mcp", "allow_sampling")
        | ("server", "disabled")
        | ("custom", "tool_use" | "thinking" | "caching" | "input_includes_cache")
        | ("builtin", "image_generation")
        | ("model", "reasoning")
        | ("media" | "speech", "enabled") => value.is_boolean(),
        ("ui", "input_min_lines" | "input_max_lines")
        | ("keybindings", "timeoutlen")
        | ("loop", "compaction_reserve_tokens" | "max_provider_retries")
        | (
            "agents",
            "max_depth" | "max_running" | "swarm_max_items" | "swarm_timeout_ms" | "max_turns"
            | "timeout" | "budget",
        )
        | ("host", "idle_timeout_secs" | "port")
        | ("models", "refresh_interval_hours")
        | ("sessions", "title_max_chars")
        | ("server", "startup_timeout_secs")
        | ("model", "context" | "max_output")
        | ("tools", "max_output_bytes" | "max_output_lines")
        | ("media" | "speech", "timeout_secs") => integer(value),
        ("loop", "compaction_threshold")
        | ("cost", "input" | "output" | "cache_read" | "cache_write") => value.is_number(),
        ("plugins", "enabled" | "disabled")
        | ("grants", _)
        | ("shell", "scrub_env")
        | ("trust", "paths")
        | ("rule" | "agent_rule", "allow" | "deny")
        | ("agent" | "server", "args")
        | ("server", "disabled_tools")
        | ("model", "efforts" | "input" | "produces") => strings(value),
        ("plugins", "capabilities") => table("grants", value),
        ("permissions", "tools") => table("rules", value),
        ("rules", _) => table("rule", value),
        ("agent", "permissions") => table("agent_rules", value),
        ("agent_rules", _) => table("agent_rule", value),
        ("permissions", "mcp" | "commands" | "edit" | "read" | "hosts")
        | ("keybindings", "bindings")
        | ("tools", "rename")
        | ("models", "instructions")
        | ("agent" | "server", "env")
        | ("server" | "builtin" | "custom" | "media" | "speech", "headers") => {
            table("strings", value)
        }
        ("trust", "parts") => table("parts", value),
        ("parts", _) => value.as_array().is_some_and(|parts| {
            parts
                .iter()
                .all(|part| part.is_string() && part != "plugins")
        }),
        ("acp", "agents") => table("agents_map", value),
        ("agents_map", _) => table("agent", value),
        ("mcp", "servers") => table("servers", value),
        ("servers", _) => table("server", value),
        ("server", "oauth") => table("oauth", value),
        ("providers", "custom") => table("custom_map", value),
        ("custom_map", _) => table("custom", value),
        ("providers", _) => table("builtin", value),
        ("custom" | "builtin", "models") => value
            .as_array()
            .is_some_and(|m| m.iter().all(|model| table("model", model))),
        ("model", "cost") => table("cost", value),
        ("tools", _) => tool(key, value),
        _ => false,
    }
}

fn tool(key: &str, value: &Value) -> bool {
    let kind = match key {
        "generate_speech" => return table("speech", value),
        "generate_image" | "edit_image" | "generate_music" => return table("media", value),
        _ => key,
    };
    value.as_object().is_some_and(|table| {
        table
            .iter()
            .all(|(field, value)| match (kind, field.as_str()) {
                (_, "enabled") => value.is_boolean(),
                (_, "description") | ("web_search", "engine" | "url" | "api_key_env") => {
                    value.is_string()
                }
                ("read" | "edit" | "web_fetch", "max_bytes")
                | ("grep", "max_matches" | "max_line_chars")
                | ("find" | "ls", "max_entries")
                | ("shell", "timeout_ms" | "max_output_bytes")
                | ("web_fetch", "max_bytes_limit" | "timeout_ms" | "max_redirects")
                | ("web_search", "timeout_ms" | "count" | "max_count") => integer(value),
                _ => false,
            })
    })
}
