//! Tool permission rules (`permissions`): allow / ask / deny, and the
//! permission mode that decides where no rule speaks.
//!
//! A `permissions.tools.<name>` entry opts one tool into rules;
//! within an entry the `deny` patterns are checked first, then the
//! `allow` patterns, and the `default` action applies when neither
//! matches. Patterns are globs matched against the tool's "command
//! line": the `command` string for shell-style tools, otherwise the
//! compact JSON encoding of the whole input.
//!
//! The tables `permissions.commands`, `permissions.edit`,
//! `permissions.read` and `permissions.hosts` judge the built-in tools by
//! the command, the file or the site a call works on, see [`RuleSet`].
//!
//! MCP tools (`<server>__<tool>`) without a verdict from a
//! `permissions.tools.<name>` entry take that of `permissions.mcp`. A
//! call no rule covers is up to the session's [`PermissionMode`].

pub mod commands;
pub mod hosts;
pub mod paths;
mod rule_set;

use std::collections::BTreeMap;
use std::path::Path;

use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

use crate::config::config_error;

pub use rule_set::RuleSet;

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

/// How a session treats the calls no rule covers (`permissions.mode`).
/// A deny rule refuses in every mode.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
#[serde(try_from = "String", into = "&'static str")]
pub enum PermissionMode {
    /// Reads run. Edits, commands and MCP tools ask.
    Ask,
    /// Edits inside the project run as well.
    #[default]
    AcceptEdits,
    /// Edits are refused and commands ask until a plan is approved.
    Plan,
    /// As [`Self::AcceptEdits`], but what would ask is refused.
    DontAsk,
    /// Everything runs.
    Bypass,
}

impl PermissionMode {
    /// Every mode, in the order clients list them.
    pub const ALL: [Self; 5] = [
        Self::Ask,
        Self::AcceptEdits,
        Self::Plan,
        Self::DontAsk,
        Self::Bypass,
    ];

    /// The name in settings, on the command line and on the wire.
    #[must_use]
    pub fn id(self) -> &'static str {
        match self {
            Self::Ask => "ask",
            Self::AcceptEdits => "accept-edits",
            Self::Plan => "plan",
            Self::DontAsk => "dont-ask",
            Self::Bypass => "bypass",
        }
    }

    /// The name people see.
    #[must_use]
    pub fn label(self) -> &'static str {
        match self {
            Self::Ask => "Ask First",
            Self::AcceptEdits => "Accept Edits",
            Self::Plan => "Plan",
            Self::DontAsk => "Don't Ask",
            Self::Bypass => "Bypass Permissions",
        }
    }

    /// What the mode does, in one line beside [`Self::label`].
    #[must_use]
    pub fn description(self) -> &'static str {
        match self {
            Self::Ask => "Reads and searches run; edits, commands and MCP tools ask first",
            Self::AcceptEdits => "Edits inside the project run; commands and MCP tools ask first",
            Self::Plan => "Explores and proposes a plan; edits are refused and commands ask first",
            Self::DontAsk => "Refuses whatever would ask first, for scripts and CI",
            Self::Bypass => "Everything runs without asking; deny rules still refuse",
        }
    }

    /// The mode named `id`.
    ///
    /// # Errors
    ///
    /// A message with the known names, or with the replacement of a name
    /// earlier versions used.
    pub fn parse(id: &str) -> Result<Self, String> {
        if let Some(mode) = Self::ALL.into_iter().find(|mode| mode.id() == id) {
            return Ok(mode);
        }
        let replacement = match id {
            "allow" => Some(Self::Bypass),
            "deny" => Some(Self::Plan),
            "default" => Some(Self::AcceptEdits),
            _ => None,
        };
        Err(match replacement {
            Some(mode) => format!(
                "the permission mode `{id}` is gone; use `{}` ({})",
                mode.id(),
                mode.label()
            ),
            None => format!(
                "unknown permission mode `{id}`; the modes are {}",
                Self::ALL.map(Self::id).join(", ")
            ),
        })
    }

    /// The mode after this one when a key cycles through them. Bypass
    /// joins the cycle only with `bypass`, so nobody lands on it by
    /// accident, and Don't Ask never does.
    #[must_use]
    pub fn next(self, bypass: bool) -> Self {
        match self {
            Self::Ask => Self::AcceptEdits,
            Self::AcceptEdits => Self::Plan,
            Self::Plan if bypass => Self::Bypass,
            Self::Plan | Self::DontAsk | Self::Bypass => Self::Ask,
        }
    }
}

impl TryFrom<String> for PermissionMode {
    type Error = String;

    fn try_from(id: String) -> Result<Self, String> {
        Self::parse(&id)
    }
}

impl From<PermissionMode> for &'static str {
    fn from(mode: PermissionMode) -> Self {
        mode.id()
    }
}

/// Rules for a single tool (`permissions.tools.<name>`).
#[derive(Clone, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct ToolPermissionRules {
    /// Action when neither `deny` nor `allow` matches. Unset leaves
    /// the call to the permission mode, so an entry can add `deny`
    /// patterns without changing how the tool's other calls are judged.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub default: Option<PermissionAction>,
    /// Glob patterns; a match runs the tool without prompting. Only for
    /// tools no [`RuleSet`] judges, whose input kage does not understand.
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
    /// The mode new sessions start in. Unset is the default mode.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub mode: Option<PermissionMode>,
    /// Per-tool rules, keyed by literal tool name (`shell`,
    /// `write`, `github__create_issue`, ...). No glob keys in
    /// v1: ordering overlapping patterns deterministically is not
    /// worth the confusion yet.
    pub tools: BTreeMap<String, ToolPermissionRules>,
    /// Action for tools of an MCP server, keyed by server name, when
    /// a `permissions.tools.<name>` entry does not decide. The key
    /// `*` covers every server; an explicit server entry wins over
    /// the wildcard. Servers matching neither are up to the mode.
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    pub mcp: BTreeMap<String, PermissionAction>,
    /// Action for shell commands by their first words, such as
    /// `cargo test`. See [`commands`].
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    pub commands: BTreeMap<String, PermissionAction>,
    /// Action for changing files, by file or folder. See [`paths`].
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    pub edit: BTreeMap<String, PermissionAction>,
    /// Action for reading and searching files, by file or folder. See
    /// [`paths`].
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    pub read: BTreeMap<String, PermissionAction>,
    /// Action for fetching pages, by site. See [`hosts`].
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    pub hosts: BTreeMap<String, PermissionAction>,
    /// Whether commands run in a shell that [`commands`] cannot read, so
    /// no rule allows one. See [`Self::in_shell`].
    #[serde(skip)]
    pub foreign_shell: bool,
}

impl PermissionsConfig {
    /// Whether the table sets nothing.
    #[must_use]
    pub fn is_default(&self) -> bool {
        *self == Self::default()
    }

    /// These rules for commands that run in the shell `program`, the
    /// `shell.program` setting.
    #[must_use]
    pub fn in_shell(mut self, program: Option<&str>) -> Self {
        self.foreign_shell = !commands::follows(program);
        self
    }

    /// Changes `project`, the settings of a project, so that merging them
    /// over these permissions keeps everything these deny. The project can
    /// still allow what they only ask about.
    pub(crate) fn hold_denials(&self, project: &mut Map<String, Value>) {
        let Some(Value::Object(theirs)) = project.get_mut("permissions") else {
            return;
        };
        let denied = |action: &Value| action.as_str() == Some("deny");
        for set in RuleSet::ALL {
            let own = self.rules(set);
            let closed = self.tools.iter().any(|(tool, rules)| {
                RuleSet::of_tool(tool) == Some(set) && rules.default == Some(PermissionAction::Deny)
            });
            if let Some(Value::Object(rules)) = theirs.get_mut(set.key()) {
                rules.retain(|rule, action| {
                    denied(action) || !closed && own.get(rule) != Some(&PermissionAction::Deny)
                });
            }
        }
        if let Some(Value::Object(servers)) = theirs.get_mut("mcp") {
            servers.retain(|server, action| {
                denied(action) || self.mcp_action(server) != Some(PermissionAction::Deny)
            });
        }
        let Some(Value::Object(tools)) = theirs.get_mut("tools") else {
            return;
        };
        for (tool, rules) in tools {
            let Value::Object(rules) = rules else {
                continue;
            };
            let own = self.tools.get(tool);
            if self.denies_tool(tool) {
                rules.remove("allow");
                rules.retain(|key, value| key != "default" || denied(value));
            }
            if let (Some(own), Some(Value::Array(deny))) = (own, rules.get_mut("deny")) {
                deny.extend(own.deny.iter().map(|pattern| Value::from(pattern.as_str())));
            }
        }
    }

    /// Whether `tool` is denied by its own default, or by the rule of its
    /// MCP server when it has no default.
    fn denies_tool(&self, tool: &str) -> bool {
        let default = self.tools.get(tool).and_then(|rules| rules.default);
        let server = || {
            let named = self
                .mcp
                .keys()
                .filter(|server| {
                    tool.strip_prefix(server.as_str())
                        .is_some_and(|rest| rest.starts_with("__"))
                })
                .max_by_key(|server| server.len());
            let server = match named {
                Some(server) => server.as_str(),
                None => tool.split_once("__")?.0,
            };
            self.mcp_action(server)
        };
        default.or_else(server) == Some(PermissionAction::Deny)
    }

    /// The action for the tools of MCP server `server`: the
    /// `permissions.mcp` entry for the server, else the `*` wildcard.
    /// `None` when no rule covers it.
    #[must_use]
    pub fn mcp_action(&self, server: &str) -> Option<PermissionAction> {
        self.mcp.get(server).or_else(|| self.mcp.get("*")).copied()
    }

    /// Reject structurally broken configuration so `kage` refuses to
    /// start on rules it would silently misapply: empty tool names
    /// and server names, empty or uncompilable glob patterns, `allow`
    /// patterns for a tool that a [`RuleSet`] judges, and rules
    /// that [`RuleSet::check`] refuses.
    ///
    /// # Errors
    ///
    /// A [`crate::error::Error`] describing the first problem found.
    pub fn validate(&self) -> Result<(), crate::error::Error> {
        if self.mcp.contains_key("") {
            return Err(config_error(
                "permissions.mcp keys must be non-empty server names".to_owned(),
            ));
        }
        for set in RuleSet::ALL {
            for (rule, action) in self.rules(set) {
                set.check(rule, *action)
                    .map_err(|why| config_error(format!("permissions.{}: {why}", set.key())))?;
            }
        }
        for (tool, rules) in &self.tools {
            if tool.is_empty() {
                return Err(config_error(
                    "permissions.tools keys must be non-empty tool names".to_owned(),
                ));
            }
            if let Some(set) = RuleSet::of_tool(tool)
                && !rules.allow.is_empty()
            {
                return Err(config_error(format!(
                    "permissions.tools.{tool}.allow is gone, because its patterns match text \
                     that can hide more than it says; allow what it covered in permissions.{}",
                    set.key()
                )));
            }
            validate_patterns(
                &format!("permissions.tools.{tool}"),
                rules.allow.iter().chain(&rules.deny),
            )?;
        }
        Ok(())
    }

    /// Evaluate the patterns and the default of `tool` against `subject`
    /// (see the module docs for extraction). `listed` is what the rules
    /// about commands, files and sites say. The first of these decides: a
    /// `deny` pattern, a rule that denies or asks, an `allow` pattern, a
    /// rule that allows, and the default. `None` when nothing covers the
    /// call, which leaves it to the permission mode.
    fn combined(
        &self,
        tool: &str,
        subject: &str,
        listed: Option<PermissionAction>,
    ) -> Option<PermissionAction> {
        let rules = self.tools.get(tool);
        if rules.is_some_and(|rules| matches_any(&rules.deny, subject)) {
            return Some(PermissionAction::Deny);
        }
        if matches!(listed, Some(PermissionAction::Deny | PermissionAction::Ask)) {
            return listed;
        }
        if rules.is_some_and(|rules| matches_any(&rules.allow, subject)) {
            return Some(PermissionAction::Allow);
        }
        listed.or_else(|| rules?.default)
    }

    /// Whether the entry of `tool` denies `subject`, by a pattern or by
    /// its default.
    #[must_use]
    pub fn denies_text(&self, tool: &str, subject: &str) -> bool {
        self.combined(tool, subject, None) == Some(PermissionAction::Deny)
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

    /// Evaluate the rules for `tool` on one call's `input` in `workdir`,
    /// matching patterns against [`Self::subject_for_tool`]. A tool other than
    /// `shell` that carries a `command` string is also denied when that
    /// string matches a `deny` pattern, so a shell-like MCP or plugin
    /// tool keeps the deny rules written for its commands. The field
    /// never earns an `allow`, so adding it cannot hide the input a
    /// tool acts on.
    #[must_use]
    pub fn check_input(
        &self,
        workdir: &Path,
        tool: &str,
        input: &serde_json::Value,
    ) -> Option<PermissionAction> {
        if tool != "shell"
            && let Some(rules) = self.tools.get(tool)
            && let Some(command) = input.get("command").and_then(serde_json::Value::as_str)
            && matches_any(&rules.deny, command)
        {
            return Some(PermissionAction::Deny);
        }
        let listed = self.listed_action(workdir, tool, input);
        let subject = Self::subject_for_tool(tool, input);
        self.combined(tool, &subject, listed.map(|(action, _)| action))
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

/// The action that wins when several rules cover the same thing.
fn strongest(actions: impl IntoIterator<Item = PermissionAction>) -> Option<PermissionAction> {
    actions.into_iter().max_by_key(|action| match action {
        PermissionAction::Allow => 0,
        PermissionAction::Ask => 1,
        PermissionAction::Deny => 2,
    })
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

    /// What `cfg` says about a call of `tool` whose text is `text`.
    fn check(cfg: &PermissionsConfig, tool: &str, text: &str) -> Option<PermissionAction> {
        let input = match tool {
            "shell" => serde_json::json!({ "command": text }),
            _ => serde_json::json!({ "path": text }),
        };
        cfg.check_input(Path::new("."), tool, &input)
    }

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
    fn a_tool_without_an_entry_is_left_to_the_mode() {
        let cfg = PermissionsConfig::default();
        assert_eq!(check(&cfg, "shell", "rm -rf /"), None);
        assert!(cfg.is_default());
    }

    #[test]
    fn an_old_mode_name_names_its_replacement() {
        for (old, new) in [
            ("allow", "bypass"),
            ("deny", "plan"),
            ("default", "accept-edits"),
        ] {
            let error = PermissionMode::parse(old).unwrap_err();
            assert!(error.contains(&format!("use `{new}`")), "{error}");
            let error = permissions(&format!("mode = \"{old}\"")).unwrap_err();
            assert!(error.to_string().contains(new), "{error}");
        }
        for mode in PermissionMode::ALL {
            let set = permissions(&format!("mode = \"{}\"", mode.id())).unwrap();
            assert_eq!(set.mode, Some(mode));
        }
    }

    #[test]
    fn the_cycle_reaches_bypass_only_once_it_was_used() {
        let cycle = |bypass| {
            let mut mode = PermissionMode::Ask;
            std::iter::from_fn(move || {
                mode = mode.next(bypass);
                (mode != PermissionMode::Ask).then_some(mode)
            })
            .collect::<Vec<_>>()
        };
        assert_eq!(
            cycle(false),
            [PermissionMode::AcceptEdits, PermissionMode::Plan]
        );
        assert_eq!(
            cycle(true),
            [
                PermissionMode::AcceptEdits,
                PermissionMode::Plan,
                PermissionMode::Bypass
            ]
        );
        assert_eq!(PermissionMode::DontAsk.next(true), PermissionMode::Ask);
    }

    #[test]
    fn repeated_checks_answer_identically_through_the_glob_cache() {
        let cfg = rules(PermissionAction::Allow, &["git *"], &["git push *"]);
        for _ in 0..3 {
            assert_eq!(
                check(&cfg, "shell", "git push origin main"),
                Some(PermissionAction::Deny)
            );
            assert_eq!(
                check(&cfg, "shell", "git status"),
                Some(PermissionAction::Allow)
            );
            assert_eq!(
                check(&cfg, "shell", "hg status"),
                Some(PermissionAction::Allow)
            );
        }
    }

    #[test]
    fn deny_beats_allow() {
        let cfg = rules(PermissionAction::Allow, &["git *"], &["git push *", "rm *"]);
        assert_eq!(
            check(&cfg, "shell", "git status"),
            Some(PermissionAction::Allow)
        );
        assert_eq!(
            check(&cfg, "shell", "git push origin"),
            Some(PermissionAction::Deny)
        );
        assert_eq!(
            check(&cfg, "shell", "rm -rf /tmp/x"),
            Some(PermissionAction::Deny)
        );
    }

    #[test]
    fn default_applies_when_no_pattern_matches() {
        let cfg = rules(PermissionAction::Ask, &["cargo *"], &[]);
        assert_eq!(
            check(&cfg, "shell", "cargo test"),
            Some(PermissionAction::Allow)
        );
        assert_eq!(
            check(&cfg, "shell", "make all"),
            Some(PermissionAction::Ask)
        );
    }

    #[test]
    fn entry_default_allow_keeps_yolo_for_unmatched() {
        let cfg = rules(PermissionAction::Allow, &[], &["curl *"]);
        assert_eq!(
            check(&cfg, "shell", "echo hi"),
            Some(PermissionAction::Allow)
        );
        assert_eq!(
            check(&cfg, "shell", "curl http://x"),
            Some(PermissionAction::Deny)
        );
    }

    #[test]
    fn rules_are_per_tool() {
        let cfg = rules(PermissionAction::Deny, &[], &[]);
        assert_eq!(
            check(&cfg, "shell", "echo hi"),
            Some(PermissionAction::Deny)
        );
        assert_eq!(check(&cfg, "write", "{}"), None);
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
    fn allows_by_default_needs_a_written_default() {
        let deny_only: PermissionsConfig = permissions("tools.write.deny = [\"*.lock*\"]").unwrap();
        assert_eq!(check(&deny_only, "write", "a.txt"), None);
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
        assert_eq!(
            config.check_input(Path::new("."), "srv__exec", &rm),
            Some(PermissionAction::Deny)
        );
        let cargo = serde_json::json!({"command": "cargo test", "path": "/etc/passwd"});
        assert_eq!(
            config.check_input(Path::new("."), "srv__exec", &cargo),
            Some(PermissionAction::Ask)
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
            tools.shell.deny = ["rm -rf *"]
            tools.lookup.allow = ["*git *"]
        "#;
        let cfg: PermissionsConfig = permissions(src).unwrap();
        assert_eq!(
            check(&cfg, "shell", "rm -rf /"),
            Some(PermissionAction::Deny)
        );
        assert_eq!(
            check(&cfg, "lookup", "git status"),
            Some(PermissionAction::Allow)
        );
        assert_eq!(check(&cfg, "shell", "ls"), Some(PermissionAction::Ask));
        assert!(!cfg.is_default());
    }

    #[test]
    fn allow_patterns_are_refused_where_rules_exist() {
        for (tool, table) in [
            ("shell", "commands"),
            ("write", "edit"),
            ("grep", "read"),
            ("web_fetch", "hosts"),
        ] {
            let refused = permissions(&format!("tools.{tool}.allow = [\"*\"]"))
                .unwrap()
                .validate()
                .unwrap_err()
                .to_string();
            assert!(
                refused.contains(&format!("permissions.{table}")),
                "{refused}"
            );
        }
        permissions("tools.docs__search.allow = [\"*\"]")
            .unwrap()
            .validate()
            .unwrap();
    }

    #[test]
    fn a_shell_kage_cannot_read_gets_no_allow_from_a_rule() {
        let rules =
            permissions("commands = { \"cargo test\" = \"allow\", \"git push\" = \"deny\" }")
                .unwrap();
        for (shell, allowed) in [
            (None, true),
            (Some("/usr/bin/zsh"), true),
            (Some("fish"), false),
            (Some("pwsh.exe"), false),
        ] {
            let rules = rules.clone().in_shell(shell);
            let input = serde_json::json!({ "command": "cargo build" });
            assert_eq!(
                check(&rules, "shell", "cargo test"),
                allowed.then_some(PermissionAction::Allow),
                "{shell:?}"
            );
            assert_eq!(
                rules.suggest(Path::new("."), "shell", &input).is_some(),
                allowed
            );
            assert_eq!(
                check(&rules, "shell", "git push"),
                Some(PermissionAction::Deny)
            );
        }
    }

    #[test]
    fn a_server_without_an_entry_is_left_to_the_mode() {
        let mut cfg = PermissionsConfig::default();
        assert_eq!(cfg.mcp_action("github"), None);
        cfg.mcp.insert("github".to_owned(), PermissionAction::Allow);
        cfg.mcp.insert("shell".to_owned(), PermissionAction::Deny);
        assert_eq!(cfg.mcp_action("github"), Some(PermissionAction::Allow));
        assert_eq!(cfg.mcp_action("shell"), Some(PermissionAction::Deny));
        assert_eq!(cfg.mcp_action("other"), None);
        assert!(!cfg.is_default());
    }

    #[test]
    fn mcp_table_parses() {
        let src = r#"
            mcp.github = "allow"
            mcp.shell = "deny"
        "#;
        let cfg: PermissionsConfig = permissions(src).unwrap();
        assert_eq!(cfg.mcp_action("github"), Some(PermissionAction::Allow));
        assert_eq!(cfg.mcp_action("shell"), Some(PermissionAction::Deny));
        assert_eq!(cfg.mcp_action("fs"), None);
    }

    #[test]
    fn mcp_wildcard_covers_unlisted_servers() {
        let src = r#"
            mcp."*" = "allow"
            mcp.shell = "deny"
        "#;
        let cfg: PermissionsConfig = permissions(src).unwrap();
        assert_eq!(cfg.mcp_action("github"), Some(PermissionAction::Allow));
        assert_eq!(cfg.mcp_action("fs"), Some(PermissionAction::Allow));
        assert_eq!(cfg.mcp_action("shell"), Some(PermissionAction::Deny));
        let cfg: PermissionsConfig = permissions("mcp.shell = \"deny\"\n").unwrap();
        assert_eq!(cfg.mcp_action("github"), None);
    }

    #[test]
    fn mcp_wildcard_parses_when_only_key() {
        let cfg: PermissionsConfig = permissions("mcp.\"*\" = \"allow\"\n").unwrap();
        assert_eq!(cfg.mcp_action("anything"), Some(PermissionAction::Allow));
        assert!(!cfg.is_default());
    }
}
