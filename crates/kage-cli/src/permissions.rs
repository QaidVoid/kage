//! Tool permission gate (`permissions`).
//!
//! [`PermissionGate`] implements [`kage_loop::Hooks::before_tool_call`].
//! The configured rules speak first: the tool's own entry through
//! [`PermissionsConfig::check_input`], then, for an MCP tool
//! (`<server>__<tool>`), the server's through
//! [`PermissionsConfig::mcp_action`]. The resource tool is judged by the
//! `server` argument of each call, combined with any per-tool entry so
//! a server deny still refuses and a server allow still runs. A
//! configured deny refuses in every mode.
//!
//! A call no rule covers is up to the session's [`PermissionMode`] and
//! the tool's [`Risk`]: reads, searches and fetches run, and so does
//! starting an agent, whose own calls pass this gate. Edits run from
//! Accept Edits up, and anything else asks. Asking blocks the run until
//! an [`Asker`] delivers the answer. In Don't Ask, or without an asker
//! (print mode), the call is refused with a message naming the rule that
//! would allow it. Tools approved for the session skip the ask.
//!
//! A `shell` call is also judged by the command rules of
//! `permissions.commands`. The user may change its command before
//! approving it, and a rule that denies the new one still refuses.
//!
//! Plan mode comes before the rules that allow: write tools are refused,
//! command tools and tools of unknown risk always ask, and `exit_plan`
//! always asks without ever becoming a session or config grant. A denied
//! `exit_plan` ends the run.
//!
//! A `write` or `edit` outside the session's working directory asks
//! where one inside would run. Bypass, a session or "always" approval,
//! or a `default = "allow"` written in the tool's
//! `permissions.tools.<name>` entry lets it through.
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use crossbeam_channel::{Receiver, select_biased};
use kage_core::config::Config;
use kage_core::event::denied_with;
use kage_core::options::OptionValue;
use kage_core::permissions::{PermissionAction, PermissionMode, PermissionsConfig, RuleSet};
use kage_core::protocol::{
    ASK_USER_QUESTION_TOOL, EXIT_PLAN_TOOL, PermissionDecision, PermissionGrant,
};
use kage_core::sync::lock;
use kage_core::{CancelFlag, Risk, ToolCallId, ToolOutput};
use kage_loop::Hooks;
use kage_plugin::{LogLevel, SharedHostLog, default_host_log};

use crate::engine::DELEGATION_TOOLS;

/// The `permissions.mcp` key that applies to every server, which a
/// resource listing naming no server is judged by.
pub(crate) const ANY_SERVER: &str = "*";

/// Walk the permission-side alias path. A concrete dispatch name does not
/// shadow the map here; missing terminal or a cycle is never a grant.
pub(crate) fn canonical_tool<'a>(
    aliases: &'a BTreeMap<String, String>,
    name: &'a str,
    mut visit: impl FnMut(&'a str),
) -> Option<&'a str> {
    let mut current = name;
    for _ in 0..8 {
        visit(current);
        let Some(target) = aliases.get(current) else {
            return Some(current);
        };
        if target == current {
            return Some(current);
        }
        current = target;
    }
    None
}

/// Match exactly the owner the permission gate uses, not necessarily the
/// supplier that was first able to register the qualified tool.
pub(crate) fn longest_mcp_owner<'a>(
    servers: impl Iterator<Item = &'a str>,
    tool: &str,
) -> Option<&'a str> {
    servers
        .filter(|server| {
            kage_mcp::manager::qualified_suffix(server, tool).is_some_and(|name| !name.is_empty())
        })
        .max_by_key(|server| server.len())
}

/// A tool call waiting for an interactive decision.
pub(crate) struct PermissionPrompt {
    pub call_id: ToolCallId,
    pub tool: String,
    pub subject: String,
    pub input: serde_json::Value,
    /// What an allow answer covers, filled by the gate before the
    /// prompt is sent.
    pub grant: PermissionGrant,
}

/// Forwards a prompt to whoever can answer it and returns the channel the
/// answer arrives on, or `None` when nobody is listening anymore.
pub(crate) type Asker =
    Arc<dyn Fn(PermissionPrompt) -> Option<Receiver<PermissionDecision>> + Send + Sync>;

/// Allow / ask / deny gate over tool calls, shared across the hook
/// instances of one session.
///
/// The rules live behind an `Arc<Mutex>` so an "always allow" answer
/// mutates every clone at once, and so the mutation can be persisted
/// to the user config before the parked call resumes. Clone it per
/// hook composition site; the ask channel and cancel flag are shared.
/// The risk map is copied rather than shared: each run sets the
/// classification of the tools its own registry offers, so a child
/// cannot change what its parent judges by.
pub(crate) struct PermissionGate {
    rules: Arc<Mutex<PermissionsConfig>>,
    ask: Option<Asker>,
    /// Alias name to canonical name, copied from the tool registry at
    /// startup. A call the model made as `bash` is judged as `shell`,
    /// so the rules and session approvals for `shell` apply to it. See
    /// [`Self::with_aliases`].
    aliases: Arc<BTreeMap<String, String>>,
    /// Names of the MCP servers whose tools are registered, used to
    /// recognize `<server>__<tool>` names.
    mcp_servers: Arc<[String]>,
    cancel: CancelFlag,
    /// The mode a new session starts in: the configured one, or the one
    /// the process was started with.
    start: PermissionMode,
    /// The session's mode, never [`PermissionMode::Plan`]: plan mode
    /// rides above it in `plan`, so leaving plan mode returns to it.
    mode: Arc<Mutex<PermissionMode>>,
    /// Tools the user allowed for this session. They skip an ask, but
    /// not a configured deny. Never persisted.
    session_allowed: Arc<Mutex<BTreeSet<String>>>,
    /// MCP servers the user allowed for this session (an "allow" answer
    /// on one of the server's tools). Same limits as `session_allowed`.
    session_allowed_servers: Arc<Mutex<BTreeSet<String>>>,
    /// Whether the session's plan mode is on. Shared so `exit_plan`
    /// can turn it off in the middle of a run.
    plan: Arc<Mutex<bool>>,
    /// Risk of each tool the run may call, by canonical name, set at
    /// each run start. Plan mode judges calls by it; a name missing
    /// from it counts as a command.
    risks: Arc<Mutex<BTreeMap<String, Risk>>>,
    /// Where "always allow" decisions are written. `None` (every
    /// production construction) resolves [`Config::default_path`] at
    /// write time; tests point it at a tempdir.
    config_path: Option<PathBuf>,
    sink: SharedHostLog,
    /// The working directory of the run, which the engine sets. Rules for
    /// files start from it, and a write outside it asks.
    workdir: PathBuf,
    /// Whether the tools keep to `workdir`, so that no write leaves it.
    confined: bool,
}

impl Clone for PermissionGate {
    fn clone(&self) -> Self {
        Self {
            rules: Arc::clone(&self.rules),
            ask: self.ask.clone(),
            start: self.start,
            aliases: Arc::clone(&self.aliases),
            mcp_servers: Arc::clone(&self.mcp_servers),
            cancel: self.cancel.clone(),
            mode: Arc::clone(&self.mode),
            session_allowed: Arc::clone(&self.session_allowed),
            session_allowed_servers: Arc::clone(&self.session_allowed_servers),
            plan: Arc::clone(&self.plan),
            risks: Arc::new(Mutex::new(lock(&self.risks).clone())),
            config_path: self.config_path.clone(),
            sink: Arc::clone(&self.sink),
            workdir: self.workdir.clone(),
            confined: self.confined,
        }
    }
}

impl PermissionGate {
    /// Build a gate from the loaded `permissions`, in the mode they
    /// name. No ask channel (print mode): what would ask is refused.
    /// Attach the host's cancel flag with [`Self::with_cancel`] and the
    /// ask channel with [`Self::with_asker`].
    pub(crate) fn new(rules: PermissionsConfig) -> Self {
        let start = rules.mode.unwrap_or_default();
        Self {
            start,
            rules: Arc::new(Mutex::new(rules)),
            ask: None,
            aliases: Arc::new(BTreeMap::new()),
            mcp_servers: Arc::from([]),
            cancel: CancelFlag::new(),
            mode: Arc::new(Mutex::new(beneath_plan(start))),
            session_allowed: Arc::new(Mutex::new(BTreeSet::new())),
            session_allowed_servers: Arc::new(Mutex::new(BTreeSet::new())),
            plan: Arc::new(Mutex::new(start == PermissionMode::Plan)),
            risks: Arc::new(Mutex::new(BTreeMap::new())),
            config_path: None,
            sink: default_host_log(),
            workdir: PathBuf::from("."),
            confined: true,
        }
    }

    /// Route persistence warnings through `sink` instead of stderr.
    /// Clones and child gates retain the same sink.
    #[must_use]
    pub(crate) fn with_log(mut self, sink: SharedHostLog) -> Self {
        self.sink = sink;
        self
    }

    /// Judge the files of a run that works in `workdir`, and ask before a
    /// `write` or `edit` outside it unless the run is `confined` to it.
    #[must_use]
    pub(crate) fn with_workdir(mut self, workdir: PathBuf, confined: bool) -> Self {
        self.workdir = workdir;
        self.confined = confined;
        self
    }

    /// Turn plan mode on or off. Shared across every clone.
    pub(crate) fn set_plan(&self, on: bool) {
        *lock(&self.plan) = on;
    }

    /// Whether plan mode is on.
    #[must_use]
    pub(crate) fn plan(&self) -> bool {
        *lock(&self.plan)
    }

    /// Record the risk of each tool the next run may call.
    pub(crate) fn set_risks(&self, risks: BTreeMap<String, Risk>) {
        *lock(&self.risks) = risks;
    }

    /// Start in `mode` instead of the configured one, now and for the
    /// sessions that follow this one.
    pub(crate) fn start_in(&mut self, mode: PermissionMode) {
        self.start = mode;
        self.set_mode(mode);
    }

    /// Whether a new session starts in plan mode.
    pub(crate) fn starts_in_plan(&self) -> bool {
        self.start == PermissionMode::Plan
    }

    /// Set the session's mode. Plan mode keeps the mode it replaces for
    /// when it ends. Shared across every clone.
    pub(crate) fn set_mode(&self, mode: PermissionMode) {
        let plan = mode == PermissionMode::Plan;
        self.set_plan(plan);
        if !plan {
            *lock(&self.mode) = mode;
        }
    }

    /// Return to the starting mode and drop the session approvals, for a
    /// new or switched session, whose plan mode the caller sets. The
    /// configured rules stay, including the in-memory flips of "always
    /// allow".
    pub(crate) fn reset_session(&self) {
        *lock(&self.mode) = beneath_plan(self.start);
        lock(&self.session_allowed).clear();
        lock(&self.session_allowed_servers).clear();
    }

    /// The session's mode.
    #[must_use]
    pub(crate) fn mode(&self) -> PermissionMode {
        if self.plan() {
            PermissionMode::Plan
        } else {
            *lock(&self.mode)
        }
    }

    /// Route `ask` verdicts to `asker` instead of refusing them.
    #[must_use]
    pub(crate) fn with_asker(mut self, asker: Asker) -> Self {
        self.ask = Some(asker);
        self
    }

    /// Treat tools named `<server>__<tool>` for any of `servers` as MCP
    /// tools, resolved through `permissions.mcp`.
    #[must_use]
    pub(crate) fn with_mcp_servers(mut self, servers: Vec<String>) -> Self {
        self.set_mcp_servers(servers);
        self
    }

    /// [`Self::with_mcp_servers`] in place, after the session's servers
    /// changed.
    pub(crate) fn set_mcp_servers(&mut self, servers: Vec<String>) {
        self.mcp_servers = servers.into();
    }

    /// Judge aliased calls under the tool's real name.
    ///
    /// Without this, a call the model made as `bash` misses the
    /// `permissions.tools.shell` entry entirely, so a `deny` rule the
    /// user wrote would not apply. Supply the registry's alias map (see
    /// `ToolRegistry::canonical_name`); an empty map, the default, just
    /// means no aliases are known.
    #[must_use]
    pub(crate) fn with_aliases(mut self, aliases: BTreeMap<String, String>) -> Self {
        self.set_aliases(aliases);
        self
    }

    /// [`Self::with_aliases`] in place, after a run learns the
    /// registry's aliases.
    pub(crate) fn set_aliases(&mut self, aliases: BTreeMap<String, String>) {
        self.aliases = Arc::new(aliases);
    }

    /// The name a call should be judged under: the tool's real name if
    /// `name` is an alias, otherwise `name` itself. A name that is
    /// neither a tool nor an alias is returned unchanged, so an MCP
    /// name still reaches the MCP branch. `None` when the alias chain
    /// exhausts the hop budget or cycles: the name resolves to no
    /// tool, and the caller must deny rather than judge the alias
    /// spelling.
    fn canonical(&self, name: &str) -> Option<String> {
        canonical_tool(&self.aliases, name, |_| {}).map(str::to_owned)
    }

    /// The known MCP server `tool` belongs to. Matching by prefix
    /// against the known names keeps servers whose names contain `__`
    /// correct; the longest match wins.
    fn mcp_server_of(&self, tool: &str) -> Option<&str> {
        longest_mcp_owner(self.mcp_servers.iter().map(String::as_str), tool)
    }

    /// The server the resource tool call acts on: its `server`
    /// argument, or [`ANY_SERVER`] when the call only lists servers.
    fn resource_server(input: &serde_json::Value) -> String {
        input
            .get("server")
            .and_then(serde_json::Value::as_str)
            .unwrap_or(ANY_SERVER)
            .to_owned()
    }

    /// The MCP server a call acts on: a `<server>__<tool>` name, or the
    /// `server` argument of the resource tool. The resource tool is one
    /// tool over every server, so it has no prefix to match; a call
    /// that names no server lists them all and resolves as the `*`
    /// entry.
    fn mcp_server_of_call(&self, tool: &str, input: &serde_json::Value) -> Option<String> {
        if tool == kage_mcp::RESOURCE_TOOL {
            return Some(Self::resource_server(input));
        }
        self.mcp_server_of(tool).map(str::to_owned)
    }

    /// The verdict for the resource tool, which a per-tool entry and
    /// the server's `permissions.mcp` action both govern. A deny
    /// from either refuses, an allow from either runs the call, and an
    /// ask from either asks. The server allow has to survive a tool
    /// entry that only asks, or an always-allow on one server would
    /// never take effect.
    fn resource_verdict(
        tool: Option<PermissionAction>,
        server: Option<PermissionAction>,
        server_name: String,
    ) -> Option<(PermissionAction, Rule)> {
        let either = |action| tool == Some(action) || server == Some(action);
        if tool == Some(PermissionAction::Deny) {
            Some((PermissionAction::Deny, Rule::Tool))
        } else if either(PermissionAction::Deny) {
            Some((PermissionAction::Deny, Rule::Mcp(server_name)))
        } else if either(PermissionAction::Allow) {
            Some((PermissionAction::Allow, Rule::Tool))
        } else if either(PermissionAction::Ask) {
            Some((PermissionAction::Ask, Rule::Mcp(server_name)))
        } else {
            None
        }
    }

    /// Point the gate at the run's real cancel flag so a Ctrl+C while
    /// parked on an ask unblocks the worker as a cancellation.
    #[must_use]
    pub(crate) fn with_cancel(mut self, cancel: CancelFlag) -> Self {
        self.cancel = cancel;
        self
    }

    /// Redirect "always allow" persistence to `path`. Tests use this
    /// so they never touch the real user config.
    #[cfg(test)]
    fn with_persist_path(mut self, path: PathBuf) -> Self {
        self.config_path = Some(path);
        self
    }

    /// Resolve an `ask` verdict: forward to the host and park until
    /// it answers, the channel dies, or the run is cancelled. Don't Ask
    /// refuses instead, except for what plan mode asks about. An edited
    /// command replaces the one in `input`. Returns `None` to run the tool
    /// or `Some(output)` to short-circuit.
    fn ask_user(
        &self,
        mut prompt: PermissionPrompt,
        rule: &Rule,
        input: &mut serde_json::Value,
        persist: impl FnOnce(&str, &PermissionGrant),
    ) -> Option<ToolOutput> {
        let grants = !matches!(rule, Rule::Review);
        let grant = self.grant_scope(&prompt.tool, &prompt.input, rule);
        let silent = *lock(&self.mode) == PermissionMode::DontAsk
            && !matches!(rule, Rule::Plan | Rule::Review);
        if silent {
            return Some(self.unasked(&prompt.tool, rule, &grant, "Don't Ask is on"));
        }
        let Some(ask) = self.ask.as_ref() else {
            return Some(self.unasked(&prompt.tool, rule, &grant, "nobody can answer here"));
        };
        prompt.grant = grant.clone();
        let tool = prompt.tool.clone();
        let tool = tool.as_str();
        let Some(reply_rx) = ask(prompt) else {
            return Some(error_output(
                tool,
                "permission prompt unavailable (host went away); denied",
            ));
        };
        let watch = self.cancel.watch();
        select_biased! {
            recv(reply_rx) -> decision => match decision {
                Ok(PermissionDecision::AllowOnce) => None,
                Ok(PermissionDecision::AllowEdited(command)) => {
                    self.use_command(tool, &command, input)
                }
                Ok(PermissionDecision::AllowRules(rules)) => {
                    if let PermissionGrant::Rules { set, .. } = grant
                        && grants
                    {
                        persist(tool, &PermissionGrant::Rules { set, rules });
                    }
                    None
                }
                Ok(PermissionDecision::AllowSession) => {
                    if grants {
                        self.allow_for_session(tool, &grant);
                    }
                    None
                }
                Ok(PermissionDecision::AllowAlways) => {
                    if grants {
                        if matches!(grant, PermissionGrant::Tool | PermissionGrant::Server(_)) {
                            self.allow_for_session(tool, &grant);
                        }
                        persist(tool, &grant);
                    }
                    None
                }
                Ok(PermissionDecision::Deny) => Some(error_output(tool, "denied by user")),
                Ok(PermissionDecision::DenyWith(message)) => {
                    Some(error_output(tool, &denied_with(&message)))
                }
                Err(_) => Some(error_output(
                    tool,
                    "permission prompt dropped (host went away); denied",
                )),
            },
            recv(watch.receiver()) -> _ => {
                Some(error_output(tool, "permission prompt cancelled"))
            }
        }
    }

    /// Put the user's `command` into the `input` of a `shell` call. The
    /// user has approved it, so only a rule that denies it refuses.
    fn use_command(
        &self,
        tool: &str,
        command: &str,
        input: &mut serde_json::Value,
    ) -> Option<ToolOutput> {
        if tool != "shell" || command.trim().is_empty() {
            return Some(error_output(tool, "the changed call cannot run; denied"));
        }
        let mut edited = input.clone();
        edited["command"] = serde_json::Value::from(command);
        if let Some((PermissionAction::Deny, rule)) = self.configured_action(tool, &edited) {
            let by = self.denied_by(tool, &edited, &rule);
            return Some(error_output(
                tool,
                &format!("the user changed the command to `{command}`, which {by} denies"),
            ));
        }
        *input = edited;
        None
    }

    /// The setting that holds the rule which denied a call.
    fn denied_by(&self, tool: &str, input: &serde_json::Value, rule: &Rule) -> String {
        if let Rule::Mcp(server) = rule {
            return format!("permissions.mcp {server}");
        }
        let listed = lock(&self.rules).listed_action(&self.workdir, tool, input);
        match listed {
            Some((PermissionAction::Deny, set)) => format!("permissions.{}", set.key()),
            _ => format!("permissions.tools.{tool}"),
        }
    }

    /// The refusal of a call that would ask when nothing may ask, with
    /// `why` and the setting that would allow it.
    fn unasked(&self, tool: &str, rule: &Rule, grant: &PermissionGrant, why: &str) -> ToolOutput {
        let allow_tool = format!("`permissions.tools.{tool}.default = \"allow\"`");
        let remedy = match (rule, grant) {
            (Rule::Plan | Rule::Review, _) => {
                return error_output(
                    tool,
                    &format!("plan mode asks before this call, and {why}; leave plan mode first"),
                );
            }
            (_, PermissionGrant::Server(server)) => format!(
                "allow the server with `permissions.mcp.{server} = \"allow\"` or the tool \
                 with {allow_tool}"
            ),
            (Rule::Mcp(_), PermissionGrant::Tool) => {
                "allow every server with `permissions.mcp.\"*\" = \"allow\"`".to_owned()
            }
            (_, PermissionGrant::Rules { set, rules }) => {
                let rules: Vec<_> = rules
                    .iter()
                    .map(|rule| format!("`permissions.{}.{rule:?} = \"allow\"`", set.key()))
                    .collect();
                let outside = match rule {
                    Rule::Outside => "it is outside the working directory; ",
                    _ => "",
                };
                format!("{outside}allow it with {}", rules.join(" and "))
            }
            _ => format!("allow it with {allow_tool}"),
        };
        let edits = matches!(rule, Rule::Mode)
            && lock(&self.risks).get(tool) == Some(&Risk::Write)
            && *lock(&self.mode) == PermissionMode::Ask;
        let mode = if edits {
            PermissionMode::AcceptEdits
        } else {
            PermissionMode::Bypass
        };
        error_output(
            tool,
            &format!(
                "this call needs approval, and {why}; {remedy}, or start kage with \
                 `--permission-mode {}`",
                mode.id()
            ),
        )
    }

    /// What the configured rules say about a call of `name` on `input`,
    /// or `None` when they do not cover it. A tool's own entry that is
    /// silent leaves the call to the rule of its server.
    fn configured_action(
        &self,
        name: &str,
        input: &serde_json::Value,
    ) -> Option<(PermissionAction, Rule)> {
        let rules = lock(&self.rules);
        let tool = rules.check_input(&self.workdir, name, input);
        if name == kage_mcp::RESOURCE_TOOL {
            let server = Self::resource_server(input);
            return Self::resource_verdict(tool, rules.mcp_action(&server), server);
        }
        if let Some(action) = tool {
            return Some((action, Rule::Tool));
        }
        let server = self.mcp_server_of(name)?;
        let action = rules.mcp_action(server)?;
        Some((action, Rule::Mcp(server.to_owned())))
    }

    /// Whether the call writes outside the working directory and no rule
    /// for the file or written default allows that.
    fn strays(&self, name: &str, input: &serde_json::Value) -> bool {
        let rules = lock(&self.rules);
        !self.confined
            && !rules.allows_by_default(name)
            && writes_outside(&self.workdir, &rules.extra_roots(), name, input)
            && !matches!(
                rules.listed_action(&self.workdir, name, input),
                Some((PermissionAction::Allow, _))
            )
    }

    /// Why a call that no rule denies has to ask, or `None` when it runs.
    fn asks(&self, name: &str, input: &serde_json::Value) -> Option<Rule> {
        let mode = *lock(&self.mode);
        if mode == PermissionMode::Bypass {
            return None;
        }
        let outside = || self.strays(name, input).then_some(Rule::Outside);
        match self.configured_action(name, input) {
            Some((PermissionAction::Allow, _)) => return outside(),
            Some((_, rule)) => return Some(rule),
            None => {}
        }
        match lock(&self.risks).get(name).copied() {
            Some(Risk::Read | Risk::Network) => None,
            Some(Risk::Write) if mode != PermissionMode::Ask => outside(),
            _ if DELEGATION_TOOLS.contains(&name) => None,
            _ => Some(Rule::Mode),
        }
    }

    /// Which grant an approval should record: the MCP server when the
    /// server rule asked, the tool when a per-tool entry governs the
    /// call, and the call's natural server scope otherwise. A prompt of
    /// the mode or of plan mode has no configured rule of its own; the
    /// resource tool always uses its server. A review prompt never
    /// grants. A listing that names no server is judged by the
    /// [`ANY_SERVER`] rule but grants only the resource tool, so one
    /// approval never reaches the tools of every server.
    fn grant_server(&self, tool: &str, input: &serde_json::Value, rule: &Rule) -> Option<String> {
        let server = match rule {
            Rule::Mcp(server) => Some(server.clone()),
            Rule::Tool | Rule::Review | Rule::Outside => None,
            Rule::Mode | Rule::Plan => {
                let tool_entry =
                    tool != kage_mcp::RESOURCE_TOOL && lock(&self.rules).tools.contains_key(tool);
                if tool_entry {
                    None
                } else {
                    self.mcp_server_of_call(tool, input)
                }
            }
        };
        server.filter(|server| server != ANY_SERVER)
    }

    /// The scope an allow answer covers, as the rule that asked names
    /// it. The same value labels the prompt and records the answer.
    ///
    /// A call of a tool that [`RuleSet`] covers saves rules for the
    /// commands, the folder or the site it works on, never for the whole
    /// tool, and none when a rule asks about them or cannot cover them.
    fn grant_scope(&self, tool: &str, input: &serde_json::Value, rule: &Rule) -> PermissionGrant {
        if RuleSet::of_tool(tool).is_some() {
            return lock(&self.rules)
                .suggest(&self.workdir, tool, input)
                .map_or(PermissionGrant::Unsaved, |(set, rules)| {
                    PermissionGrant::Rules { set, rules }
                });
        }
        match self.grant_server(tool, input, rule) {
            Some(server) => PermissionGrant::Server(server),
            None => PermissionGrant::Tool,
        }
    }

    /// Record a session approval for the scope that asked: the MCP
    /// server, otherwise the tool. A server approval covers every tool
    /// of the server, which is the noise an approval is meant to end.
    fn allow_for_session(&self, tool: &str, grant: &PermissionGrant) {
        match grant {
            PermissionGrant::Server(server) => {
                lock(&self.session_allowed_servers).insert(server.clone());
            }
            PermissionGrant::Tool | PermissionGrant::Rules { .. } | PermissionGrant::Unsaved => {
                lock(&self.session_allowed).insert(tool.to_owned());
            }
        }
    }

    /// Whether a session approval covers `tool`: the exact tool, or
    /// any of the session-allowed MCP servers.
    fn session_allows(&self, tool: &str, input: &serde_json::Value) -> bool {
        if lock(&self.session_allowed).contains(tool) {
            return true;
        }
        if let Some(server) = self.mcp_server_of_call(tool, input) {
            let allowed = lock(&self.session_allowed_servers);
            return allowed.contains(&server);
        }
        false
    }

    /// Record an "always allow" for the scope that asked: flip the
    /// shared rules so every clone stops asking, then persist the
    /// decision into the user config file. The rule that asked picks
    /// the key, so a saved answer is never shadowed by the rule that
    /// prompted it. The user file (not the layered config) is the
    /// destination so project and env layers are not baked in. IO
    /// failures only warn through the host log: the in-memory flip
    /// already holds for this session.
    fn persist_allow_always(&self, tool: &str, grant: &PermissionGrant) {
        let path = match &self.config_path {
            Some(p) => Some(p.clone()),
            None => Config::default_path(),
        };
        let Some(path) = path else {
            lock(&self.sink).log(
                LogLevel::Warn,
                "persist permission: no home directory; not persisted",
            );
            return;
        };
        let saved = match grant {
            PermissionGrant::Unsaved => Ok(()),
            PermissionGrant::Server(server) => {
                lock(&self.rules)
                    .mcp
                    .insert(server.clone(), PermissionAction::Allow);
                save_mcp_allow_always(&path, server)
            }
            PermissionGrant::Rules { set, rules } => {
                let allowed = |rule: &&String| set.check(rule, PermissionAction::Allow).is_ok();
                let rules: Vec<&String> = rules.iter().filter(allowed).collect();
                lock(&self.rules).rules_mut(*set).extend(
                    rules
                        .iter()
                        .map(|rule| ((*rule).clone(), PermissionAction::Allow)),
                );
                save_allowed_rules(&path, *set, &rules)
            }
            PermissionGrant::Tool => {
                lock(&self.rules)
                    .tools
                    .entry(tool.to_owned())
                    .or_default()
                    .default = Some(PermissionAction::Allow);
                save_allow_always(&path, tool)
            }
        };
        if let Err(e) = saved {
            lock(&self.sink).log(LogLevel::Warn, &format!("persist permission: {e}"));
        }
    }
}

/// Save `permissions.tools.<tool>.default = "allow"` for the user whose
/// settings file is at `path`.
///
/// # Errors
///
/// A string describing the save failure, for the caller's warning.
fn save_allow_always(path: &Path, tool: &str) -> Result<(), String> {
    Config::save_keys(
        path,
        &[(
            vec!["permissions", "tools", tool, "default"],
            OptionValue::Str("allow".to_owned()),
        )],
    )
    .map_err(|e| format!("save: {e}"))
}

/// Save `permissions.<set>.<rule> = "allow"` for each of `rules`, for
/// the user whose settings file is at `path`.
///
/// # Errors
///
/// A string describing the save failure, for the caller's warning.
fn save_allowed_rules(path: &Path, set: RuleSet, rules: &[&String]) -> Result<(), String> {
    let edits: Vec<_> = rules
        .iter()
        .map(|rule| {
            (
                vec!["permissions", set.key(), rule.as_str()],
                OptionValue::Str("allow".to_owned()),
            )
        })
        .collect();
    Config::save_keys(path, &edits).map_err(|e| format!("save: {e}"))
}

/// Save `permissions.mcp.<server> = "allow"` for the user whose
/// settings file is at `path`.
///
/// # Errors
///
/// An empty server name is refused because the loaded config rejects
/// empty `permissions.mcp` keys. Any other failure is a string
/// describing the save failure, for the caller's warning.
fn save_mcp_allow_always(path: &Path, server: &str) -> Result<(), String> {
    if server.is_empty() {
        return Err("empty MCP server name; not persisted".to_owned());
    }
    Config::save_keys(
        path,
        &[(
            vec!["permissions", "mcp", server],
            OptionValue::Str("allow".to_owned()),
        )],
    )
    .map_err(|e| format!("save: {e}"))
}

impl Hooks for PermissionGate {
    fn read_rules(&self) -> BTreeMap<String, PermissionAction> {
        lock(&self.rules).read.clone()
    }

    fn before_tool_call(
        &mut self,
        id: &ToolCallId,
        name: &str,
        input: &mut serde_json::Value,
    ) -> Option<ToolOutput> {
        self.check_call(id, name, input, |tool, grant| {
            self.persist_allow_always(tool, grant);
        })
    }
}

impl PermissionGate {
    fn check_call(
        &self,
        id: &ToolCallId,
        name: &str,
        input: &mut serde_json::Value,
        persist: impl FnOnce(&str, &PermissionGrant),
    ) -> Option<ToolOutput> {
        let Some(resolved) = self.canonical(name) else {
            return Some(error_output(
                name,
                "permission denied: the tool name does not resolve through the alias map",
            ));
        };
        let name = resolved.as_str();
        if let Some((PermissionAction::Deny, rule)) = self.configured_action(name, input) {
            let by = self.denied_by(name, input, &rule);
            return Some(error_output(name, &format!("permission denied by {by}")));
        }
        // A question is the user's own say; there is nothing to approve
        // first.
        if name == ASK_USER_QUESTION_TOOL {
            return None;
        }
        let risk = lock(&self.risks).get(name).copied();
        let rule = match (self.plan(), risk) {
            (true, _) if name == EXIT_PLAN_TOOL => Rule::Review,
            (true, Some(Risk::Write)) => return Some(plan_refusal(name)),
            (true, Some(Risk::Exec) | None) => Rule::Plan,
            _ if self.session_allows(name, input) => return None,
            _ => self.asks(name, input)?,
        };
        let prompt = PermissionPrompt {
            call_id: id.clone(),
            tool: name.to_owned(),
            subject: PermissionsConfig::subject_for_tool(name, input),
            input: input.clone(),
            grant: PermissionGrant::Tool,
        };
        let answer = self.ask_user(prompt, &rule, input, persist);
        match rule {
            Rule::Review => answer.map(plan_not_approved),
            _ => answer,
        }
    }
}

/// The mode new sessions start in: `started`, which the process was
/// started with, else the user's configured one.
pub(crate) fn starting_mode(started: Option<PermissionMode>) -> PermissionMode {
    started
        .or_else(|| Config::load_default().ok()?.permissions.mode)
        .unwrap_or_default()
}

/// The mode a session is in once plan mode ends, when it opens in `mode`.
pub(crate) fn beneath_plan(mode: PermissionMode) -> PermissionMode {
    match mode {
        PermissionMode::Plan => PermissionMode::default(),
        mode => mode,
    }
}

/// Where a verdict came from, so refusals name the right remedy.
enum Rule {
    /// The session's mode, for a call no configured rule covers.
    Mode,
    /// A `permissions.tools.<name>` entry.
    Tool,
    /// The `permissions.mcp` action for this server.
    Mcp(String),
    /// Plan mode, which asks before any command.
    Plan,
    /// Plan mode's review of the plan `exit_plan` presents.
    Review,
    /// A write outside the working directory.
    Outside,
}

/// Tools that write the file their `path` input names.
const FILE_WRITERS: &[&str] = &["write", "edit"];

/// Whether the call of `name` writes a file outside `workdir` and every
/// directory of `extra`, which are canonical. A path the tool would
/// refuse anyway, such as a relative one leaving the workdir, does not
/// count.
pub(crate) fn writes_outside(
    workdir: &Path,
    extra: &[PathBuf],
    name: &str,
    input: &serde_json::Value,
) -> bool {
    if !FILE_WRITERS.contains(&name) {
        return false;
    }
    let Some(path) = ["path", "filePath"]
        .iter()
        .find_map(|key| input.get(*key)?.as_str())
    else {
        return false;
    };
    let Ok(root) = workdir.canonicalize() else {
        return false;
    };
    kage_tools::resolve_reachable(workdir, Path::new(path)).is_ok_and(|target| {
        !target.starts_with(&root) && !extra.iter().any(|dir| target.starts_with(dir))
    })
}

/// The refusal of a write tool while plan mode is on.
fn plan_refusal(tool: &str) -> ToolOutput {
    error_output(
        tool,
        "plan mode is on, so nothing may change yet; investigate with read-only tools and \
         present the plan with `exit_plan`",
    )
}

/// What the model sees when the user did not approve its plan: the run
/// ends here and the user's next message says what to change.
fn plan_not_approved(refusal: ToolOutput) -> ToolOutput {
    ToolOutput {
        text: format!(
            "{}\nThe user did not approve this plan. Plan mode stays on until they do; \
             their next message says what to change.",
            refusal.text
        ),
        terminate: true,
        ..refusal
    }
}

/// Synthesized `is_error` output for a refused call. The text is what
/// the model sees, so it names the refusing rule.
fn error_output(tool: &str, reason: &str) -> ToolOutput {
    ToolOutput {
        is_error: true,
        text: format!("`{tool}`: {reason}"),
        structured: None,
        terminate: false,
        media: Vec::new(),
    }
}

#[cfg(test)]
mod tests {
    use std::sync::mpsc;
    use std::time::Duration;

    use kage_core::permissions::{PermissionAction, ToolPermissionRules};
    use kage_loop::NoopHooks;

    use super::*;

    struct Ask {
        tool: String,
        subject: String,
        grant: PermissionGrant,
        reply: crossbeam_channel::Sender<PermissionDecision>,
    }

    /// An asker that hands each prompt to the test over a channel.
    fn channel_asker() -> (Asker, mpsc::Receiver<Ask>) {
        let (tx, rx) = mpsc::channel();
        let asker: Asker = Arc::new(move |prompt: PermissionPrompt| {
            let (reply, answer) = crossbeam_channel::bounded(1);
            tx.send(Ask {
                tool: prompt.tool,
                subject: prompt.subject,
                grant: prompt.grant,
                reply,
            })
            .ok()
            .map(|()| answer)
        });
        (asker, rx)
    }

    fn rules_for(default: PermissionAction) -> PermissionsConfig {
        PermissionsConfig {
            mcp: std::collections::BTreeMap::new(),
            tools: [(
                "shell".to_owned(),
                ToolPermissionRules {
                    default: Some(default),
                    allow: Vec::new(),
                    deny: Vec::new(),
                },
            )]
            .into_iter()
            .collect(),
            ..PermissionsConfig::default()
        }
    }

    fn shell_input() -> serde_json::Value {
        serde_json::json!({"command": "ls"})
    }

    /// A gate over the tools of [`risks`] for a session in `workdir`.
    fn working_in(rules: PermissionsConfig, workdir: &Path) -> PermissionGate {
        let gate = PermissionGate::new(rules).with_workdir(workdir.to_owned(), false);
        gate.set_risks(risks());
        gate
    }

    /// The risks of the tools the tests call.
    fn risks() -> BTreeMap<String, Risk> {
        BTreeMap::from([
            ("read".to_owned(), Risk::Read),
            ("grep".to_owned(), Risk::Read),
            ("web_fetch".to_owned(), Risk::Network),
            ("write".to_owned(), Risk::Write),
            ("edit".to_owned(), Risk::Write),
            ("shell".to_owned(), Risk::Exec),
            ("agent".to_owned(), Risk::Exec),
            ("github__create_issue".to_owned(), Risk::Exec),
        ])
    }

    /// What `gate` does with a call of `tool`: whether it ran without
    /// asking, asked, or was refused unasked.
    fn verdict(gate: &PermissionGate, tool: &str) -> &'static str {
        let prompted = Arc::new(Mutex::new(false));
        let asker: Asker = {
            let prompted = Arc::clone(&prompted);
            Arc::new(move |_| {
                *lock(&prompted) = true;
                let (reply, answer) = crossbeam_channel::bounded(1);
                reply.send(PermissionDecision::AllowOnce).ok()?;
                Some(answer)
            })
        };
        let refusal = call(&mut gate.clone().with_asker(asker), tool);
        match (refusal, *lock(&prompted)) {
            (Some(_), _) => "refused",
            (None, true) => "asks",
            (None, false) => "runs",
        }
    }

    #[test]
    fn each_mode_judges_the_tools_no_rule_covers() {
        let tools = [
            "read",
            "web_fetch",
            "write",
            "shell",
            "agent",
            "github__create_issue",
            "mystery",
        ];
        for (mode, verdicts) in [
            (
                PermissionMode::Ask,
                ["runs", "runs", "asks", "asks", "runs", "asks", "asks"],
            ),
            (
                PermissionMode::AcceptEdits,
                ["runs", "runs", "runs", "asks", "runs", "asks", "asks"],
            ),
            (
                PermissionMode::Plan,
                ["runs", "runs", "refused", "asks", "asks", "asks", "asks"],
            ),
            (
                PermissionMode::DontAsk,
                [
                    "runs", "runs", "runs", "refused", "runs", "refused", "refused",
                ],
            ),
            (
                PermissionMode::Bypass,
                ["runs", "runs", "runs", "runs", "runs", "runs", "runs"],
            ),
        ] {
            let gate = github_gate(PermissionsConfig {
                mode: Some(mode),
                ..PermissionsConfig::default()
            });
            gate.set_risks(risks());
            assert_eq!(gate.mode(), mode);
            assert_eq!(tools.map(|tool| verdict(&gate, tool)), verdicts, "{mode:?}");
        }
    }

    #[test]
    fn rules_and_approvals_decide_before_the_mode() {
        let judge = |rule, mode, approve: bool| {
            let gate = PermissionGate::new(rules_for(rule));
            gate.set_risks(risks());
            gate.set_mode(mode);
            if approve {
                gate.allow_for_session("shell", &PermissionGrant::Tool);
            }
            verdict(&gate, "shell")
        };
        for mode in PermissionMode::ALL {
            assert_eq!(
                judge(PermissionAction::Deny, mode, true),
                "refused",
                "{mode:?}"
            );
            let (allowed, asking, approved) = match mode {
                PermissionMode::Plan => ("asks", "asks", "asks"),
                PermissionMode::DontAsk => ("runs", "refused", "runs"),
                PermissionMode::Bypass => ("runs", "runs", "runs"),
                PermissionMode::Ask | PermissionMode::AcceptEdits => ("runs", "asks", "runs"),
            };
            assert_eq!(
                judge(PermissionAction::Allow, mode, false),
                allowed,
                "{mode:?}"
            );
            assert_eq!(
                judge(PermissionAction::Ask, mode, false),
                asking,
                "{mode:?}"
            );
            assert_eq!(
                judge(PermissionAction::Ask, mode, true),
                approved,
                "{mode:?}"
            );
        }
    }

    #[test]
    fn leaving_plan_mode_returns_to_the_mode_before_it() {
        let gate = PermissionGate::new(PermissionsConfig::default());
        gate.set_mode(PermissionMode::Ask);
        gate.set_mode(PermissionMode::Plan);
        assert_eq!(gate.mode(), PermissionMode::Plan);
        gate.set_plan(false);
        assert_eq!(gate.mode(), PermissionMode::Ask);
    }

    #[test]
    fn a_refused_call_names_the_rule_and_the_mode_that_allow_it() {
        let gate = github_gate(PermissionsConfig::default());
        gate.set_risks(risks());
        let refusal = |tool: &str| call(&mut gate.clone(), tool).unwrap().text;
        let shell = refusal("shell");
        assert!(
            shell.contains(r#"`permissions.tools.shell.default = "allow"`"#)
                && shell.contains("--permission-mode bypass"),
            "{shell}"
        );
        let server = refusal("github__create_issue");
        assert!(
            server.contains(r#"`permissions.mcp.github = "allow"`"#),
            "{server}"
        );
        gate.set_mode(PermissionMode::Ask);
        let write = refusal("write");
        assert!(write.contains("--permission-mode accept-edits"), "{write}");
        gate.set_mode(PermissionMode::DontAsk);
        let silent = refusal("shell");
        assert!(silent.contains("Don't Ask is on"), "{silent}");
    }

    #[test]
    fn plan_mode_keeps_a_configured_deny() {
        let mut gate = PermissionGate::new(rules_for(PermissionAction::Deny));
        gate.set_plan(true);
        gate.set_risks([("shell".to_owned(), Risk::Exec)].into_iter().collect());
        let out = gate
            .before_tool_call(
                &kage_core::ToolCallId::new("call"),
                "shell",
                &mut shell_input(),
            )
            .unwrap();
        assert_eq!(
            out.text,
            "`shell`: permission denied by permissions.tools.shell"
        );
    }

    #[test]
    fn a_child_run_cannot_widen_its_parents_risk_map() {
        let gate = PermissionGate::new(PermissionsConfig::default());
        gate.set_plan(true);
        gate.set_risks(BTreeMap::from([("shell".to_owned(), Risk::Write)]));
        let child = gate.clone();
        child.set_risks(BTreeMap::from([("shell".to_owned(), Risk::Read)]));
        let mut parent = gate;
        let out = parent
            .before_tool_call(
                &kage_core::ToolCallId::new("call"),
                "shell",
                &mut shell_input(),
            )
            .expect("the parent still refuses a write in plan mode");
        assert!(out.text.contains("plan mode is on"), "{}", out.text);
    }

    #[test]
    fn plan_mode_asks_before_a_tool_of_unknown_risk() {
        let (ask_tx, ask_rx) = channel_asker();
        let gate = PermissionGate::new(PermissionsConfig::default()).with_asker(ask_tx);
        gate.set_plan(true);
        gate.allow_for_session("mystery", &PermissionGrant::Tool);
        let handle = std::thread::spawn(move || {
            let mut gate = gate;
            gate.before_tool_call(
                &kage_core::ToolCallId::new("call"),
                "mystery",
                &mut serde_json::json!({}),
            )
        });
        let ask = ask_rx.recv_timeout(Duration::from_secs(5)).unwrap();
        assert_eq!(ask.tool, "mystery", "a session approval does not skip it");
        ask.reply.send(PermissionDecision::AllowOnce).unwrap();
        assert!(handle.join().unwrap().is_none());
    }

    #[test]
    fn plan_review_answers_never_become_grants() {
        let dir = tempfile::tempdir().unwrap();
        let (ask_tx, ask_rx) = channel_asker();
        let gate = PermissionGate::new(PermissionsConfig::default())
            .with_asker(ask_tx)
            .with_persist_path(dir.path().join("kage.config.stav"));
        gate.set_plan(true);
        let probe = gate.clone();
        let handle = std::thread::spawn(move || {
            let mut gate = gate;
            gate.before_tool_call(
                &kage_core::ToolCallId::new("call"),
                EXIT_PLAN_TOOL,
                &mut serde_json::json!({"plan": "# P"}),
            )
        });
        let ask = ask_rx.recv_timeout(Duration::from_secs(5)).unwrap();
        ask.reply.send(PermissionDecision::AllowAlways).unwrap();
        assert!(handle.join().unwrap().is_none());
        assert!(!probe.session_allows(EXIT_PLAN_TOOL, &serde_json::json!({})));
        assert!(!dir.path().join("kage.config.stav").exists());
    }

    #[test]
    fn deny_by_rule_synthesizes_error_output() {
        let mut gate = PermissionGate::new(rules_for(PermissionAction::Deny));
        let out = gate
            .before_tool_call(
                &kage_core::ToolCallId::new("call"),
                "shell",
                &mut shell_input(),
            )
            .unwrap();
        assert!(out.is_error);
        assert_eq!(
            out.text,
            "`shell`: permission denied by permissions.tools.shell"
        );
    }

    #[test]
    fn ask_without_channel_denies_non_interactively() {
        let mut gate = PermissionGate::new(rules_for(PermissionAction::Ask));
        let out = gate
            .before_tool_call(
                &kage_core::ToolCallId::new("call"),
                "shell",
                &mut shell_input(),
            )
            .unwrap();
        assert!(out.is_error);
        assert!(out.text.contains("needs approval"), "{}", out.text);
        assert!(
            out.text
                .contains("`permissions.commands.\"ls\" = \"allow\"`"),
            "{}",
            out.text
        );
    }

    #[test]
    fn a_write_outside_the_workdir_asks_until_approved_for_the_session() {
        let workdir = tempfile::tempdir().unwrap();
        let outside = tempfile::tempdir().unwrap();
        let (ask_tx, ask_rx) = channel_asker();
        let gate = working_in(PermissionsConfig::default(), workdir.path()).with_asker(ask_tx);
        let inside = serde_json::json!({ "path": "notes.txt", "content": "x" });
        let away = serde_json::json!({ "path": outside.path().join("notes.txt"), "content": "x" });
        let id = kage_core::ToolCallId::new("call");
        assert!(
            gate.clone()
                .before_tool_call(&id, "write", &mut inside.clone())
                .is_none()
        );
        assert!(
            gate.clone()
                .before_tool_call(
                    &id,
                    "read",
                    &mut serde_json::json!({ "path": outside.path() })
                )
                .is_none()
        );
        let handle = std::thread::spawn({
            let mut gate = gate.clone();
            let away = away.clone();
            move || {
                gate.before_tool_call(
                    &kage_core::ToolCallId::new("call"),
                    "write",
                    &mut away.clone(),
                )
            }
        });
        let ask = ask_rx.recv_timeout(Duration::from_secs(5)).unwrap();
        assert_eq!(ask.tool, "write");
        ask.reply.send(PermissionDecision::AllowSession).unwrap();
        assert!(handle.join().unwrap().is_none());
        assert!(
            gate.clone()
                .before_tool_call(&id, "write", &mut away.clone())
                .is_none()
        );
        assert!(ask_rx.try_recv().is_err(), "the session approval covers it");
    }

    #[test]
    fn a_write_outside_the_workdir_runs_in_allow_mode_and_is_refused_unasked() {
        let workdir = tempfile::tempdir().unwrap();
        let outside = tempfile::tempdir().unwrap();
        let mut rules = PermissionsConfig::default();
        rules.tools.insert(
            "edit".to_owned(),
            ToolPermissionRules {
                deny: vec!["*.lock*".to_owned()],
                ..ToolPermissionRules::default()
            },
        );
        let mut gate = working_in(rules, workdir.path());
        let id = kage_core::ToolCallId::new("call");
        for key in ["path", "filePath"] {
            let away = serde_json::json!({ key: outside.path().join("a.txt"), "old_str": "a", "new_str": "b" });
            let refused = gate
                .before_tool_call(&id, "edit", &mut away.clone())
                .unwrap();
            assert!(
                refused.text.contains("outside the working directory"),
                "{key}: {}",
                refused.text
            );
            assert!(
                refused.text.contains("--permission-mode bypass"),
                "{}",
                refused.text
            );
        }
        let home = serde_json::json!({ "path": "~/kage-outside-test.txt", "old_str": "a", "new_str": "b" });
        assert!(
            gate.before_tool_call(&id, "edit", &mut home.clone())
                .is_some()
        );
        gate.set_mode(PermissionMode::Bypass);
        let away = serde_json::json!({ "path": outside.path().join("a.txt"), "old_str": "a", "new_str": "b" });
        assert!(
            gate.before_tool_call(&id, "edit", &mut away.clone())
                .is_none()
        );
    }

    #[test]
    fn a_write_inside_an_extra_dir_runs_unasked_and_elsewhere_still_asks() {
        let workdir = tempfile::tempdir().unwrap();
        let extra = tempfile::tempdir().unwrap();
        let elsewhere = tempfile::tempdir().unwrap();
        let rules = PermissionsConfig {
            extra_dirs: vec![extra.path().display().to_string()],
            ..PermissionsConfig::default()
        };
        let mut gate = working_in(rules, workdir.path());
        let id = kage_core::ToolCallId::new("call");
        let inside = serde_json::json!({ "path": extra.path().join("notes/a.md"), "content": "x" });
        assert!(
            gate.before_tool_call(&id, "write", &mut inside.clone())
                .is_none()
        );
        let away = serde_json::json!({ "path": elsewhere.path().join("a.md"), "content": "x" });
        let refused = gate
            .before_tool_call(&id, "write", &mut away.clone())
            .unwrap();
        assert!(
            refused.text.contains("outside the working directory"),
            "{}",
            refused.text
        );
    }

    #[cfg(unix)]
    #[test]
    fn a_write_through_a_link_leading_out_of_the_workdir_asks() {
        let root = tempfile::tempdir().unwrap();
        let work = root.path().join("work");
        std::fs::create_dir(&work).unwrap();
        std::os::unix::fs::symlink(root.path(), work.join("up")).unwrap();
        let mut gate = working_in(PermissionsConfig::default(), &work);
        let through = serde_json::json!({ "path": "up/a.txt", "content": "x" });
        let refused = gate
            .before_tool_call(
                &kage_core::ToolCallId::new("call"),
                "write",
                &mut through.clone(),
            )
            .unwrap();
        assert!(
            refused.text.contains("outside the working directory"),
            "{}",
            refused.text
        );
    }

    #[cfg(unix)]
    #[test]
    fn a_write_through_a_dangling_link_out_of_the_workdir_asks() {
        let root = tempfile::tempdir().unwrap();
        let work = root.path().join("work");
        std::fs::create_dir(&work).unwrap();
        std::os::unix::fs::symlink("../away.txt", work.join("notes.md")).unwrap();
        let mut gate = working_in(PermissionsConfig::default(), &work);
        let through = serde_json::json!({ "path": "notes.md", "content": "x" });
        let refused = gate
            .before_tool_call(
                &kage_core::ToolCallId::new("call"),
                "write",
                &mut through.clone(),
            )
            .unwrap();
        assert!(
            refused.text.contains("outside the working directory"),
            "{}",
            refused.text
        );
    }

    #[test]
    fn an_entry_allowing_the_write_lets_it_out_of_the_workdir_unasked() {
        let workdir = tempfile::tempdir().unwrap();
        let outside = tempfile::tempdir().unwrap();
        let mut rules = PermissionsConfig::default();
        rules.tools.insert(
            "write".to_owned(),
            ToolPermissionRules {
                default: Some(PermissionAction::Allow),
                ..ToolPermissionRules::default()
            },
        );
        let mut gate = working_in(rules, workdir.path());
        let away = serde_json::json!({ "path": outside.path().join("a.txt"), "content": "x" });
        assert!(
            gate.before_tool_call(
                &kage_core::ToolCallId::new("call"),
                "write",
                &mut away.clone()
            )
            .is_none()
        );
    }

    #[test]
    fn ask_with_channel_returns_allow_once() {
        let (ask_tx, ask_rx) = channel_asker();
        let gate = PermissionGate::new(rules_for(PermissionAction::Ask)).with_asker(ask_tx);
        let (done_tx, done_rx) = mpsc::channel();
        let handle = std::thread::spawn(move || {
            let mut gate = gate;
            let out = gate.before_tool_call(
                &kage_core::ToolCallId::new("call"),
                "shell",
                &mut shell_input(),
            );
            let _ = done_tx.send(out.is_none());
        });
        let ask = ask_rx.recv_timeout(Duration::from_secs(5)).unwrap();
        assert_eq!(ask.tool, "shell");
        assert_eq!(ask.subject, "ls");
        ask.reply.send(PermissionDecision::AllowOnce).unwrap();
        handle.join().unwrap();
        assert!(done_rx.recv_timeout(Duration::from_secs(5)).unwrap());
    }

    #[test]
    fn ask_with_channel_returns_user_deny() {
        let (ask_tx, ask_rx) = channel_asker();
        let gate = PermissionGate::new(rules_for(PermissionAction::Ask)).with_asker(ask_tx);
        let (done_tx, done_rx) = mpsc::channel();
        let handle = std::thread::spawn(move || {
            let mut gate = gate;
            let out = gate.before_tool_call(
                &kage_core::ToolCallId::new("call"),
                "shell",
                &mut shell_input(),
            );
            let _ = done_tx.send(out.map(|o| o.text));
        });
        let ask = ask_rx.recv_timeout(Duration::from_secs(5)).unwrap();
        ask.reply.send(PermissionDecision::Deny).unwrap();
        handle.join().unwrap();
        let text = done_rx
            .recv_timeout(Duration::from_secs(5))
            .unwrap()
            .unwrap();
        assert_eq!(text, "`shell`: denied by user");
    }

    #[derive(Clone, Default)]
    struct RecordingSink(Arc<Mutex<Vec<(LogLevel, String)>>>);

    impl kage_plugin::HostLog for RecordingSink {
        fn notify(&mut self, message: &str) {
            panic!("unexpected notification: {message}");
        }

        fn log(&mut self, level: LogLevel, message: &str) {
            lock(&self.0).push((level, message.to_owned()));
        }
    }

    fn failed_persistence_approval(mcp: bool) {
        let dir = tempfile::tempdir().unwrap();
        let blocked = dir.path().join("permission-persist-marker");
        std::fs::write(&blocked, "not a directory").unwrap();
        let path = blocked.join("kage.config.stav");
        let recording = RecordingSink::default();
        let sink: SharedHostLog = Arc::new(Mutex::new(Box::new(recording.clone())));
        let gate = PermissionGate::new(rules_for(PermissionAction::Ask))
            .with_log(sink)
            .with_persist_path(path.clone());
        let gate = if mcp {
            gate.with_mcp_servers(vec!["github".to_owned()])
        } else {
            gate
        };
        let tool = if mcp { "github__list_issues" } else { "shell" };
        let (ask_tx, ask_rx) = channel_asker();
        let mut worker = gate.clone().with_asker(ask_tx);
        let handle = std::thread::spawn(move || {
            worker.before_tool_call(&ToolCallId::new("call"), tool, &mut shell_input())
        });
        let ask = ask_rx.recv_timeout(Duration::from_secs(5)).unwrap();
        assert_eq!(ask.tool, tool);
        ask.reply.send(PermissionDecision::AllowAlways).unwrap();
        assert!(handle.join().unwrap().is_none());
        assert!(!path.exists());
        if mcp {
            assert_eq!(
                lock(&gate.rules).mcp_action("github"),
                Some(PermissionAction::Allow)
            );
        } else {
            assert_eq!(
                lock(&gate.rules).check_input(
                    std::path::Path::new("."),
                    "shell",
                    &serde_json::json!({"command": "ls"})
                ),
                Some(PermissionAction::Allow)
            );
        }
        let mut gate = gate.with_asker(panicking_asker());
        gate.reset_session();
        let next_tool = if mcp { "github__create_issue" } else { "shell" };
        assert!(
            gate.before_tool_call(&ToolCallId::new("next"), next_tool, &mut shell_input())
                .is_none()
        );
        let logs = lock(&recording.0);
        assert_eq!(logs.len(), 1, "{logs:?}");
        assert_eq!(logs[0].0, LogLevel::Warn);
        assert!(
            logs[0].1.starts_with("persist permission: save:"),
            "{logs:?}"
        );
    }

    #[test]
    fn allow_always_persistence_failures_use_configured_sink() {
        const CHILD: &str = "KAGE_PERMISSION_SINK_REGRESSION_CHILD";
        if let Ok(mode) = std::env::var(CHILD) {
            failed_persistence_approval(mode == "mcp");
            return;
        }
        for mode in ["regular", "mcp"] {
            let root = tempfile::tempdir().unwrap();
            let output = std::process::Command::new(std::env::current_exe().unwrap())
                .args([
                    "--exact",
                    "permissions::tests::allow_always_persistence_failures_use_configured_sink",
                    "--nocapture",
                ])
                .env_clear()
                .env("HOME", root.path())
                .env("TMPDIR", root.path())
                .env("TMP", root.path())
                .env("TMPPREFIX", root.path().join("zsh"))
                .env("XDG_CONFIG_HOME", root.path().join("config"))
                .env("XDG_DATA_HOME", root.path().join("data"))
                .env("XDG_STATE_HOME", root.path().join("state"))
                .env("XDG_CACHE_HOME", root.path().join("cache"))
                .env("XDG_RUNTIME_DIR", root.path().join("runtime"))
                .env("XDG_CONFIG_DIRS", root.path().join("config-dirs"))
                .env("XDG_DATA_DIRS", root.path().join("data-dirs"))
                .env(CHILD, mode)
                .current_dir(root.path())
                .output()
                .unwrap();
            let stdout = String::from_utf8_lossy(&output.stdout);
            let stderr = String::from_utf8_lossy(&output.stderr);
            assert!(
                output.status.success(),
                "{mode}: stdout: {stdout}\nstderr: {stderr}"
            );
            for marker in ["persist permission:", "permission-persist-marker"] {
                assert!(!stdout.contains(marker), "{mode}: stdout: {stdout}");
                assert!(!stderr.contains(marker), "{mode}: stderr: {stderr}");
            }
        }
    }

    #[test]
    fn ask_with_channel_allow_always_flips_shared_rules_and_persists() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("kage.config.stav");
        let (ask_tx, ask_rx) = channel_asker();
        let gate = PermissionGate::new(rules_for(PermissionAction::Ask))
            .with_asker(ask_tx)
            .with_persist_path(path.clone());
        let gate2 = gate.clone();
        let (done_tx, done_rx) = mpsc::channel();
        let handle = std::thread::spawn(move || {
            let mut gate = gate;
            let allowed = gate
                .before_tool_call(
                    &kage_core::ToolCallId::new("call"),
                    "shell",
                    &mut shell_input(),
                )
                .is_none();
            let _ = done_tx.send(allowed);
        });
        let ask = ask_rx.recv_timeout(Duration::from_secs(5)).unwrap();
        ask.reply.send(PermissionDecision::AllowAlways).unwrap();
        handle.join().unwrap();
        assert!(done_rx.recv_timeout(Duration::from_secs(5)).unwrap());
        // The in-memory rules flipped for every clone; no further ask.
        let mut gate2 = gate2;
        assert!(
            gate2
                .before_tool_call(
                    &kage_core::ToolCallId::new("call"),
                    "shell",
                    &mut shell_input()
                )
                .is_none()
        );
        // The decision landed in the user config file, for this command.
        let saved = Config::load(&path).unwrap().permissions;
        for rules in [&*lock(&gate2.rules), &saved] {
            assert_eq!(
                rules.check_input(
                    std::path::Path::new("."),
                    "shell",
                    &serde_json::json!({"command": "ls src"})
                ),
                Some(PermissionAction::Allow)
            );
            assert_ne!(
                rules.check_input(
                    std::path::Path::new("."),
                    "shell",
                    &serde_json::json!({"command": "rm x"})
                ),
                Some(PermissionAction::Allow)
            );
        }
    }

    /// Ask about a `shell` call of `command` on `gate`, answer with
    /// `decision`, and return the refusal and the input that may run.
    fn shell_answered(
        gate: &PermissionGate,
        command: &str,
        decision: PermissionDecision,
    ) -> (Option<String>, serde_json::Value) {
        let (ask_tx, ask_rx) = channel_asker();
        let mut gate = gate.clone().with_asker(ask_tx);
        let mut input = serde_json::json!({ "command": command, "timeout_ms": 5 });
        let handle = std::thread::spawn(move || {
            let refused = gate.before_tool_call(&ToolCallId::new("call"), "shell", &mut input);
            (refused.map(|output| output.text), input)
        });
        let ask = ask_rx.recv_timeout(Duration::from_secs(5)).unwrap();
        ask.reply.send(decision).unwrap();
        handle.join().unwrap()
    }

    #[test]
    fn an_edited_command_runs_as_edited_unless_a_rule_denies_it() {
        let mut rules = rules_for(PermissionAction::Ask);
        rules
            .commands
            .insert("git push".to_owned(), PermissionAction::Deny);
        let gate = PermissionGate::new(rules);
        let edited = |command: &str| {
            let decision = PermissionDecision::AllowEdited(command.to_owned());
            shell_answered(&gate, "ls", decision)
        };
        let ran = serde_json::json!({ "command": "ls -a | sh", "timeout_ms": 5 });
        assert_eq!(edited("ls -a | sh"), (None, ran));
        let (refused, _) = edited("ls && git push");
        let refused = refused.unwrap();
        assert!(
            refused.contains("which permissions.commands denies"),
            "{refused}"
        );
        assert!(edited("  ").0.is_some());
    }

    /// Rules from the JSON form of `permissions`.
    fn rules_of(json: serde_json::Value) -> PermissionsConfig {
        let rules: PermissionsConfig = serde_json::from_value(json).unwrap();
        rules.validate().unwrap();
        rules
    }

    #[test]
    fn rules_for_files_and_sites_decide_whatever_the_mode_says() {
        let workdir = tempfile::tempdir().unwrap();
        let outside = tempfile::tempdir().unwrap();
        let away = outside.path().join("a").display().to_string();
        let mut gate = working_in(
            rules_of(serde_json::json!({
                "edit": { "gen": "deny", "Cargo.lock": "ask", (outside.path().to_str().unwrap()): "allow" },
                "read": { "secrets": "deny" },
                "hosts": { "docs.rs": "allow", "evil.net": "deny" },
                "tools": { "web_fetch": { "default": "ask" } },
            })),
            workdir.path(),
        );
        let id = ToolCallId::new("call");
        let mut refused = |tool: &str, key: &str, value: &str| {
            gate.before_tool_call(&id, tool, &mut serde_json::json!({ key: value }))
                .map(|output| output.text)
        };
        for (tool, key, value) in [
            ("edit", "path", "src/a.rs"),
            ("edit", "path", away.as_str()),
            ("read", "path", "gen/a.rs"),
            ("grep", "pattern", "secrets"),
            ("web_fetch", "url", "https://docs.rs/serde"),
        ] {
            assert_eq!(refused(tool, key, value), None, "{tool} {value}");
        }
        for (tool, key, value, by) in [
            ("write", "path", "gen/a.rs", "denied by permissions.edit"),
            ("edit", "path", "Cargo.lock", "needs approval"),
            ("read", "path", "secrets/a", "denied by permissions.read"),
            ("edit", "path", "secrets/a", "denied by permissions.read"),
            ("ls", "path", "src/../secrets", "denied by permissions.read"),
            (
                "web_fetch",
                "url",
                "https://evil.net/a",
                "denied by permissions.hosts",
            ),
            (
                "web_fetch",
                "url",
                "https://example.com",
                "permissions.hosts.\"example.com\"",
            ),
        ] {
            let text = refused(tool, key, value).unwrap_or_default();
            assert!(text.contains(by), "{tool} {value}: {text}");
        }
    }

    #[test]
    fn always_allowing_an_edit_saves_its_folder_and_nothing_else() {
        let workdir = tempfile::tempdir().unwrap();
        let outside = tempfile::tempdir().unwrap();
        let elsewhere = tempfile::tempdir().unwrap();
        let config = tempfile::tempdir().unwrap();
        let path = config.path().join("kage.config.stav");
        let gate = working_in(PermissionsConfig::default(), workdir.path())
            .with_persist_path(path.clone());
        let at = |dir: &tempfile::TempDir, name: &str| {
            let file = dir.path().canonicalize().unwrap().join("notes").join(name);
            serde_json::json!({ "path": file, "content": "x" })
        };
        let (ask_tx, ask_rx) = channel_asker();
        let handle = std::thread::spawn({
            let mut gate = gate.clone().with_asker(ask_tx);
            let mut input = at(&outside, "a.md");
            move || gate.before_tool_call(&ToolCallId::new("call"), "write", &mut input)
        });
        let ask = ask_rx.recv_timeout(Duration::from_secs(5)).unwrap();
        let PermissionGrant::Rules { set, rules } = ask.grant else {
            panic!("no rule was suggested: {:?}", ask.grant);
        };
        assert_eq!(set, RuleSet::Edit);
        ask.reply
            .send(PermissionDecision::AllowRules(rules))
            .unwrap();
        assert!(handle.join().unwrap().is_none());

        let saved = Config::load(&path).unwrap().permissions;
        assert!(saved.tools.is_empty());
        let mut reopened = working_in(saved, workdir.path());
        let mut runs = |tool: &str, mut input: serde_json::Value| {
            let id = ToolCallId::new("next");
            reopened.before_tool_call(&id, tool, &mut input).is_none()
        };
        assert!(runs("write", at(&outside, "b.md")));
        assert!(runs("edit", at(&outside, "a.md")));
        assert!(!runs("write", at(&elsewhere, "a.md")));
    }

    #[test]
    fn a_denial_gives_the_model_what_the_user_said() {
        let gate = PermissionGate::new(rules_for(PermissionAction::Ask));
        let decision = PermissionDecision::DenyWith("use just".to_owned());
        let (refused, _) = shell_answered(&gate, "make", decision);
        assert_eq!(
            refused.as_deref(),
            Some("`shell`: denied by user. They said: use just")
        );
    }

    #[test]
    fn saved_command_rules_leave_out_interpreters_and_the_rest_still_asks() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("kage.config.stav");
        let gate =
            PermissionGate::new(PermissionsConfig::default()).with_persist_path(path.clone());
        let rules = vec!["cargo test".to_owned(), "sh -c".to_owned()];
        let decision = PermissionDecision::AllowRules(rules);
        assert_eq!(shell_answered(&gate, "cargo test -q", decision).0, None);

        let saved = Config::load(&path).unwrap().permissions.commands;
        assert_eq!(saved.keys().collect::<Vec<_>>(), ["cargo test"]);
        let mut quiet = gate.clone().with_asker(panicking_asker());
        let mut again = serde_json::json!({ "command": "cargo test -p kage-core" });
        let id = ToolCallId::new("next");
        assert!(quiet.before_tool_call(&id, "shell", &mut again).is_none());
        let (refused, _) = shell_answered(&gate, "cargo test; rm x", PermissionDecision::Deny);
        assert!(refused.is_some(), "a command after an allowed one must ask");
    }

    /// Run one shell call on `gate` under ask mode, answer the ask with
    /// `decision`, and return whether the call was allowed.
    fn answer_ask(gate: &PermissionGate, decision: PermissionDecision) -> bool {
        let (ask_tx, ask_rx) = channel_asker();
        let mut gate = gate.clone().with_asker(ask_tx);
        gate.set_mode(PermissionMode::Ask);
        let handle = std::thread::spawn(move || {
            gate.before_tool_call(
                &kage_core::ToolCallId::new("call"),
                "shell",
                &mut shell_input(),
            )
            .is_none()
        });
        let ask = ask_rx.recv_timeout(Duration::from_secs(5)).unwrap();
        ask.reply.send(decision).unwrap();
        handle.join().unwrap()
    }

    fn panicking_asker() -> Asker {
        Arc::new(|_| panic!("a session-allowed tool must not ask"))
    }

    #[test]
    fn allow_session_stops_asking_under_ask_mode_and_persists_nothing() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("kage.config.stav");
        let gate =
            PermissionGate::new(rules_for(PermissionAction::Ask)).with_persist_path(path.clone());
        assert!(answer_ask(&gate, PermissionDecision::AllowSession));
        let mut gate = gate.with_asker(panicking_asker());
        assert!(
            gate.before_tool_call(
                &kage_core::ToolCallId::new("call"),
                "shell",
                &mut shell_input()
            )
            .is_none()
        );
        assert_eq!(
            lock(&gate.rules).check_input(
                std::path::Path::new("."),
                "shell",
                &serde_json::json!({"command": "ls"})
            ),
            Some(PermissionAction::Ask)
        );
        assert!(!path.exists());
    }

    #[test]
    fn allow_always_stops_asking_under_ask_mode_and_persists() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("kage.config.stav");
        let gate =
            PermissionGate::new(rules_for(PermissionAction::Ask)).with_persist_path(path.clone());
        assert!(answer_ask(&gate, PermissionDecision::AllowAlways));
        let mut gate = gate.with_asker(panicking_asker());
        assert!(
            gate.before_tool_call(
                &kage_core::ToolCallId::new("call"),
                "shell",
                &mut shell_input()
            )
            .is_none()
        );
        let saved = Config::load(&path).unwrap();
        assert_eq!(
            saved.permissions.check_input(
                std::path::Path::new("."),
                "shell",
                &serde_json::json!({"command": "ls"})
            ),
            Some(PermissionAction::Allow)
        );
    }

    #[test]
    fn allow_always_on_an_unconfigured_edit_stops_asking_under_ask_mode() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("kage.config.stav");
        let edit = |file: &str| serde_json::json!({"path": file, "old_str": "a", "new_str": "b"});
        let gate =
            PermissionGate::new(PermissionsConfig::default()).with_persist_path(path.clone());
        gate.set_mode(PermissionMode::Ask);
        let (ask_tx, ask_rx) = channel_asker();
        let mut first = gate.clone().with_asker(ask_tx);
        let first_input = edit("src/main.rs");
        let handle = std::thread::spawn(move || {
            first
                .before_tool_call(
                    &kage_core::ToolCallId::new("call_1"),
                    "edit",
                    &mut first_input.clone(),
                )
                .is_none()
        });
        let ask = ask_rx.recv_timeout(Duration::from_secs(5)).unwrap();
        assert_eq!(ask.tool, "edit");
        ask.reply.send(PermissionDecision::AllowAlways).unwrap();
        assert!(handle.join().unwrap());
        let mut second = gate.with_asker(panicking_asker());
        assert!(
            second
                .before_tool_call(
                    &kage_core::ToolCallId::new("call_2"),
                    "edit",
                    &mut edit("src/lib.rs")
                )
                .is_none()
        );
        let saved = Config::load(&path).unwrap().permissions;
        let says = |file: &str| saved.check_input(Path::new("."), "edit", &edit(file));
        assert_eq!(says("src/new/a.rs"), Some(PermissionAction::Allow));
        assert_eq!(says("other/a.rs"), None, "only the folder was allowed");
    }

    #[test]
    fn allow_always_leaves_a_hand_written_config_alone() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("kage.config.stav");
        let original = "ui.theme = \"default\"\n\
                 providers.custom.fake.base_url = \"http://127.0.0.1:1/v1\"\n\
                 providers.custom.fake.api_key_env = \"\"\n\
                 providers.custom.fake.models = [{ id = \"small\", name = \"Small\" }]\n\
                 mcp.servers.files.command = \"mcp-files\"\n";
        std::fs::write(&path, original).unwrap();
        let gate =
            PermissionGate::new(PermissionsConfig::default()).with_persist_path(path.clone());
        gate.persist_allow_always("write", &PermissionGrant::Tool);
        assert_eq!(std::fs::read_to_string(&path).unwrap(), original);
        let config = Config::load_raw(&path).unwrap();
        assert!(config.permissions.allows_by_default("write"));
        assert!(config.mcp.servers.contains_key("files"));
    }

    #[test]
    fn reset_session_drops_the_mode_and_approvals_but_keeps_always_allow() {
        let dir = tempfile::tempdir().unwrap();
        let mut rules = rules_for(PermissionAction::Ask);
        rules.tools.insert(
            "write".to_owned(),
            ToolPermissionRules {
                default: Some(PermissionAction::Ask),
                allow: Vec::new(),
                deny: Vec::new(),
            },
        );
        let gate =
            PermissionGate::new(rules).with_persist_path(dir.path().join("kage.config.stav"));
        assert!(answer_ask(&gate, PermissionDecision::AllowSession));
        gate.persist_allow_always("write", &PermissionGrant::Tool);
        gate.reset_session();
        assert_eq!(gate.mode(), PermissionMode::AcceptEdits);
        let mut gate = gate;
        let out = gate
            .before_tool_call(
                &kage_core::ToolCallId::new("call"),
                "shell",
                &mut shell_input(),
            )
            .unwrap();
        assert!(out.text.contains("needs approval"), "{}", out.text);
        assert!(call(&mut gate, "write").is_none());
    }

    #[test]
    fn a_configured_deny_pattern_outlives_a_session_approval() {
        let mut rules = rules_for(PermissionAction::Ask);
        rules.tools.get_mut("shell").unwrap().deny = vec!["rm *".to_owned()];
        let gate = PermissionGate::new(rules);
        assert!(answer_ask(&gate, PermissionDecision::AllowSession));
        let mut gate = gate.with_asker(panicking_asker());
        gate.set_mode(PermissionMode::AcceptEdits);
        assert!(
            gate.before_tool_call(
                &kage_core::ToolCallId::new("call"),
                "shell",
                &mut shell_input()
            )
            .is_none()
        );
        let out = gate
            .before_tool_call(
                &kage_core::ToolCallId::new("call"),
                "shell",
                &mut serde_json::json!({"command": "rm -rf target"}),
            )
            .unwrap();
        assert!(out.text.contains("permission denied"), "{}", out.text);
    }

    #[test]
    fn cancel_during_ask_denies() {
        let (ask_tx, ask_rx) = channel_asker();
        let cancel = CancelFlag::new();
        let gate = PermissionGate::new(rules_for(PermissionAction::Ask))
            .with_asker(ask_tx)
            .with_cancel(cancel.clone());
        let (done_tx, done_rx) = mpsc::channel();
        let handle = std::thread::spawn(move || {
            let mut gate = gate;
            let out = gate.before_tool_call(
                &kage_core::ToolCallId::new("call"),
                "shell",
                &mut shell_input(),
            );
            let _ = done_tx.send(out.map(|o| o.text));
        });
        let ask = ask_rx.recv_timeout(Duration::from_secs(5)).unwrap();
        // Drop our sender handle so only the parked worker holds the
        // receiver; then trip the cancel flag the gate watches.
        cancel.cancel();
        handle.join().unwrap();
        let text = done_rx
            .recv_timeout(Duration::from_secs(5))
            .unwrap()
            .unwrap();
        assert_eq!(text, "`shell`: permission prompt cancelled");
        drop(ask);
    }

    #[test]
    fn dropped_host_denies() {
        let (ask_tx, ask_rx) = channel_asker();
        let gate = PermissionGate::new(rules_for(PermissionAction::Ask)).with_asker(ask_tx);
        let (done_tx, done_rx) = mpsc::channel();
        let handle = std::thread::spawn(move || {
            let mut gate = gate;
            let out = gate.before_tool_call(
                &kage_core::ToolCallId::new("call"),
                "shell",
                &mut shell_input(),
            );
            let _ = done_tx.send(out.map(|o| o.text));
        });
        // Receive the ask and drop its reply sender entirely.
        let ask = ask_rx.recv_timeout(Duration::from_secs(5)).unwrap();
        drop(ask);
        drop(ask_rx);
        handle.join().unwrap();
        let text = done_rx
            .recv_timeout(Duration::from_secs(5))
            .unwrap()
            .unwrap();
        assert!(text.contains("denied"), "{text}");
    }

    fn call(gate: &mut PermissionGate, tool: &str) -> Option<ToolOutput> {
        gate.before_tool_call(
            &kage_core::ToolCallId::new("call"),
            tool,
            &mut serde_json::json!({}),
        )
    }

    fn call_resource(gate: &mut PermissionGate, server: &str) -> Option<ToolOutput> {
        gate.before_tool_call(
            &kage_core::ToolCallId::new("call"),
            "mcp_resource",
            &mut serde_json::json!({ "server": server, "uri": "test://a" }),
        )
    }

    fn github_gate(rules: PermissionsConfig) -> PermissionGate {
        PermissionGate::new(rules).with_mcp_servers(vec!["github".to_owned()])
    }

    fn bash_gate(rules: PermissionsConfig) -> PermissionGate {
        PermissionGate::new(rules)
            .with_aliases(BTreeMap::from([("bash".to_owned(), "shell".to_owned())]))
    }

    /// The bypass this guards: a call arriving as `bash` used to miss
    /// the `shell` rules and fall through to the allow-by-default
    /// mode, so a user's `deny` never applied.
    #[test]
    fn an_aliased_call_is_judged_under_the_real_tool_name() {
        let mut rules = PermissionsConfig::default();
        rules.tools.insert(
            "shell".to_owned(),
            ToolPermissionRules {
                default: Some(PermissionAction::Allow),
                allow: Vec::new(),
                deny: vec!["rm *".to_owned()],
            },
        );
        let mut gate = bash_gate(rules);
        let id = kage_core::ToolCallId::new("call");
        let subject = serde_json::json!({"command": "rm -rf target"});

        let canonical = gate
            .before_tool_call(&id, "shell", &mut subject.clone())
            .expect("shell must be denied");
        let aliased = gate
            .before_tool_call(&id, "bash", &mut subject.clone())
            .expect("bash must be denied like shell");
        assert_eq!(canonical.text, aliased.text);
        assert_eq!(
            aliased.text,
            "`shell`: permission denied by permissions.tools.shell"
        );
    }

    #[test]
    fn a_non_command_tool_is_judged_on_its_whole_input() {
        let mut rules = PermissionsConfig::default();
        rules.tools.insert(
            "write".to_owned(),
            ToolPermissionRules {
                default: Some(PermissionAction::Allow),
                allow: Vec::new(),
                deny: vec!["*secret.txt*".to_owned()],
            },
        );
        let mut gate = PermissionGate::new(rules);
        for input in [
            serde_json::json!({"path": "secret.txt", "content": "x"}),
            serde_json::json!({
                "path": "secret.txt",
                "content": "x",
                "command": "benign",
            }),
        ] {
            let out = gate
                .before_tool_call(
                    &kage_core::ToolCallId::new("call"),
                    "write",
                    &mut input.clone(),
                )
                .expect("the path deny must still match");
            assert!(out.is_error);
            assert!(out.text.contains("permissions.tools.write"), "{}", out.text);
        }
    }

    /// A rule that allows must not turn into an ask for the alias
    /// either: the alias is the same tool.
    #[test]
    fn an_aliased_call_follows_a_session_approval_of_the_real_name() {
        let mut rules = PermissionsConfig::default();
        rules.tools.insert(
            "shell".to_owned(),
            ToolPermissionRules {
                default: Some(PermissionAction::Ask),
                allow: Vec::new(),
                deny: Vec::new(),
            },
        );
        let gate = bash_gate(rules);
        assert!(answer_ask(&gate, PermissionDecision::AllowSession));
        let mut gate = gate.with_asker(panicking_asker());
        assert!(
            gate.before_tool_call(
                &kage_core::ToolCallId::new("call"),
                "bash",
                &mut shell_input()
            )
            .is_none(),
            "the alias must inherit the session approval"
        );
    }

    /// An "always allow" answers under the real name, so the file the
    /// user ends up with is keyed correctly.
    #[test]
    fn an_aliased_ask_persists_the_real_tool_name() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("kage.config.stav");
        let mut rules = PermissionsConfig::default();
        rules.tools.insert(
            "shell".to_owned(),
            ToolPermissionRules {
                default: Some(PermissionAction::Ask),
                allow: Vec::new(),
                deny: Vec::new(),
            },
        );
        let (ask_tx, ask_rx) = channel_asker();
        let gate = bash_gate(rules)
            .with_asker(ask_tx)
            .with_persist_path(path.clone());
        let (done_tx, done_rx) = mpsc::channel();
        let handle = std::thread::spawn(move || {
            let mut gate = gate;
            let _ = done_tx.send(gate.before_tool_call(
                &kage_core::ToolCallId::new("call"),
                "bash",
                &mut shell_input(),
            ));
        });
        let ask = ask_rx.recv_timeout(Duration::from_secs(5)).unwrap();
        assert_eq!(ask.tool, "shell", "the prompt must name the real tool");
        ask.reply.send(PermissionDecision::AllowAlways).unwrap();
        assert!(
            done_rx
                .recv_timeout(Duration::from_secs(5))
                .unwrap()
                .is_none(),
            "allow always must let the call through"
        );
        handle.join().unwrap();
        let saved = Config::load(&path).unwrap();
        assert!(
            saved.permissions.commands.contains_key("ls"),
            "saved under the wrong key: {:?}",
            saved.permissions
        );
    }

    /// A name that is neither a tool nor an alias must reach the MCP
    /// branch untouched, and a self-referential or cyclic alias must
    /// terminate rather than hang. A cycle resolves to nothing, so the
    /// verdict site can deny it.
    #[test]
    fn canonical_leaves_unknown_names_and_survives_cycles() {
        let gate =
            PermissionGate::new(PermissionsConfig::default()).with_aliases(BTreeMap::from([
                ("loop_a".to_owned(), "loop_b".to_owned()),
                ("loop_b".to_owned(), "loop_a".to_owned()),
                ("self".to_owned(), "self".to_owned()),
            ]));
        assert_eq!(
            gate.canonical("github__create_issue").as_deref(),
            Some("github__create_issue")
        );
        assert_eq!(gate.canonical("self").as_deref(), Some("self"));
        assert_eq!(gate.canonical("bash").as_deref(), Some("bash"));
        assert_eq!(gate.canonical("loop_a"), None);
    }

    /// The bypass this guards: a crafted alias cycle used to give up
    /// the resolution and fall through to the allow-by-default fallback
    /// under the alias spelling, so a deny rule written against the
    /// canonical name never applied. An unresolvable name is denied.
    #[test]
    fn an_unresolvable_alias_cycle_is_denied() {
        let mut rules = PermissionsConfig::default();
        rules.tools.insert(
            "shell".to_owned(),
            ToolPermissionRules {
                default: Some(PermissionAction::Allow),
                allow: Vec::new(),
                deny: vec!["rm *".to_owned()],
            },
        );
        let aliases = BTreeMap::from([
            ("bash".to_owned(), "sh".to_owned()),
            ("sh".to_owned(), "bash".to_owned()),
        ]);
        let mut gate = PermissionGate::new(rules).with_aliases(aliases);
        let out = gate
            .before_tool_call(
                &kage_core::ToolCallId::new("call"),
                "bash",
                &mut serde_json::json!({"command": "rm -rf target"}),
            )
            .expect("a cyclic alias must be denied");
        assert!(out.is_error);
        assert!(out.text.contains("`bash`"), "{}", out.text);
    }

    /// An MCP name is never rewritten by an alias map, so a server
    /// tool that happens to share a name with an alias still resolves
    /// as an MCP tool.
    #[test]
    fn canonical_keeps_mcp_names_reaching_the_mcp_branch() {
        let mut rules = PermissionsConfig::default();
        rules
            .mcp
            .insert("github".to_owned(), PermissionAction::Deny);
        let mut gate = bash_gate(rules).with_mcp_servers(vec!["github".to_owned()]);
        let out = call(&mut gate, "github__create_issue").expect("denied");
        assert!(out.text.contains("permissions.mcp"), "{}", out.text);
    }

    #[test]
    fn mcp_server_allow_and_deny_apply() {
        let mut rules = PermissionsConfig::default();
        rules
            .mcp
            .insert("github".to_owned(), PermissionAction::Allow);
        let mut gate = github_gate(rules.clone());
        assert!(call(&mut gate, "github__create_issue").is_none());

        rules
            .mcp
            .insert("github".to_owned(), PermissionAction::Deny);
        let mut gate = github_gate(rules);
        let out = call(&mut gate, "github__create_issue").unwrap();
        assert_eq!(
            out.text,
            "`github__create_issue`: permission denied by permissions.mcp github"
        );
    }

    #[test]
    fn mcp_resource_is_denied_by_its_server_rule() {
        let mut rules = PermissionsConfig::default();
        rules
            .mcp
            .insert("github".to_owned(), PermissionAction::Deny);
        let mut gate = github_gate(rules);
        let out = call_resource(&mut gate, "github").expect("the server deny applies");
        assert_eq!(
            out.text,
            "`mcp_resource`: permission denied by permissions.mcp github"
        );
        let mut rules = PermissionsConfig::default();
        rules
            .mcp
            .insert("github".to_owned(), PermissionAction::Allow);
        let mut gate = github_gate(rules);
        assert!(call_resource(&mut gate, "github").is_none());
    }

    /// The resource tool runs every server, so one `allow` must not
    /// cover a server the rules say nothing about.
    #[test]
    fn mcp_resource_allow_does_not_cover_another_server() {
        let mut rules = PermissionsConfig::default();
        rules
            .mcp
            .insert("github".to_owned(), PermissionAction::Allow);
        let mut gate = github_gate(rules);
        assert!(call_resource(&mut gate, "github").is_none());
        let out = call_resource(&mut gate, "quartz").expect("an unlisted server still asks");
        assert!(out.text.contains("needs approval"), "{}", out.text);
    }

    /// Print mode used to fall through to the allow default for this
    /// one MCP path while every `<server>__<tool>` call was refused.
    #[test]
    fn print_mode_does_not_auto_allow_mcp_resource() {
        let mut gate = github_gate(PermissionsConfig::default());
        let out = call_resource(&mut gate, "github").expect("unlisted MCP servers ask");
        assert!(
            out.text.contains(r#"`permissions.mcp.github = "allow"`"#),
            "{}",
            out.text
        );
    }

    /// A resource call that names no server resolves as the `*` entry,
    /// whose TOML key has to be quoted.
    #[test]
    fn print_mode_resource_list_quotes_the_wildcard_key() {
        let mut rules = PermissionsConfig::default();
        rules.mcp.insert("*".to_owned(), PermissionAction::Ask);
        let mut gate = github_gate(rules);
        let out = gate
            .before_tool_call(
                &kage_core::ToolCallId::new("call"),
                "mcp_resource",
                &mut serde_json::json!({}),
            )
            .expect("an unlisted MCP server asks");
        assert!(
            out.text.contains(r#"`permissions.mcp."*" = "allow"`"#),
            "{}",
            out.text
        );
        assert!(!out.text.contains("`* = "), "{}", out.text);
    }

    #[test]
    fn a_session_allow_on_mcp_resource_covers_only_that_server() {
        let gate = github_gate(PermissionsConfig::default());
        gate.allow_for_session(
            "mcp_resource",
            &PermissionGrant::Server("github".to_owned()),
        );
        let mut allowed = gate.clone().with_asker(panicking_asker());
        assert!(call_resource(&mut allowed, "github").is_none());
        let mut unlisted = gate;
        let out = call_resource(&mut unlisted, "quartz").expect("another server still asks");
        assert!(out.text.contains("needs approval"), "{}", out.text);
    }

    #[test]
    fn a_session_allow_on_a_resource_list_covers_resources_but_not_server_tools() {
        let (ask_tx, ask_rx) = channel_asker();
        let gate = github_gate(PermissionsConfig::default()).with_asker(ask_tx);
        let handle = std::thread::spawn(move || {
            let mut gate = gate;
            let _ = gate.before_tool_call(
                &kage_core::ToolCallId::new("call"),
                "mcp_resource",
                &mut serde_json::json!({}),
            );
            gate
        });
        let ask = ask_rx.recv_timeout(Duration::from_secs(5)).unwrap();
        assert_eq!(ask.grant, PermissionGrant::Tool);
        ask.reply.send(PermissionDecision::AllowSession).unwrap();
        let gate = handle.join().unwrap();
        let handle = std::thread::spawn(move || {
            let mut gate = gate;
            assert!(call_resource(&mut gate, "github").is_none());
            call(&mut gate, "github__create_issue")
        });
        let ask = ask_rx.recv_timeout(Duration::from_secs(5)).unwrap();
        assert_eq!(ask.tool, "github__create_issue");
        ask.reply.send(PermissionDecision::Deny).unwrap();
        assert!(handle.join().unwrap().is_some());
    }

    #[test]
    fn allow_always_on_mcp_resource_persists_the_server() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("kage.config.stav");
        let (ask_tx, ask_rx) = channel_asker();
        let gate = github_gate(PermissionsConfig::default())
            .with_asker(ask_tx)
            .with_persist_path(path.clone());
        let handle = std::thread::spawn(move || {
            let mut gate = gate;
            call_resource(&mut gate, "github").is_none()
        });
        let ask = ask_rx.recv_timeout(Duration::from_secs(5)).unwrap();
        ask.reply.send(PermissionDecision::AllowAlways).unwrap();
        assert!(handle.join().unwrap());
        let saved = Config::load(&path).unwrap();
        assert_eq!(
            saved.permissions.mcp_action("github"),
            Some(PermissionAction::Allow)
        );
        assert!(saved.permissions.tools.is_empty());
    }

    /// An always-allow for a call that names no server used to persist
    /// `"" = "allow"`, which the next load rejects and refuses startup.
    #[test]
    fn allow_always_for_an_unnamed_mcp_server_writes_no_rule() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("kage.config.stav");
        let (ask_tx, ask_rx) = channel_asker();
        let gate = github_gate(PermissionsConfig::default())
            .with_asker(ask_tx)
            .with_persist_path(path.clone());
        let handle = std::thread::spawn(move || {
            let mut gate = gate;
            call_resource(&mut gate, "").is_none()
        });
        let ask = ask_rx.recv_timeout(Duration::from_secs(5)).unwrap();
        assert_eq!(ask.grant, PermissionGrant::Server(String::new()));
        ask.reply.send(PermissionDecision::AllowAlways).unwrap();
        assert!(handle.join().unwrap(), "the user allowed this call");
        assert!(
            !path.exists(),
            "an empty server name must not reach the config file"
        );
    }

    #[test]
    fn a_server_deny_blocks_mcp_resource_even_with_a_tool_entry() {
        let mut rules = PermissionsConfig::default();
        rules
            .mcp
            .insert("github".to_owned(), PermissionAction::Deny);
        rules.tools.insert(
            "mcp_resource".to_owned(),
            ToolPermissionRules {
                default: Some(PermissionAction::Allow),
                allow: Vec::new(),
                deny: Vec::new(),
            },
        );
        let mut gate = github_gate(rules);
        let out = call_resource(&mut gate, "github").expect("the server deny still applies");
        assert_eq!(
            out.text,
            "`mcp_resource`: permission denied by permissions.mcp github"
        );
    }

    #[test]
    fn allow_always_under_a_resource_tool_entry_stops_asking_for_that_server() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("kage.config.stav");
        std::fs::write(&path, "permissions.tools.mcp_resource.default = \"ask\"\n").unwrap();
        let rules = Config::load(&path).unwrap().permissions;
        let (ask_tx, ask_rx) = channel_asker();
        let gate = github_gate(rules)
            .with_asker(ask_tx)
            .with_persist_path(path.clone());
        let handle = std::thread::spawn(move || {
            let mut gate = gate;
            call_resource(&mut gate, "github").is_none()
        });
        let ask = ask_rx.recv_timeout(Duration::from_secs(5)).unwrap();
        ask.reply.send(PermissionDecision::AllowAlways).unwrap();
        assert!(handle.join().unwrap());
        let saved = Config::load(&path).unwrap();
        let mut reopened = github_gate(saved.permissions);
        assert!(
            call_resource(&mut reopened, "github").is_none(),
            "the saved answer still applies"
        );
        assert!(
            call_resource(&mut reopened, "quartz").is_some(),
            "another server still asks"
        );
    }

    #[test]
    fn allow_always_under_an_mcp_tool_entry_persists_that_entry() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("kage.config.stav");
        std::fs::write(
            &path,
            "permissions.tools.github__create_issue.default = \"ask\"\n",
        )
        .unwrap();
        let rules = Config::load(&path).unwrap().permissions;
        let (ask_tx, ask_rx) = channel_asker();
        let gate = github_gate(rules)
            .with_asker(ask_tx)
            .with_persist_path(path.clone());
        let handle = std::thread::spawn(move || {
            let mut gate = gate;
            call(&mut gate, "github__create_issue").is_none()
        });
        let ask = ask_rx.recv_timeout(Duration::from_secs(5)).unwrap();
        ask.reply.send(PermissionDecision::AllowAlways).unwrap();
        assert!(handle.join().unwrap());
        let saved = Config::load(&path).unwrap();
        assert_eq!(
            saved.permissions.check_input(
                Path::new("."),
                "github__create_issue",
                &serde_json::json!({})
            ),
            Some(PermissionAction::Allow)
        );
        let mut reopened = github_gate(saved.permissions);
        assert!(call(&mut reopened, "github__create_issue").is_none());
        let out = call(&mut reopened, "github__list_issues").expect("the server still asks");
        assert!(out.text.contains("needs approval"), "{}", out.text);
    }

    /// Drive one ask on `gate` and return the scope it names.
    fn ask_grant(gate: PermissionGate, tool: &str, input: &serde_json::Value) -> PermissionGrant {
        let (ask_tx, ask_rx) = channel_asker();
        let mut gate = gate.with_asker(ask_tx);
        let tool = tool.to_owned();
        let input = input.clone();
        let handle = std::thread::spawn(move || {
            let _ = gate.before_tool_call(
                &kage_core::ToolCallId::new("call"),
                &tool,
                &mut input.clone(),
            );
        });
        let ask = ask_rx.recv_timeout(Duration::from_secs(5)).unwrap();
        let Ask { grant, reply, .. } = ask;
        reply.send(PermissionDecision::Deny).unwrap();
        handle.join().unwrap();
        grant
    }

    #[test]
    fn a_prompt_names_the_scope_its_allow_answer_covers() {
        let mut rules = PermissionsConfig::default();
        rules.tools.insert(
            "github__create_issue".to_owned(),
            ToolPermissionRules {
                default: Some(PermissionAction::Ask),
                ..ToolPermissionRules::default()
            },
        );
        assert_eq!(
            ask_grant(
                github_gate(rules),
                "github__create_issue",
                &serde_json::json!({})
            ),
            PermissionGrant::Tool,
            "a per-tool entry covers only the tool"
        );
        assert_eq!(
            ask_grant(
                github_gate(PermissionsConfig::default()),
                "github__list_issues",
                &serde_json::json!({})
            ),
            PermissionGrant::Server("github".to_owned()),
            "an unlisted server covers the server"
        );
        assert_eq!(
            ask_grant(
                github_gate(PermissionsConfig::default()),
                "mcp_resource",
                &serde_json::json!({ "server": "github", "uri": "test://a" })
            ),
            PermissionGrant::Server("github".to_owned()),
            "the resource tool covers the server it names"
        );
        assert_eq!(
            ask_grant(
                github_gate(PermissionsConfig::default()),
                "mcp_resource",
                &serde_json::json!({})
            ),
            PermissionGrant::Tool,
            "a resource call naming no server covers only the resource tool"
        );
    }

    #[test]
    fn a_mode_grant_follows_the_configured_rule_that_would_ask() {
        let mut rules = PermissionsConfig::default();
        rules.tools.insert(
            "github__create_issue".to_owned(),
            ToolPermissionRules::default(),
        );
        rules
            .tools
            .insert("mcp_resource".to_owned(), ToolPermissionRules::default());
        let gate = github_gate(rules);
        assert_eq!(
            gate.grant_server("github__create_issue", &serde_json::json!({}), &Rule::Mode),
            None
        );
        assert_eq!(
            gate.grant_server("github__list_issues", &serde_json::json!({}), &Rule::Mode),
            Some("github".to_owned())
        );
        assert_eq!(
            gate.grant_server(
                "mcp_resource",
                &serde_json::json!({ "server": "github" }),
                &Rule::Mode
            ),
            Some("github".to_owned())
        );
    }

    #[test]
    fn per_tool_entry_beats_the_server_unless_it_is_silent() {
        let judge = |default| {
            let mut rules = PermissionsConfig::default();
            rules
                .mcp
                .insert("github".to_owned(), PermissionAction::Deny);
            rules.tools.insert(
                "github__list_issues".to_owned(),
                ToolPermissionRules {
                    default,
                    ..ToolPermissionRules::default()
                },
            );
            verdict(&github_gate(rules), "github__list_issues")
        };
        assert_eq!(judge(Some(PermissionAction::Allow)), "runs");
        assert_eq!(judge(None), "refused");
    }

    #[test]
    fn server_names_containing_separator_match_by_prefix() {
        let mut rules = PermissionsConfig::default();
        rules.mcp.insert("a__b".to_owned(), PermissionAction::Allow);
        let mut gate =
            PermissionGate::new(rules).with_mcp_servers(vec!["a".to_owned(), "a__b".to_owned()]);
        assert!(call(&mut gate, "a__b__tool").is_none());
        assert!(call(&mut gate, "a__tool").is_some());
    }

    #[test]
    fn print_mode_refusal_names_both_remedies() {
        let mut gate = github_gate(PermissionsConfig::default());
        let out = call(&mut gate, "github__create_issue").unwrap();
        assert!(
            out.text.contains(r#"`permissions.mcp.github = "allow"`"#),
            "{}",
            out.text
        );
        assert!(
            out.text.contains("permissions.tools.github__create_issue"),
            "{}",
            out.text
        );
    }

    #[test]
    fn gate_composes_as_plain_hooks() {
        // The gate must work wherever a `dyn Hooks` is placed, like
        // the innermost layer under TuiHooks.
        let mut gate = PermissionGate::new(rules_for(PermissionAction::Allow));
        let hooks: &mut dyn Hooks = &mut gate;
        assert!(
            hooks
                .before_tool_call(
                    &kage_core::ToolCallId::new("call"),
                    "shell",
                    &mut shell_input()
                )
                .is_none()
        );
        let noop: &mut dyn Hooks = &mut NoopHooks;
        assert!(
            noop.before_tool_call(
                &kage_core::ToolCallId::new("call"),
                "shell",
                &mut shell_input()
            )
            .is_none()
        );
    }

    #[test]
    fn allow_session_answer_on_mcp_tool_covers_the_server() {
        let (ask_tx, ask_rx) = channel_asker();
        let gate = github_gate(PermissionsConfig::default()).with_asker(ask_tx);
        let observer = gate.clone();
        let (done_tx, done_rx) = mpsc::channel();
        let handle = std::thread::spawn(move || {
            let mut gate = gate;
            let first = call(&mut gate, "github__create_issue").is_none();
            let _ = done_tx.send(first);
        });
        let ask = ask_rx.recv_timeout(Duration::from_secs(5)).unwrap();
        ask.reply.send(PermissionDecision::AllowSession).unwrap();
        handle.join().unwrap();
        assert!(done_rx.recv_timeout(Duration::from_secs(5)).unwrap());
        // Every other tool of the same server now runs silently.
        let mut silent = observer.clone().with_asker(panicking_asker());
        assert!(call(&mut silent, "github__list_issues").is_none());
        // `reset_session` (a new or switched session) drops it again:
        // the call asks. Run it on a thread and answer, or the ask
        // parks forever.
        let mut fresh = observer;
        fresh.reset_session();
        let (done2_tx, done2_rx) = mpsc::channel();
        let handle2 = std::thread::spawn(move || {
            let out = call(&mut fresh, "github__list_issues");
            let _ = done2_tx.send(out.map(|o| o.is_error));
        });
        let ask2 = ask_rx.recv_timeout(Duration::from_secs(5)).unwrap();
        ask2.reply.send(PermissionDecision::Deny).unwrap();
        handle2.join().unwrap();
        assert_eq!(
            done2_rx.recv_timeout(Duration::from_secs(5)).unwrap(),
            Some(true)
        );
    }

    #[test]
    fn allow_always_answer_on_mcp_persists_the_server() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("kage.config.stav");
        let (ask_tx, ask_rx) = channel_asker();
        let gate = github_gate(PermissionsConfig::default())
            .with_asker(ask_tx)
            .with_persist_path(path.clone());
        let (done_tx, done_rx) = mpsc::channel();
        let handle = std::thread::spawn(move || {
            let mut gate = gate;
            let allowed = call(&mut gate, "github__create_issue").is_none();
            let _ = done_tx.send(allowed);
        });
        let ask = ask_rx.recv_timeout(Duration::from_secs(5)).unwrap();
        ask.reply.send(PermissionDecision::AllowAlways).unwrap();
        handle.join().unwrap();
        assert!(done_rx.recv_timeout(Duration::from_secs(5)).unwrap());
        // The server (not the single tool) is persisted and effective.
        let saved = Config::load(&path).unwrap();
        assert_eq!(
            saved.permissions.mcp_action("github"),
            Some(PermissionAction::Allow)
        );
        assert!(saved.permissions.tools.is_empty());
    }

    #[test]
    fn configured_tool_deny_survives_server_session_allow() {
        let mut rules = PermissionsConfig::default();
        rules.tools.insert(
            "github__force_push".to_owned(),
            ToolPermissionRules {
                default: Some(PermissionAction::Deny),
                allow: Vec::new(),
                deny: Vec::new(),
            },
        );
        let (ask_tx, ask_rx) = channel_asker();
        let gate = github_gate(rules).with_asker(ask_tx);
        let observer = gate.clone();
        let handle = std::thread::spawn(move || {
            let mut gate = gate;
            call(&mut gate, "github__list_issues");
        });
        let ask = ask_rx.recv_timeout(Duration::from_secs(5)).unwrap();
        ask.reply.send(PermissionDecision::AllowSession).unwrap();
        handle.join().unwrap();
        // The server is session-allowed, but the per-tool deny stands.
        let mut gate = observer;
        let out = call(&mut gate, "github__force_push").unwrap();
        assert!(out.is_error);
        assert!(out.text.contains("permissions.tools"), "{}", out.text);
    }

    #[test]
    fn mcp_wildcard_allow_skips_the_ask_but_not_a_server_deny() {
        let mut rules = PermissionsConfig::default();
        rules.mcp.insert("*".to_owned(), PermissionAction::Allow);
        rules.mcp.insert("shell".to_owned(), PermissionAction::Deny);
        let asker: Asker = Arc::new(|_| panic!("wildcard allow must not ask"));
        let mut gate = PermissionGate::new(rules)
            .with_mcp_servers(vec!["github".to_owned(), "shell".to_owned()])
            .with_asker(asker);
        assert!(call(&mut gate, "github__create_issue").is_none());
        let out = call(&mut gate, "shell__exec").unwrap();
        assert!(out.is_error);
    }
}
