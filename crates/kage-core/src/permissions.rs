//! Tool permission rules (`permissions`): allow / ask / deny.
//!
//! Built-in tools are allowed unless configured otherwise, which
//! preserves the historical auto-approve behavior.
//! A `permissions.tools.<name>` entry opts one tool into rules;
//! within an entry the `deny` patterns are checked first, then the
//! `allow` patterns, and the `default` action applies when neither
//! matches. Patterns are globs matched against the tool's "command
//! line": the `command` string for shell-style tools, otherwise the
//! compact JSON encoding of the whole input.
//!
//! MCP tools (`<server>__<tool>`) are the exception to the allow
//! default: a call to one without a `permissions.tools.<name>` entry
//! resolves through `permissions.mcp`, where unlisted servers ask.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

use crate::config::config_error;

/// One step on the permission ladder.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum PermissionAction {
    /// Run the tool without prompting.
    #[default]
    Allow,
    /// Ask the host for an interactive decision before running.
    Ask,
    /// Refuse the call outright.
    Deny,
}

/// Rules for a single tool (`permissions.tools.<name>`).
#[derive(Clone, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct ToolPermissionRules {
    /// Action when neither `deny` nor `allow` matches. Unset means
    /// `allow`, so an entry can add `deny` patterns without opting
    /// the whole tool into prompts.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub default: Option<PermissionAction>,
    /// Glob patterns; a match runs the tool without prompting.
    pub allow: Vec<String>,
    /// Glob patterns; a match refuses the call.
    pub deny: Vec<String>,
}

/// The kinds of tool an external agent reports, which are the keys of its
/// `permissions`.
pub const AGENT_TOOL_KINDS: [&str; 9] = [
    "read", "edit", "delete", "move", "search", "execute", "think", "fetch", "other",
];

/// What an external agent that acts as a model may do with one kind of
/// tool (`acp.agents.<name>.permissions.<kind>`). A call neither list
/// matches is denied.
#[derive(Clone, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct AgentToolRules {
    /// Glob patterns of the commands, addresses or files it may use.
    pub allow: Vec<String>,
    /// Glob patterns that are refused, whatever `allow` says.
    pub deny: Vec<String>,
}

impl AgentToolRules {
    /// Whether an `allow` pattern matches `subject`.
    #[must_use]
    pub fn allows(&self, subject: &str) -> bool {
        matches_any(&self.allow, subject)
    }

    /// Whether the kind of tool is allowed as a whole, with the pattern
    /// `*`.
    #[must_use]
    pub fn allows_everything(&self) -> bool {
        self.allow.iter().any(|pattern| pattern == "*")
    }

    /// Whether a `deny` pattern matches `subject`.
    #[must_use]
    pub fn denies(&self, subject: &str) -> bool {
        matches_any(&self.deny, subject)
    }
}

/// Refuses rules of external agents that would never apply: an unknown
/// kind of tool, and an empty or broken pattern.
///
/// # Errors
///
/// A [`crate::error::Error`] describing the first problem found.
pub fn validate_agents(acp: &crate::config::AcpConfig) -> Result<(), crate::error::Error> {
    for (name, agent) in &acp.agents {
        for (kind, rules) in &agent.permissions {
            let at = format!("acp.agents.{name}.permissions.{kind}");
            if !AGENT_TOOL_KINDS.contains(&kind.as_str()) {
                return Err(config_error(format!(
                    "{at} is not a kind of tool; the kinds are {}",
                    AGENT_TOOL_KINDS.join(", ")
                )));
            }
            validate_patterns(&at, rules.allow.iter().chain(&rules.deny))?;
        }
    }
    Ok(())
}

/// Refuses an empty or uncompilable glob among the `patterns` of the
/// setting `at`.
pub(crate) fn validate_patterns<'a>(
    at: &str,
    patterns: impl Iterator<Item = &'a String>,
) -> Result<(), crate::error::Error> {
    for pattern in patterns {
        if pattern.is_empty() {
            return Err(config_error(format!("{at} patterns must be non-empty")));
        }
        if let Err(e) = globset::Glob::new(pattern) {
            return Err(config_error(format!(
                "{at} pattern `{pattern}` does not compile: {e}"
            )));
        }
    }
    Ok(())
}

/// The `permissions` table.
#[derive(Clone, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct PermissionsConfig {
    /// Per-tool rules, keyed by literal tool name (`shell`,
    /// `write`, `github__create_issue`, ...). No glob keys in
    /// v1: ordering overlapping patterns deterministically is not
    /// worth the confusion yet.
    pub tools: BTreeMap<String, ToolPermissionRules>,
    /// Action for tools of an MCP server, keyed by server name, when
    /// the tool has no `permissions.tools.<name>` entry. The key
    /// `*` covers every server; an explicit server entry wins over
    /// the wildcard. Servers matching neither ask.
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    pub mcp: BTreeMap<String, PermissionAction>,
    /// Directories outside the working directory that `write` and
    /// `edit` change without asking, as absolute or `~` paths. Secret
    /// files inside them stay refused like anywhere else.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub extra_dirs: Vec<String>,
}

impl PermissionsConfig {
    /// Whether the table carries no tool or MCP rules and no extra
    /// directories.
    #[must_use]
    pub fn is_default(&self) -> bool {
        self.tools.is_empty() && self.mcp.is_empty() && self.extra_dirs.is_empty()
    }

    /// The [`Self::extra_dirs`] that exist, `~` expanded and resolved
    /// through symlinks, so a write is compared against where each
    /// directory really is. A directory that does not exist is skipped.
    #[must_use]
    pub fn extra_roots(&self) -> Vec<std::path::PathBuf> {
        self.extra_dirs
            .iter()
            .filter_map(|dir| {
                crate::fsutil::expand_tilde(std::path::Path::new(dir))
                    .canonicalize()
                    .ok()
            })
            .collect()
    }

    /// The action for a tool of MCP server `server` that has no
    /// per-tool entry: the `permissions.mcp` entry for the server,
    /// else the `*` wildcard, else `ask`.
    #[must_use]
    pub fn mcp_action(&self, server: &str) -> PermissionAction {
        if let Some(action) = self.mcp.get(server) {
            return *action;
        }
        self.mcp.get("*").copied().unwrap_or(PermissionAction::Ask)
    }

    /// Reject structurally broken configuration so `kage` refuses to
    /// start on rules it would silently misapply: empty tool names
    /// and server names, empty or uncompilable glob patterns, and extra
    /// directories that are not absolute or `~` paths.
    ///
    /// # Errors
    ///
    /// A [`crate::error::Error`] describing the first problem found.
    pub fn validate(&self) -> Result<(), crate::error::Error> {
        for dir in &self.extra_dirs {
            if !crate::fsutil::expand_tilde(std::path::Path::new(dir)).is_absolute() {
                return Err(config_error(format!(
                    "permissions.extra_dirs entry `{dir}` must be an absolute or `~` path"
                )));
            }
        }
        if self.mcp.contains_key("") {
            return Err(config_error(
                "permissions.mcp keys must be non-empty server names".to_owned(),
            ));
        }
        for (tool, rules) in &self.tools {
            if tool.is_empty() {
                return Err(config_error(
                    "permissions.tools keys must be non-empty tool names".to_owned(),
                ));
            }
            validate_patterns(
                &format!("permissions.tools.{tool}"),
                rules.allow.iter().chain(&rules.deny),
            )?;
        }
        Ok(())
    }

    /// Evaluate the rules for `tool` against `subject` (see the
    /// module docs for extraction). Tools without an entry are
    /// allowed; otherwise `deny` wins over `allow`, and `default`
    /// applies when neither list matches.
    #[must_use]
    pub fn check(&self, tool: &str, subject: &str) -> PermissionAction {
        let Some(rules) = self.tools.get(tool) else {
            return PermissionAction::Allow;
        };
        if matches_any(&rules.deny, subject) {
            return PermissionAction::Deny;
        }
        if matches_any(&rules.allow, subject) {
            return PermissionAction::Allow;
        }
        rules.default.unwrap_or(PermissionAction::Allow)
    }

    /// Whether the user's own entry for `tool` writes out
    /// `default = "allow"`, as an "always" approval saves it. An entry
    /// that leaves the default unset, such as one that only denies,
    /// does not count.
    #[must_use]
    pub fn allows_by_default(&self, tool: &str) -> bool {
        self.tools
            .get(tool)
            .is_some_and(|rules| rules.default == Some(PermissionAction::Allow))
    }

    /// Evaluate the rules for `tool` on one call's `input`, matching
    /// patterns against [`Self::subject_for_tool`]. A tool other than
    /// `shell` that carries a `command` string is also denied when that
    /// string matches a `deny` pattern, so a shell-like MCP or plugin
    /// tool keeps the deny rules written for its commands. The field
    /// never earns an `allow`, so adding it cannot hide the input a
    /// tool acts on.
    #[must_use]
    pub fn check_input(&self, tool: &str, input: &serde_json::Value) -> PermissionAction {
        if tool != "shell"
            && let Some(rules) = self.tools.get(tool)
            && let Some(command) = input.get("command").and_then(serde_json::Value::as_str)
            && matches_any(&rules.deny, command)
        {
            return PermissionAction::Deny;
        }
        self.check(tool, &Self::subject_for_tool(tool, input))
    }

    /// The string glob patterns match against for one tool input:
    /// the `command` field for the `shell` tool, otherwise the
    /// compact JSON encoding of the whole input, with object keys
    /// sorted so the same input yields the same subject however it
    /// was ordered. Other tools ignore a `command` field they do not
    /// use, so it cannot hide the input they act on.
    #[must_use]
    pub fn subject_for_tool(tool: &str, input: &serde_json::Value) -> String {
        if tool == "shell"
            && let Some(command) = input.get("command").and_then(serde_json::Value::as_str)
        {
            return command.to_owned();
        }
        canonical(input).to_string()
    }

    /// The subject for a `read` call on `path`, matching the canonical
    /// input JSON the read tool is judged on.
    #[must_use]
    pub fn read_subject(path: &str) -> String {
        Self::subject_for_tool("read", &serde_json::json!({ "path": path }))
    }
}

/// Whether any pattern in `patterns` glob-matches `subject`.
fn matches_any(patterns: &[String], subject: &str) -> bool {
    patterns.iter().any(|pattern| matches(pattern, subject))
}

/// Whether the glob `pattern` matches `subject`.
pub(crate) fn matches(pattern: &str, subject: &str) -> bool {
    compiled_glob(pattern).is_some_and(|glob| glob.is_match(subject))
}

/// `value` with every object's keys sorted, so its JSON text does not
/// depend on the order it was built in.
fn canonical(value: &serde_json::Value) -> serde_json::Value {
    use serde_json::Value;
    match value {
        Value::Object(map) => {
            let mut pairs: Vec<_> = map.iter().collect();
            pairs.sort_by(|a, b| a.0.cmp(b.0));
            Value::Object(
                pairs
                    .into_iter()
                    .map(|(key, value)| (key.clone(), canonical(value)))
                    .collect(),
            )
        }
        Value::Array(items) => Value::Array(items.iter().map(canonical).collect()),
        value => value.clone(),
    }
}

/// Process-wide compiled-glob memo. Patterns are few and static for
/// the life of a process, so this turns every `check` compile into a
/// hash lookup. Cleared wholesale past the cap, which only a
/// pathological config churn could hit.
fn compiled_glob(pattern: &str) -> Option<globset::GlobMatcher> {
    use std::collections::HashMap;
    use std::sync::{Mutex, OnceLock};

    static CACHE: OnceLock<Mutex<HashMap<String, Option<globset::GlobMatcher>>>> = OnceLock::new();
    let cache = CACHE.get_or_init(|| Mutex::new(HashMap::new()));
    let mut guard = cache
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    if guard.len() > 1024 {
        guard.clear();
    }
    if let Some(hit) = guard.get(pattern) {
        return hit.clone();
    }
    let compiled = globset::Glob::new(pattern)
        .ok()
        .map(|g| g.compile_matcher());
    guard.insert(pattern.to_owned(), compiled.clone());
    compiled
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rules(default: PermissionAction, allow: &[&str], deny: &[&str]) -> PermissionsConfig {
        PermissionsConfig {
            mcp: BTreeMap::new(),
            tools: [(
                "shell".to_owned(),
                ToolPermissionRules {
                    default: Some(default),
                    allow: allow.iter().map(|s| (*s).to_owned()).collect(),
                    deny: deny.iter().map(|s| (*s).to_owned()).collect(),
                },
            )]
            .into_iter()
            .collect(),
            ..PermissionsConfig::default()
        }
    }

    #[test]
    fn missing_tool_entry_allows() {
        let cfg = PermissionsConfig::default();
        assert_eq!(cfg.check("shell", "rm -rf /"), PermissionAction::Allow);
        assert!(cfg.is_default());
    }

    #[test]
    fn repeated_checks_answer_identically_through_the_glob_cache() {
        let cfg = rules(PermissionAction::Allow, &["git *"], &["git push *"]);
        for _ in 0..3 {
            assert_eq!(
                cfg.check("shell", "git push origin main"),
                PermissionAction::Deny
            );
            assert_eq!(cfg.check("shell", "git status"), PermissionAction::Allow);
            assert_eq!(cfg.check("shell", "hg status"), PermissionAction::Allow);
        }
    }

    #[test]
    fn deny_beats_allow() {
        let cfg = rules(PermissionAction::Allow, &["git *"], &["git push *", "rm *"]);
        assert_eq!(cfg.check("shell", "git status"), PermissionAction::Allow);
        assert_eq!(
            cfg.check("shell", "git push origin"),
            PermissionAction::Deny
        );
        assert_eq!(cfg.check("shell", "rm -rf /tmp/x"), PermissionAction::Deny);
    }

    #[test]
    fn default_applies_when_no_pattern_matches() {
        let cfg = rules(PermissionAction::Ask, &["cargo *"], &[]);
        assert_eq!(cfg.check("shell", "cargo test"), PermissionAction::Allow);
        assert_eq!(cfg.check("shell", "make all"), PermissionAction::Ask);
    }

    #[test]
    fn entry_default_allow_keeps_yolo_for_unmatched() {
        let cfg = rules(PermissionAction::Allow, &[], &["curl *"]);
        assert_eq!(cfg.check("shell", "echo hi"), PermissionAction::Allow);
        assert_eq!(cfg.check("shell", "curl http://x"), PermissionAction::Deny);
    }

    #[test]
    fn rules_are_per_tool() {
        let cfg = rules(PermissionAction::Deny, &[], &[]);
        assert_eq!(cfg.check("shell", "echo hi"), PermissionAction::Deny);
        assert_eq!(cfg.check("write", "{}"), PermissionAction::Allow);
    }

    /// The permissions `text` sets, written without their section.
    fn permissions(text: &str) -> crate::error::Result<PermissionsConfig> {
        let lines = text.lines().map(str::trim).filter(|line| !line.is_empty());
        let settings: Vec<String> = lines.map(|line| format!("permissions.{line}")).collect();
        Ok(crate::config::Config::parse(&settings.join(
            "
",
        ))?
        .permissions)
    }

    #[test]
    fn extra_dirs_must_be_absolute_or_home_paths() {
        let relative: PermissionsConfig = permissions("extra_dirs = [\"notes\"]").unwrap();
        assert!(relative.validate().is_err());
        let absolute = std::env::temp_dir();
        let fine: PermissionsConfig = permissions(&format!(
            "extra_dirs = [\"~/notes\", \"{}\"]",
            absolute.display()
        ))
        .unwrap();
        assert!(fine.validate().is_ok());
        assert!(!fine.is_default());
    }

    #[test]
    fn allows_by_default_needs_a_written_default() {
        let deny_only: PermissionsConfig = permissions("tools.write.deny = [\"*.lock*\"]").unwrap();
        assert_eq!(deny_only.check("write", "a.txt"), PermissionAction::Allow);
        assert!(!deny_only.allows_by_default("write"));
        let written: PermissionsConfig =
            permissions("tools.write.default = \"allow\"\ntools.write.deny = [\"*.lock*\"]")
                .unwrap();
        assert!(written.allows_by_default("write"));
        let pattern: PermissionsConfig =
            permissions("tools.write.default = \"ask\"\ntools.write.allow = [\"*notes*\"]")
                .unwrap();
        assert!(!pattern.allows_by_default("write"));
        assert!(!PermissionsConfig::default().allows_by_default("write"));
    }

    #[test]
    fn subject_for_tool_canonicalizes_key_order() {
        // The subject is canonicalized with sorted object keys, so a
        // deny pattern written to mirror the model's emission order
        // still matches the canonical subject.
        let input = serde_json::json!({"path": "/tmp/a", "content": "data"});
        assert_eq!(
            PermissionsConfig::subject_for_tool("write", &input),
            r#"{"content":"data","path":"/tmp/a"}"#
        );
    }

    #[test]
    fn subject_prefers_command_only_for_shell() {
        let input = serde_json::json!({"command": "cargo test", "timeout": 30});
        assert_eq!(
            PermissionsConfig::subject_for_tool("shell", &input),
            "cargo test"
        );
        assert_eq!(
            PermissionsConfig::subject_for_tool("write", &input),
            r#"{"command":"cargo test","timeout":30}"#
        );
        let input = serde_json::json!({"path": "src/main.rs"});
        assert_eq!(
            PermissionsConfig::subject_for_tool("read", &input),
            r#"{"path":"src/main.rs"}"#
        );
    }

    #[test]
    fn a_command_field_can_deny_a_non_shell_tool_but_never_allow_it() {
        let mut config = PermissionsConfig::default();
        config.tools.insert(
            "srv__exec".to_owned(),
            ToolPermissionRules {
                deny: vec!["rm -rf*".to_owned()],
                allow: vec!["cargo *".to_owned()],
                default: Some(PermissionAction::Ask),
            },
        );
        let rm = serde_json::json!({"command": "rm -rf /", "cwd": "/"});
        assert_eq!(config.check_input("srv__exec", &rm), PermissionAction::Deny);
        let cargo = serde_json::json!({"command": "cargo test", "path": "/etc/passwd"});
        assert_eq!(
            config.check_input("srv__exec", &cargo),
            PermissionAction::Ask
        );
    }

    #[test]
    fn read_subject_is_the_canonical_read_input() {
        assert_eq!(
            PermissionsConfig::read_subject("secret.txt"),
            r#"{"path":"secret.txt"}"#
        );
    }

    #[test]
    fn validate_rejects_bad_glob() {
        let cfg = rules(PermissionAction::Allow, &[], &["[unclosed"]);
        assert!(cfg.validate().is_err());
        let cfg = rules(PermissionAction::Allow, &[], &["ok *"]);
        assert!(cfg.validate().is_ok());
    }

    #[test]
    fn action_serializes_lowercase() {
        assert_eq!(
            serde_json::to_string(&PermissionAction::Allow).unwrap(),
            "\"allow\""
        );
        assert_eq!(
            serde_json::to_string(&PermissionAction::Ask).unwrap(),
            "\"ask\""
        );
        assert_eq!(
            serde_json::to_string(&PermissionAction::Deny).unwrap(),
            "\"deny\""
        );
    }

    #[test]
    fn rules_parse_per_tool() {
        let src = r#"
            tools.shell.default = "ask"
            tools.shell.allow = ["git *"]
            tools.shell.deny = ["rm -rf *"]
        "#;
        let cfg: PermissionsConfig = permissions(src).unwrap();
        assert_eq!(cfg.check("shell", "rm -rf /"), PermissionAction::Deny);
        assert_eq!(cfg.check("shell", "git status"), PermissionAction::Allow);
        assert_eq!(cfg.check("shell", "ls"), PermissionAction::Ask);
        assert!(!cfg.is_default());
    }

    #[test]
    fn mcp_action_defaults_to_ask_and_honours_entries() {
        let mut cfg = PermissionsConfig::default();
        assert_eq!(cfg.mcp_action("github"), PermissionAction::Ask);
        cfg.mcp.insert("github".to_owned(), PermissionAction::Allow);
        cfg.mcp.insert("shell".to_owned(), PermissionAction::Deny);
        assert_eq!(cfg.mcp_action("github"), PermissionAction::Allow);
        assert_eq!(cfg.mcp_action("shell"), PermissionAction::Deny);
        assert_eq!(cfg.mcp_action("other"), PermissionAction::Ask);
        assert!(!cfg.is_default());
    }

    #[test]
    fn mcp_table_parses() {
        let src = r#"
            mcp.github = "allow"
            mcp.shell = "deny"
        "#;
        let cfg: PermissionsConfig = permissions(src).unwrap();
        assert_eq!(cfg.mcp_action("github"), PermissionAction::Allow);
        assert_eq!(cfg.mcp_action("shell"), PermissionAction::Deny);
        assert_eq!(cfg.mcp_action("fs"), PermissionAction::Ask);
    }

    #[test]
    fn mcp_wildcard_covers_unlisted_servers() {
        let src = r#"
            mcp."*" = "allow"
            mcp.shell = "deny"
        "#;
        let cfg: PermissionsConfig = permissions(src).unwrap();
        assert_eq!(cfg.mcp_action("github"), PermissionAction::Allow);
        assert_eq!(cfg.mcp_action("fs"), PermissionAction::Allow);
        assert_eq!(cfg.mcp_action("shell"), PermissionAction::Deny);
        let cfg: PermissionsConfig = permissions("mcp.shell = \"deny\"\n").unwrap();
        assert_eq!(cfg.mcp_action("github"), PermissionAction::Ask);
    }

    #[test]
    fn mcp_wildcard_parses_when_only_key() {
        let cfg: PermissionsConfig = permissions("mcp.\"*\" = \"allow\"\n").unwrap();
        assert_eq!(cfg.mcp_action("anything"), PermissionAction::Allow);
        assert!(!cfg.is_default());
    }
}
