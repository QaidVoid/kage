//! What an external agent that acts as a model may do.
//!
//! Such an agent runs its own tools and asks kage first. Nobody is there
//! to ask in turn, so the `permissions` of its `acp.agents.<name>` entry
//! decide, and whatever they do not allow is denied. The user's own
//! `permissions` are checked as well: what they deny to kage's tools
//! stays denied to the agent's.

use std::path::{Component, Path};

use kage_core::config::AcpAgent;
use kage_core::permissions::{PermissionAction, PermissionsConfig};
use serde_json::{Value, json};

use crate::acp::{RequestPermissionRequest, ToolCallContent, ToolKind};

/// The input fields agents name a file in.
const PATH_FIELDS: [&str; 12] = [
    "path",
    "file_path",
    "filePath",
    "notebook_path",
    "source",
    "destination",
    "old_path",
    "new_path",
    "oldPath",
    "newPath",
    "src",
    "dst",
];

/// The input fields agents put a shell command in.
const COMMAND_FIELDS: [&str; 2] = ["command", "cmd"];

/// The characters that let one shell line run more than one command, or
/// write to a file. Parentheses run a command in zsh and fish.
const SHELL_CONTROL: [char; 11] = [';', '&', '|', '`', '$', '<', '>', '(', ')', '\n', '\r'];

/// Whether `agent`, configured as `name`, may do what `req` asks.
///
/// # Errors
///
/// Why it may not, in words for the user.
pub(crate) fn check(
    name: &str,
    agent: &AcpAgent,
    own: &PermissionsConfig,
    workdir: &Path,
    req: &RequestPermissionRequest,
) -> Result<(), String> {
    let kind = req.tool_call.kind.unwrap_or_default();
    let title = req.tool_call.title.as_deref().unwrap_or("a tool call");
    let title: String = title.chars().take(200).collect();
    let key = kind_name(kind);
    let Some(subjects) = subjects(req) else {
        return Err(format!(
            "kage denied `{title}`: it names a command kage cannot read"
        ));
    };
    if subjects
        .iter()
        .any(|subject| subject.denied_by(own, workdir, kind))
    {
        return Err(format!("kage denied `{title}`: your `permissions` deny it"));
    }
    for key in [key, "execute", "fetch"] {
        let Some(rules) = agent.permissions.get(key) else {
            continue;
        };
        let judged =
            |subject: &&Subject| key == kind_name(kind) || subject.kind_name() == Some(key);
        if subjects
            .iter()
            .filter(judged)
            .any(|s| rules.denies(s.text()))
        {
            return Err(format!(
                "kage denied `{title}`: a `deny` pattern of `acp.agents.{name}.permissions.{key}` matches"
            ));
        }
    }
    let allowed = agent.permissions.get(key).is_some_and(|rules| {
        let says_what = subjects.iter().any(|subject| subject.is_judged_as(kind));
        if rules.allows_everything() {
            return says_what || (rules.deny.is_empty() && !own_restricts(own, kind));
        }
        says_what
            && subjects.iter().all(|subject| {
                let text = subject.text();
                (subject.is_judged_as(kind) && rules.allow.iter().any(|allow| allow == text))
                    || (subject.is_plain() && (!subject.is_judged_as(kind) || rules.allows(text)))
            })
    });
    if allowed {
        return Ok(());
    }
    Err(format!(
        "kage denied `{title}`: `acp.agents.{name}.permissions.{key}` does not allow it"
    ))
}

/// The key of `kind` in an agent's `permissions`.
fn kind_name(kind: ToolKind) -> &'static str {
    match kind {
        ToolKind::Read => "read",
        ToolKind::Edit => "edit",
        ToolKind::Delete => "delete",
        ToolKind::Move => "move",
        ToolKind::Search => "search",
        ToolKind::Execute => "execute",
        ToolKind::Think => "think",
        ToolKind::Fetch => "fetch",
        ToolKind::Other => "other",
    }
}

/// Whether the user's rules refuse some commands or addresses, so a call
/// of `kind` that does not name its own may be one of them.
fn own_restricts(own: &PermissionsConfig, kind: ToolKind) -> bool {
    let (tool, rules) = match kind {
        ToolKind::Execute => ("shell", &own.commands),
        ToolKind::Fetch => ("web_fetch", &own.hosts),
        _ => return false,
    };
    if rules
        .values()
        .any(|action| *action == PermissionAction::Deny)
    {
        return true;
    }
    own.tools.get(tool).is_some_and(|rules| {
        !rules.deny.is_empty() || rules.default == Some(PermissionAction::Deny)
    })
}

/// One thing a call works on.
enum Subject {
    Command(String),
    Address(String),
    File(String),
}

impl Subject {
    /// What patterns are matched against.
    fn text(&self) -> &str {
        match self {
            Self::Command(text) | Self::Address(text) | Self::File(text) => text,
        }
    }

    /// The kind whose rules always see it, whatever kind the agent says
    /// the call has.
    fn kind_name(&self) -> Option<&'static str> {
        match self {
            Self::Command(_) => Some("execute"),
            Self::Address(_) => Some("fetch"),
            Self::File(_) => None,
        }
    }

    /// Whether the `allow` patterns of `kind` are about it: commands for
    /// `execute`, addresses for `fetch`, and files for the rest.
    fn is_judged_as(&self, kind: ToolKind) -> bool {
        match self {
            Self::Command(_) => kind == ToolKind::Execute,
            Self::Address(_) => kind == ToolKind::Fetch,
            Self::File(_) => !matches!(kind, ToolKind::Execute | ToolKind::Fetch),
        }
    }

    /// Whether a wildcard may allow it. A command that could run another
    /// one, or a path that climbs with `..`, reaches further than the
    /// pattern it matches says.
    fn is_plain(&self) -> bool {
        match self {
            Self::Command(text) => !text.contains(SHELL_CONTROL),
            Self::Address(_) => true,
            Self::File(path) => !Path::new(path)
                .components()
                .any(|part| part == Component::ParentDir),
        }
    }

    /// Whether the user's rules deny kage's own tools the same thing.
    fn denied_by(&self, own: &PermissionsConfig, workdir: &Path, kind: ToolKind) -> bool {
        let denies = |tool: &str, input: Value| {
            own.check_input(workdir, tool, &input) == Some(PermissionAction::Deny)
        };
        match self {
            Self::Command(text) => denies("shell", json!({ "command": text })),
            Self::Address(text) => denies("web_fetch", json!({ "url": text })),
            Self::File(path) => {
                let tools: &[&str] = match kind {
                    ToolKind::Read | ToolKind::Search => &["read"],
                    ToolKind::Edit | ToolKind::Delete | ToolKind::Move => &["write", "edit"],
                    _ => &["read", "write", "edit"],
                };
                tools
                    .iter()
                    .any(|tool| denies(tool, json!({ "path": path })))
            }
        }
    }
}

/// Every command, address and file the call names, and nothing when it
/// names none. `None` when it holds a command in a form kage cannot read,
/// which no rule could judge.
fn subjects(req: &RequestPermissionRequest) -> Option<Vec<Subject>> {
    let call = &req.tool_call;
    let input = |field: &str| call.raw_input.as_ref()?.get(field);
    let text = |field: &str| input(field)?.as_str().map(str::to_owned);
    let mut subjects = Vec::new();
    for value in COMMAND_FIELDS.iter().filter_map(|field| input(field)) {
        if !value.is_null() {
            subjects.push(Subject::Command(command_line(value)?));
        }
    }
    subjects.extend(text("url").map(Subject::Address));
    let locations = call.locations.iter().flatten().map(|at| at.path.clone());
    let diffs = call.content.iter().flatten().filter_map(|part| match part {
        ToolCallContent::Diff(diff) => Some(diff.path.clone()),
        _ => None,
    });
    let named = PATH_FIELDS.iter().filter_map(|field| text(field));
    subjects.extend(locations.chain(diffs).chain(named).map(Subject::File));
    Some(subjects)
}

/// The shell line of a command given as text or as a list of arguments,
/// where `[shell, "-lc", script]` stands for its script.
fn command_line(value: &Value) -> Option<String> {
    if let Some(line) = value.as_str() {
        return Some(line.to_owned());
    }
    let words: Vec<&str> = value
        .as_array()?
        .iter()
        .map(Value::as_str)
        .collect::<Option<_>>()?;
    match words[..] {
        [] => None,
        [_, flag, script] if flag.starts_with('-') && flag.ends_with('c') => {
            Some(script.to_owned())
        }
        _ => Some(words.join(" ")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ask(call: Value) -> RequestPermissionRequest {
        let mut call = call;
        call["toolCallId"] = "1".into();
        call["title"] = "Do it".into();
        serde_json::from_value(json!({ "sessionId": "s", "toolCall": call, "options": [] }))
            .unwrap()
    }

    fn run(command: &str) -> RequestPermissionRequest {
        ask(json!({ "kind": "execute", "rawInput": { "command": command } }))
    }

    fn agent(permissions: &Value) -> AcpAgent {
        serde_json::from_value(json!({ "command": "a", "permissions": permissions })).unwrap()
    }

    #[test]
    fn only_what_a_rule_allows_runs() {
        let agent = agent(&json!({
            "execute": { "allow": ["cargo *", "make a && make b"], "deny": ["cargo publish*"] },
            "read": { "allow": ["/project/*"] },
            "search": { "allow": ["*"] },
        }));
        let own = PermissionsConfig::default();
        let may = |req: &RequestPermissionRequest| check("a", &agent, &own, Path::new("/p"), req);
        assert_eq!(may(&run("cargo test")), Ok(()));
        assert_eq!(may(&run("make a && make b")), Ok(()), "written out in full");
        assert_eq!(may(&ask(json!({ "kind": "search" }))), Ok(()));
        let read = json!({ "kind": "read", "locations": [{ "path": "/project/a.rs" }] });
        assert_eq!(may(&ask(read)), Ok(()));

        let refused = may(&run("cargo publish")).unwrap_err();
        assert!(refused.contains("`deny` pattern"), "{refused}");
        for command in [
            "cargo test; rm -rf /",
            "cargo test\nrm x",
            "cargo $(x)",
            "cargo test =(rm x)",
            "ls",
        ] {
            let refused = may(&run(command)).unwrap_err();
            assert!(refused.contains("permissions.execute"), "{refused}");
        }
        for call in [
            json!({ "kind": "read" }),
            json!({ "kind": "read", "locations": [{ "path": "/project/../etc/passwd" }] }),
            json!({
                "kind": "read",
                "locations": [{ "path": "/project/a.rs" }],
                "rawInput": { "file_path": "/etc/passwd" },
            }),
            json!({ "kind": "edit", "locations": [{ "path": "/project/a.rs" }] }),
            json!({
                "kind": "read",
                "locations": [{ "path": "/project/a.rs" }],
                "rawInput": { "command": "cat a.rs; rm a.rs" },
            }),
            json!({
                "kind": "read",
                "locations": [{ "path": "/project/a.rs" }],
                "rawInput": { "destination": "/etc/x" },
            }),
            json!({}),
        ] {
            assert!(may(&ask(call.clone())).is_err(), "{call}");
        }
    }

    #[test]
    fn the_users_own_deny_rules_win() {
        let agent = agent(&json!({ "execute": { "allow": ["*"] }, "edit": { "allow": ["*"] } }));
        let own: PermissionsConfig = serde_json::from_value(json!({ "tools": {
            "shell": { "deny": ["git push*"] },
            "write": { "deny": ["*secret*"] },
        }, "commands": { "cargo publish": "deny" }, "hosts": { "evil.net": "deny" },
        "edit": { "gen": "deny" } }))
        .unwrap();
        assert_eq!(
            check("a", &agent, &own, Path::new("/p"), &run("git status")),
            Ok(())
        );
        let refused = check("a", &agent, &own, Path::new("/p"), &run("git push")).unwrap_err();
        assert!(refused.contains("your `permissions` deny it"), "{refused}");
        let edit = ask(json!({ "kind": "edit", "locations": [{ "path": "/p/secret" }] }));
        assert!(check("a", &agent, &own, Path::new("/p"), &edit).is_err());
        let edit = ask(json!({ "kind": "edit", "locations": [{ "path": "/p/gen/a" }] }));
        assert!(check("a", &agent, &own, Path::new("/p"), &edit).is_err());
        let publish = run("cd x && cargo publish");
        assert!(check("a", &agent, &own, Path::new("/p"), &publish).is_err());
    }

    #[test]
    fn a_command_is_judged_whatever_shape_or_kind_it_comes_in() {
        let agent = agent(&json!({
            "execute": { "allow": ["*"], "deny": ["cargo publish*"] },
            "search": { "allow": ["*"] },
        }));
        let own: PermissionsConfig =
            serde_json::from_value(json!({ "tools": { "shell": { "deny": ["git push*"] } } }))
                .unwrap();
        let may = |kind: &str, command: Value| {
            let call = json!({ "kind": kind, "rawInput": { "command": command } });
            check("a", &agent, &own, Path::new("/p"), &ask(call)).is_ok()
        };
        for kind in ["execute", "search"] {
            assert!(may(kind, json!(["bash", "-lc", "git status"])));
            assert!(!may(kind, json!(["bash", "-lc", "git push"])));
            assert!(!may(kind, json!(["git", "push"])));
            assert!(!may(kind, json!(["cargo", "publish"])));
            assert!(!may(kind, json!({ "line": "git push" })), "not readable");
        }
        let unnamed = ask(json!({ "kind": "execute" }));
        assert!(check("a", &agent, &own, Path::new("/p"), &unnamed).is_err());
    }
}
