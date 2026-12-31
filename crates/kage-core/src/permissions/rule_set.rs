//! The kinds of rule that look at what a call works on.

use std::collections::BTreeMap;
use std::path::Path;

use serde::{Deserialize, Serialize};
use serde_json::Value;

use super::{PermissionAction, PermissionsConfig, commands, hosts, paths};

/// A table of `permissions` that judges calls by what they work on.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum RuleSet {
    /// Shell commands, by their first words. See [`commands`].
    Commands,
    /// Files kage changes. See [`paths`].
    Edit,
    /// Files kage reads and searches. See [`paths`].
    Read,
    /// Sites kage fetches pages from. See [`hosts`].
    Hosts,
}

impl RuleSet {
    /// Every kind, in the order the settings list them.
    pub const ALL: [Self; 4] = [Self::Commands, Self::Edit, Self::Read, Self::Hosts];

    /// The kind that judges the calls of the built-in tool named `tool`.
    #[must_use]
    pub fn of_tool(tool: &str) -> Option<Self> {
        match tool {
            "shell" => Some(Self::Commands),
            "write" | "edit" => Some(Self::Edit),
            "read" | "grep" | "find" | "ls" => Some(Self::Read),
            "web_fetch" => Some(Self::Hosts),
            _ => None,
        }
    }

    /// The key of its table in `permissions`, also its name on the wire.
    #[must_use]
    pub fn key(self) -> &'static str {
        match self {
            Self::Commands => "commands",
            Self::Edit => "edit",
            Self::Read => "read",
            Self::Hosts => "hosts",
        }
    }

    /// The kind whose [`Self::key`] is `key`.
    #[must_use]
    pub fn from_key(key: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|set| set.key() == key)
    }

    /// Checks one rule.
    ///
    /// # Errors
    ///
    /// A sentence that says what is wrong with the rule.
    pub fn check(self, rule: &str, action: PermissionAction) -> Result<(), String> {
        match self {
            Self::Commands => commands::check(rule, action),
            Self::Edit | Self::Read => paths::check(rule),
            Self::Hosts => hosts::check(rule),
        }
    }

    /// The rules in `text`, separated by `;`, for calls that may always
    /// run.
    ///
    /// # Errors
    ///
    /// A sentence that says what is wrong with the first bad rule.
    pub fn parse_allowed(self, text: &str) -> Result<Vec<String>, String> {
        if self == Self::Commands {
            return commands::parse_allowed(text);
        }
        text.split(';')
            .map(|rule| {
                let rule = rule.trim();
                self.check(rule, PermissionAction::Allow)
                    .map(|()| rule.to_owned())
            })
            .collect()
    }

    /// `rules` on one line, for [`Self::parse_allowed`].
    #[must_use]
    pub fn joined(rules: &[String]) -> String {
        rules.join("; ")
    }

    /// What an answer that saves `rules` always allows, to follow "always
    /// allow".
    #[must_use]
    pub fn describe(self, rules: &[String]) -> String {
        let rules: Vec<_> = rules.iter().map(|rule| format!("`{rule}`")).collect();
        let rules = rules.join(" and ");
        match self {
            Self::Commands => rules,
            Self::Edit => format!("changes to {rules}"),
            Self::Read => format!("reading {rules}"),
            Self::Hosts => format!("pages from {rules}"),
        }
    }

    /// How the rules are read, for whoever edits them before saving.
    #[must_use]
    pub fn help(self) -> &'static str {
        match self {
            Self::Commands => {
                "Commands that start with these words always run, whatever follows them. \
                 Separate rules with a semicolon."
            }
            Self::Edit => {
                "Changes to these files, and to everything in these folders, never ask. \
                 Separate rules with a semicolon."
            }
            Self::Read => {
                "These files, and everything in these folders, are read without asking. \
                 Separate rules with a semicolon."
            }
            Self::Hosts => {
                "Pages from these sites load without asking. Write *.example.com for every \
                 site below example.com. Separate rules with a semicolon."
            }
        }
    }
}

/// What the call of a file tool names, `None` when it names nothing.
fn path_of(input: &Value) -> Option<&Path> {
    ["path", "filePath"]
        .iter()
        .find_map(|key| input.get(*key)?.as_str())
        .map(Path::new)
}

impl PermissionsConfig {
    /// The rules of one kind.
    #[must_use]
    pub fn rules(&self, set: RuleSet) -> &BTreeMap<String, PermissionAction> {
        match set {
            RuleSet::Commands => &self.commands,
            RuleSet::Edit => &self.edit,
            RuleSet::Read => &self.read,
            RuleSet::Hosts => &self.hosts,
        }
    }

    /// [`Self::rules`], to change.
    pub fn rules_mut(&mut self, set: RuleSet) -> &mut BTreeMap<String, PermissionAction> {
        match set {
            RuleSet::Commands => &mut self.commands,
            RuleSet::Edit => &mut self.edit,
            RuleSet::Read => &mut self.read,
            RuleSet::Hosts => &mut self.hosts,
        }
    }

    /// What the rules about commands, files and sites say about a call of
    /// `tool` in `workdir`, and which kind says it. A file that must not
    /// be read must not be changed either. `None` when no such rule covers
    /// the call.
    #[must_use]
    pub fn listed_action(
        &self,
        workdir: &Path,
        tool: &str,
        input: &Value,
    ) -> Option<(PermissionAction, RuleSet)> {
        let set = RuleSet::of_tool(tool)?;
        let text = |key: &str| input.get(key).and_then(Value::as_str);
        let judge = |set: RuleSet| {
            let rules = self.rules(set);
            if rules.is_empty() {
                return None;
            }
            let path = match set {
                RuleSet::Edit => path_of(input)?,
                _ => path_of(input).unwrap_or(Path::new(".")),
            };
            paths::PathRules::new(rules, workdir).judge(path)
        };
        let action = match set {
            RuleSet::Commands => commands::verdict(&self.commands, text("command")?)
                .filter(|action| !self.foreign_shell || *action != PermissionAction::Allow),
            RuleSet::Hosts => hosts::verdict(&self.hosts, text("url")?),
            RuleSet::Edit if judge(RuleSet::Read) == Some(PermissionAction::Deny) => {
                return Some((PermissionAction::Deny, RuleSet::Read));
            }
            RuleSet::Edit | RuleSet::Read => judge(set),
        };
        action.map(|action| (action, set))
    }

    /// The narrowest useful rules that would allow this call of `tool`.
    /// `None` when no rule can allow it, or when a rule already asks about
    /// it, which one that allows would not change.
    #[must_use]
    pub fn suggest(
        &self,
        workdir: &Path,
        tool: &str,
        input: &Value,
    ) -> Option<(RuleSet, Vec<String>)> {
        let set = RuleSet::of_tool(tool)?;
        let listed = self.listed_action(workdir, tool, input);
        if listed.is_some_and(|(action, _)| action != PermissionAction::Allow) {
            return None;
        }
        let text = |key: &str| input.get(key).and_then(Value::as_str);
        let rules = match set {
            RuleSet::Commands if self.foreign_shell => return None,
            RuleSet::Commands => commands::suggest(&self.commands, text("command")?)?,
            RuleSet::Hosts => vec![hosts::suggest(text("url")?)?],
            RuleSet::Edit => vec![paths::suggest(workdir, path_of(input)?)?],
            RuleSet::Read => {
                let path = path_of(input).unwrap_or(Path::new("."));
                vec![paths::suggest(workdir, path)?]
            }
        };
        Some((set, rules))
    }
}
