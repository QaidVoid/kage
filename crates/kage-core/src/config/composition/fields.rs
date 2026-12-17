//! Close serde's intentionally permissive legacy tables before merging. In
//! particular, a misspelled deny rule must never become an empty allow rule.

use serde::Deserialize;
use serde_json::Value;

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
            | "transcript_on_exit" | "toast_position",
        )
        | ("plugins", "dir" | "registry")
        | ("keybindings", "leader")
        | ("agents", "model" | "thinking")
        | ("shell", "program")
        | ("sessions", "group")
        | ("host", "bind")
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
        ("ui", "mouse")
        | ("host", "share" | "web")
        | ("models", "auto_refresh")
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
        | ("server", "startup_timeout_secs")
        | ("model", "context" | "max_output")
        | ("media" | "speech", "timeout_secs") => integer(value),
        ("loop", "compaction_threshold")
        | ("cost", "input" | "output" | "cache_read" | "cache_write") => value.is_number(),
        ("plugins", "enabled" | "disabled")
        | ("shell", "scrub_env")
        | ("trust", "paths")
        | ("permissions", "extra_dirs")
        | ("rule", "allow" | "deny")
        | ("agent" | "server", "args")
        | ("server", "disabled_tools")
        | ("model", "efforts" | "input" | "produces") => strings(value),
        ("permissions", "tools") => table("rules", value),
        ("rules", _) => table("rule", value),
        ("permissions", "mcp")
        | ("tools", "rename")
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
