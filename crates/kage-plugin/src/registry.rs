//! The dormant host registry of commands, actions, key bindings and key
//! observers.
//!
//! One registry merges a built-in layer (the compiled-in actions and the
//! built-in slash commands the host feeds in) with the declarations of
//! loaded Stav packages, one layer per package in load order. Every entry
//! carries its provenance, so a view or a dispatch can say where it came
//! from. A binding in a later layer replaces the same key in an earlier
//! layer silently; two bindings of one key inside one layer are a check
//! error, as is the removal of a binding or observer that does not
//! exist or that the layer already removed. An alias declared twice in
//! one layer is a check error, and an alias resolves to the highest
//! layer that declares it.
//!
//! The registry serves nothing on its own. Live slash commands, keymaps,
//! desktop shortcuts and help keep their current sources; a host reaches
//! this registry only through its rehearsal entry points.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt;

use kage_core::keymap::{ACTIONS, Key, Mode, find_action, parse_keys};

/// The notation every chord and sequence is written in, and what
/// `<leader>` expands to when a declaration does not name a leader.
pub const DEFAULT_LEADER: &str = "\\";

/// The typed argument kinds a declared command accepts. They mirror the
/// kinds the Lua `kage.register_command` surface accepts, so a package
/// declaration can express the same commands.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum ArgKind {
    /// Free text.
    Text,
    /// One value of a fixed list.
    Choice,
    /// A file path.
    Path,
    /// A session identifier.
    Session,
    /// A boolean flag.
    Flag,
}

impl ArgKind {
    /// The kind name a Stav declaration writes.
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Text => "text",
            Self::Choice => "choice",
            Self::Path => "path",
            Self::Session => "session",
            Self::Flag => "flag",
        }
    }

    /// The kind named `name`, or `None` for a name no declaration can write.
    #[must_use]
    pub fn parse(name: &str) -> Option<Self> {
        match name {
            "text" => Some(Self::Text),
            "choice" => Some(Self::Choice),
            "path" => Some(Self::Path),
            "session" => Some(Self::Session),
            "flag" => Some(Self::Flag),
            _ => None,
        }
    }
}

impl fmt::Display for ArgKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// One typed argument of a command.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ArgSpec {
    /// Argument name the caller gives it by.
    pub name: String,
    /// What kind of value it takes.
    pub kind: ArgKind,
    /// Accepted values for [`ArgKind::Choice`]; empty for every other kind.
    pub values: Vec<String>,
    /// Whether the argument may be left out.
    pub optional: bool,
}

/// The value of one parsed command argument.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ArgValue {
    /// Free text.
    Text(String),
    /// One declared choice value.
    Choice(String),
    /// A file path.
    Path(String),
    /// A session identifier.
    Session(String),
    /// A boolean flag.
    Flag(bool),
}

/// The facts a host can answer about itself without running a handler.
/// This is the whole fact set: an availability condition is data over
/// these, and nothing here runs package code.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum Fact {
    /// No turn is in flight.
    RunIdle,
    /// A turn is in flight.
    RunBusy,
    /// Plan mode is on.
    PlanMode,
    /// Plan mode is off.
    PlanOff,
}

impl Fact {
    /// The fact name a Stav declaration writes.
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::RunIdle => "run_idle",
            Self::RunBusy => "run_busy",
            Self::PlanMode => "plan_mode",
            Self::PlanOff => "plan_off",
        }
    }

    /// The fact named `name`, or `None` for a name outside the fact set.
    #[must_use]
    pub fn parse(name: &str) -> Option<Self> {
        match name {
            "run_idle" => Some(Self::RunIdle),
            "run_busy" => Some(Self::RunBusy),
            "plan_mode" => Some(Self::PlanMode),
            "plan_off" => Some(Self::PlanOff),
            _ => None,
        }
    }
}

impl fmt::Display for Fact {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// An availability condition: every listed fact must hold for the entry
/// to be offered. An empty condition always holds.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Availability(Vec<Fact>);

impl Availability {
    /// A condition that always holds.
    #[must_use]
    pub fn always() -> Self {
        Self(Vec::new())
    }

    /// A condition over `facts`, deduplicated and in fact order.
    #[must_use]
    pub fn new(facts: impl IntoIterator<Item = Fact>) -> Self {
        let mut set = facts.into_iter().collect::<Vec<_>>();
        set.sort_unstable();
        set.dedup();
        Self(set)
    }

    /// Whether `answer` holds for every fact of the condition.
    #[must_use]
    pub fn holds(&self, answer: impl Fn(Fact) -> bool) -> bool {
        self.0.iter().all(|fact| answer(*fact))
    }

    /// The facts of the condition.
    #[must_use]
    pub fn facts(&self) -> &[Fact] {
        &self.0
    }
}

/// The client surface an entry is offered on.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum ClientScope {
    /// The terminal UI only.
    Terminal,
    /// The desktop client only.
    Desktop,
    /// Both clients.
    Both,
}

impl ClientScope {
    /// The scope name a Stav declaration writes.
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Terminal => "terminal",
            Self::Desktop => "desktop",
            Self::Both => "both",
        }
    }

    /// The scope named `name`, or `None` for a name no declaration can write.
    #[must_use]
    pub fn parse(name: &str) -> Option<Self> {
        match name {
            "terminal" => Some(Self::Terminal),
            "desktop" => Some(Self::Desktop),
            "both" => Some(Self::Both),
            _ => None,
        }
    }

    /// Whether the scope covers `client`.
    #[must_use]
    pub fn covers(self, client: Client) -> bool {
        match self {
            Self::Both => true,
            Self::Terminal => client == Client::Terminal,
            Self::Desktop => client == Client::Desktop,
        }
    }
}

impl fmt::Display for ClientScope {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// A client surface a key dispatch can address.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Client {
    /// The terminal UI.
    Terminal,
    /// The desktop client.
    Desktop,
}

/// What a binding does.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum RhsTarget {
    /// Run the command with this qualified id.
    Command {
        /// The qualified id, `owner.name` for a package command or the
        /// bare name for a built-in command.
        id: String,
    },
    /// Run the built-in action `name`, with its count when it takes one.
    Action {
        /// Action name from [`ACTIONS`].
        name: &'static str,
        /// Integer count, present exactly when the action takes one.
        count: Option<i64>,
    },
    /// Swallow the key, shadowing what a built-in maps there.
    Nop,
    /// Remove the binding at the key. Never stored: a merge applies it
    /// and keeps nothing.
    Remove,
}

impl fmt::Display for RhsTarget {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Command { id } => write!(f, "command:{id}"),
            Self::Action { name, count: None } => write!(f, "action:{name}"),
            Self::Action {
                name,
                count: Some(count),
            } => write!(f, "action:{name} {count}"),
            Self::Nop => f.write_str("nop"),
            Self::Remove => f.write_str("remove"),
        }
    }
}

/// Where a registry entry came from: the layer that declared it and the
/// package or built-in group behind it.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct Provenance {
    /// Load layer. Built-ins are layer zero, and every loaded package
    /// takes the next number in load order, so a later layer wins.
    pub layer: u64,
    /// The package owner, or `builtin` for the built-in layer.
    pub owner: String,
    /// The declaration source, such as `kage.plugin.stav`.
    pub source: &'static str,
}

impl Provenance {
    /// The provenance of the built-in layer.
    #[must_use]
    pub fn builtin(source: &'static str) -> Self {
        Self {
            layer: 0,
            owner: "builtin".to_owned(),
            source,
        }
    }
}

/// The identity of one binding: the mode, the client scope and the
/// expanded key sequence. Two bindings share a key exactly when their
/// keys are equal here.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct BindingKey {
    /// The mode the binding applies in.
    pub mode: Mode,
    /// The client scope the binding is declared for.
    pub client: ClientScope,
    /// The key sequence, with `<leader>` already expanded.
    pub keys: Vec<Key>,
}

/// One command in the registry.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CommandEntry {
    /// Qualified id: `owner.name` for a package command, the bare name
    /// for a built-in command.
    pub id: String,
    /// One-line description shown in views.
    pub description: String,
    /// Alternate names that resolve to the same command.
    pub aliases: Vec<String>,
    /// Typed arguments, in declaration order.
    pub args: Vec<ArgSpec>,
    /// When the command is offered.
    pub availability: Availability,
    /// Where the command came from.
    pub provenance: Provenance,
}

/// One built-in action in the registry.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ActionEntry {
    /// Action name from [`ACTIONS`].
    pub name: &'static str,
    /// One-line description.
    pub doc: &'static str,
    /// Whether the action takes an integer count.
    pub takes_arg: bool,
    /// The keys the built-in layer maps to it, in notation.
    pub default_keys: Vec<String>,
    /// Where the action came from.
    pub provenance: Provenance,
}

/// One key observer in the registry.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ObserverEntry {
    /// Qualified id, `owner.name`.
    pub id: String,
    /// The checked module address the verdict comes from.
    pub handler: String,
    /// When the observer is attached.
    pub condition: Availability,
    /// Where the observer came from.
    pub provenance: Provenance,
    /// Load position: the order the merge assigned the entry in, so a
    /// delivery runs package load order, then declaration order within
    /// a package.
    pub order: u64,
}

/// One binding in the registry.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Binding {
    /// The key the binding maps.
    pub key: BindingKey,
    /// The notation it was declared with, before `<leader>` expansion.
    pub lhs: String,
    /// What the key does.
    pub rhs: RhsTarget,
    /// When the binding applies.
    pub availability: Availability,
    /// Where the binding came from.
    pub provenance: Provenance,
}

/// A built-in slash command the host feeds into the registry.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BuiltinCommand {
    /// Primary name.
    pub name: String,
    /// One-line description.
    pub description: String,
    /// Alternate names.
    pub aliases: Vec<String>,
    /// Typed arguments, in order.
    pub args: Vec<ArgSpec>,
}

/// A built-in key binding the host feeds into the registry, such as one
/// of the compiled-in defaults.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BuiltinBinding {
    /// The key, in keymap notation.
    pub lhs: String,
    /// The mode the binding applies in.
    pub mode: Mode,
    /// The client scope the binding covers.
    pub client: ClientScope,
    /// What the key does.
    pub rhs: RhsTarget,
}

/// One command declaration of a package.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CommandDecl {
    /// Local command name; the registry keys the entry as `owner.name`.
    pub name: String,
    /// One-line description.
    pub description: String,
    /// Alternate names.
    pub aliases: Vec<String>,
    /// Typed arguments, in declaration order.
    pub args: Vec<ArgSpec>,
    /// When the command is offered.
    pub availability: Availability,
}

/// What a declared binding does.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum RhsDecl {
    /// Run a command by id, local to the package or qualified.
    Command(String),
    /// Run a built-in action, with its count when it takes one.
    Action {
        /// Action name.
        name: String,
        /// Integer count, present exactly when the action takes one.
        count: Option<i64>,
    },
    /// Swallow the key.
    Nop,
    /// Remove the binding at the key.
    Remove,
}

/// One key binding declaration of a package.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BindingDecl {
    /// The key, in keymap notation, with `<leader>` expanded at merge.
    pub lhs: String,
    /// The mode the binding applies in.
    pub mode: Mode,
    /// The client scope the binding is declared for.
    pub client: ClientScope,
    /// What the key does.
    pub rhs: RhsDecl,
    /// When the binding applies.
    pub availability: Availability,
}

/// One key observer declaration of a package.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ObserverDecl {
    /// Local observer name; the registry keys it as `owner.name`. On a
    /// removal this is the qualified id of the observer to remove.
    pub name: String,
    /// The checked module address the verdict comes from. Present
    /// exactly when the declaration is not a removal.
    pub handler: Option<String>,
    /// When the observer is attached.
    pub condition: Availability,
    /// Whether the declaration removes an earlier observer of this name.
    pub remove: bool,
}

/// Where a key event came from. Only plain user keys reach package
/// observers; every other source stays inside the host.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum KeySource {
    /// A key the user pressed on a normal surface.
    User,
    /// A key press inside an approval dialog.
    ApprovalPrompt,
    /// A key press inside the recovery shell.
    RecoveryShell,
    /// A synthetic key the host itself injected.
    Confidential,
}

impl KeySource {
    /// Whether a key from this source is delivered to observers. An
    /// observer never sees approval, recovery or host-injected keys.
    #[must_use]
    pub fn delivers(self) -> bool {
        matches!(self, Self::User)
    }
}

/// The declarations of one package: one registry layer, applied in load
/// order after the built-ins.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct PackageDeclarations {
    /// Package owner the ids are qualified with.
    pub owner: String,
    /// Command declarations, in declaration order.
    pub commands: Vec<CommandDecl>,
    /// Binding declarations, in declaration order.
    pub bindings: Vec<BindingDecl>,
    /// Observer declarations, in declaration order.
    pub observers: Vec<ObserverDecl>,
}

/// Why a package failed to check against a registry.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum CheckError {
    /// The chord or sequence is not valid key notation.
    MalformedChord {
        /// The rejected notation.
        lhs: String,
        /// Why the notation is malformed.
        reason: String,
    },
    /// The rhs names a command no layer declares.
    UnknownCommand {
        /// The rejected id.
        id: String,
    },
    /// The rhs names an action kage does not have.
    UnknownAction {
        /// The rejected name.
        name: String,
    },
    /// The action count is missing where the action takes one, or given
    /// where the action refuses one.
    ActionCount {
        /// The action the count belongs to.
        name: &'static str,
    },
    /// A choice argument declares no values.
    ChoiceWithoutValues {
        /// The argument declared without values.
        arg: String,
    },
    /// Two bindings of one key inside one layer.
    DuplicateKey {
        /// The contested notation.
        lhs: String,
        /// The package that owns both declarations.
        owner: String,
        /// The notation of the binding already declared in this layer.
        earlier: String,
    },
    /// A removal names a binding that does not exist.
    RemoveMissing {
        /// The notation the removal asks for.
        lhs: String,
        /// The package that declares the removal.
        owner: String,
    },
    /// A removal names an observer that does not exist.
    RemoveObserverMissing {
        /// The qualified observer id the removal asks for.
        id: String,
    },
    /// Two removals of one binding inside one layer.
    DuplicateRemoval {
        /// The rejected notation.
        lhs: String,
        /// The package that owns both declarations.
        owner: String,
        /// The notation of the removal that came first.
        earlier: String,
    },
    /// Two removals of one observer id inside one layer.
    DuplicateObserverRemoval {
        /// The qualified observer id both removals name.
        id: String,
        /// The package that declares both removals.
        owner: String,
    },
    /// Two commands of one layer declare the same alias.
    DuplicateAlias {
        /// The contested alias.
        alias: String,
        /// The package that owns both commands.
        owner: String,
        /// The qualified id of the command that claimed it first.
        command: String,
    },
    /// A non-choice argument declares a value list.
    ValuesOutsideChoice {
        /// The argument declared with values.
        arg: String,
    },
    /// A non-removal observer declares no handler.
    ObserverWithoutHandler {
        /// The local observer name.
        name: String,
        /// The package that declares the observer.
        owner: String,
    },
}

impl fmt::Display for CheckError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::MalformedChord { lhs, reason } => {
                write!(f, "malformed chord {lhs:?}: {reason}")
            }
            Self::UnknownCommand { id } => write!(f, "unknown command id {id:?}"),
            Self::UnknownAction { name } => write!(f, "unknown action {name:?}"),
            Self::ActionCount { name } => write!(
                f,
                "action {name} takes an integer count exactly when it declares one"
            ),
            Self::ChoiceWithoutValues { arg } => {
                write!(f, "choice argument {arg:?} declares no values")
            }
            Self::DuplicateKey {
                lhs,
                owner,
                earlier,
            } => write!(
                f,
                "package {owner} binds {lhs:?} twice in one layer; {earlier:?} came first"
            ),
            Self::RemoveMissing { lhs, owner } => write!(
                f,
                "package {owner} removes the binding {lhs:?}, which does not exist"
            ),
            Self::RemoveObserverMissing { id } => {
                write!(
                    f,
                    "the removal of observer {id:?} names no declared observer"
                )
            }
            Self::DuplicateRemoval {
                lhs,
                owner,
                earlier,
            } => write!(
                f,
                "package {owner} removes {lhs:?} twice in one layer; \
                 the removal of {earlier:?} came first"
            ),
            Self::DuplicateObserverRemoval { id, owner } => write!(
                f,
                "package {owner} removes the observer {id:?} twice in one layer"
            ),
            Self::DuplicateAlias {
                alias,
                owner,
                command,
            } => write!(
                f,
                "package {owner} declares the alias {alias:?} twice in one layer; \
                 {command} claimed it first"
            ),
            Self::ValuesOutsideChoice { arg } => write!(
                f,
                "argument {arg:?} declares values; only a choice argument takes a value list"
            ),
            Self::ObserverWithoutHandler { name, owner } => {
                write!(
                    f,
                    "observer {owner}.{name} declares no handler and no removal"
                )
            }
        }
    }
}

impl std::error::Error for CheckError {}

/// Why an argument list does not fit a command.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ArgsError {
    /// The caller names a command no layer declares.
    UnknownCommand {
        /// The rejected name or alias.
        name: String,
    },
    /// The command exists but its availability does not hold.
    Unavailable {
        /// The qualified command id.
        command: String,
    },
    /// The caller names an argument the command does not declare.
    UnknownArg {
        /// The rejected name.
        given: String,
        /// The command the argument was meant for.
        command: String,
    },
    /// A required argument is missing.
    MissingArg {
        /// The argument that must be given.
        name: String,
        /// The command the argument belongs to.
        command: String,
    },
    /// A choice argument is outside its declared values.
    NotInChoices {
        /// The argument.
        name: String,
        /// The rejected value.
        given: String,
        /// The declared values.
        values: Vec<String>,
    },
    /// A flag value is not a boolean word.
    BadFlag {
        /// The argument.
        name: String,
        /// The rejected value.
        given: String,
    },
}

impl fmt::Display for ArgsError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::UnknownCommand { name } => {
                write!(f, "no command or alias named {name:?}")
            }
            Self::Unavailable { command } => {
                write!(f, "command {command} is not offered now")
            }
            Self::UnknownArg { given, command } => {
                write!(f, "command {command} takes no argument {given:?}")
            }
            Self::MissingArg { name, command } => {
                write!(f, "command {command} needs the argument {name:?}")
            }
            Self::NotInChoices {
                name,
                given,
                values,
            } => write!(f, "argument {name} is {given:?}; choose one of {values:?}"),
            Self::BadFlag { name, given } => {
                write!(f, "flag {name} is {given:?}; write yes or no")
            }
        }
    }
}

impl std::error::Error for ArgsError {}

/// One parsed binding declaration, with its expanded key.
type ParsedBinding<'a> = (&'a BindingDecl, BindingKey);

/// Parse every binding declaration into its key, in declaration order.
fn package_bindings<'a>(
    package: &'a PackageDeclarations,
    leader: &str,
) -> Result<Vec<ParsedBinding<'a>>, CheckError> {
    let mut out = Vec::new();
    for decl in &package.bindings {
        let keys = parse_keys(&decl.lhs, leader).map_err(|error| CheckError::MalformedChord {
            lhs: decl.lhs.clone(),
            reason: error.to_string(),
        })?;
        out.push((
            decl,
            BindingKey {
                mode: decl.mode,
                client: decl.client,
                keys,
            },
        ));
    }
    Ok(out)
}

/// Qualify a command id: a bare local name is the package's own.
fn qualify(package: &PackageDeclarations, id: &str) -> String {
    if id.contains('.') {
        id.to_owned()
    } else {
        format!("{}.{}", package.owner, id)
    }
}

/// The merged host registry. The built-in layer sits at layer zero and
/// every package takes the next layer in load order.
#[derive(Clone, Debug, Default)]
pub struct Registry {
    commands: BTreeMap<String, CommandEntry>,
    actions: BTreeMap<&'static str, ActionEntry>,
    bindings: BTreeMap<BindingKey, Binding>,
    observers: BTreeMap<String, ObserverEntry>,
    observer_order: u64,
}

impl Registry {
    /// A registry with every built-in action from [`ACTIONS`] and the
    /// embedded default key bindings, the rows [`_defaults.lua`] maps
    /// mirrored as data in [`defaults`]. No commands or observers. The
    /// host layers its live built-in commands and default keys on top
    /// through [`Self::add_builtin_commands`] and
    /// [`Self::add_builtin_bindings`].
    ///
    /// [`_defaults.lua`]: crate::stdlib::DEFAULTS
    #[must_use]
    pub fn builtin() -> Self {
        let provenance = Provenance::builtin("built-in actions");
        let mut registry = Self::default();
        for def in ACTIONS {
            registry.actions.insert(
                def.name,
                ActionEntry {
                    name: def.name,
                    doc: def.doc,
                    takes_arg: def.arg,
                    default_keys: Vec::new(),
                    provenance: provenance.clone(),
                },
            );
        }
        for row in defaults::EMBEDDED_DEFAULTS {
            let keys = parse_keys(row.lhs, DEFAULT_LEADER)
                .unwrap_or_else(|error| panic!("embedded default key {} parses: {error}", row.lhs));
            let def = find_action(row.action)
                .unwrap_or_else(|| panic!("embedded default names the action {}", row.action));
            let key = BindingKey {
                mode: row.mode,
                client: ClientScope::Both,
                keys,
            };
            registry.bindings.insert(
                key.clone(),
                Binding {
                    key,
                    lhs: row.lhs.to_owned(),
                    rhs: RhsTarget::Action {
                        name: def.name,
                        count: row.count,
                    },
                    availability: Availability::always(),
                    provenance: Provenance::builtin("built-in defaults"),
                },
            );
        }
        registry
    }

    /// Add built-in slash commands at layer zero. An id already in the
    /// registry stays as it is, so a package command always wins.
    pub fn add_builtin_commands(&mut self, commands: impl IntoIterator<Item = BuiltinCommand>) {
        for command in commands {
            let provenance = Provenance::builtin("built-in commands");
            let BuiltinCommand {
                name,
                description,
                aliases,
                args,
            } = command;
            self.commands
                .entry(name.clone())
                .or_insert_with(|| CommandEntry {
                    id: name,
                    description,
                    aliases,
                    args,
                    availability: Availability::always(),
                    provenance,
                });
        }
    }

    /// Record the keys the built-in layer maps to `action`, in notation.
    pub fn set_action_default_keys(&mut self, action: &str, keys: Vec<String>) {
        if let Some(entry) = self.actions.get_mut(action) {
            entry.default_keys = keys;
        }
    }

    /// Add the built-in layer's key bindings, such as the compiled-in
    /// defaults the host reads out of its live keymap. The notation must
    /// parse; the host is trusted here, so a malformed entry is an
    /// internal error rather than a package check failure.
    ///
    /// # Errors
    ///
    /// Returns [`CheckError::MalformedChord`] when `lhs` does not parse.
    pub fn add_builtin_bindings(
        &mut self,
        bindings: impl IntoIterator<Item = BuiltinBinding>,
    ) -> Result<(), CheckError> {
        for builtin in bindings {
            let keys = parse_keys(&builtin.lhs, DEFAULT_LEADER).map_err(|error| {
                CheckError::MalformedChord {
                    lhs: builtin.lhs.clone(),
                    reason: error.to_string(),
                }
            })?;
            let key = BindingKey {
                mode: builtin.mode,
                client: builtin.client,
                keys,
            };
            self.bindings.insert(
                key.clone(),
                Binding {
                    key,
                    lhs: builtin.lhs,
                    rhs: builtin.rhs,
                    availability: Availability::always(),
                    provenance: Provenance::builtin("built-in defaults"),
                },
            );
        }
        Ok(())
    }

    /// Check `package` against this registry without applying it. This
    /// is the check-time half of the layering rules; it returns the
    /// same errors [`Self::validate`] and [`Self::merge_package`]
    /// enforce, named by their notation.
    ///
    /// # Errors
    ///
    /// Returns the first failing declaration, named by its notation.
    pub fn check_package(
        &self,
        package: &PackageDeclarations,
        leader: &str,
    ) -> Result<(), CheckError> {
        self.validate(package, leader).map(|_| ())
    }

    /// Apply `package` as layer `layer` after checking it, with
    /// `<leader>` in every chord expanded to `leader`. A binding in this
    /// layer replaces the same key in an earlier layer silently. A
    /// reload drops the package's own earlier-layer commands, observers
    /// and bindings that this layer does not restate, so the layer's
    /// declarations are the package's whole contribution; layers of
    /// other owners keep everything. Nothing is applied when the check
    /// fails.
    ///
    /// # Errors
    ///
    /// Returns the same errors as [`Self::check_package`].
    pub fn merge_package(
        &mut self,
        package: &PackageDeclarations,
        layer: u64,
        leader: &str,
    ) -> Result<(), CheckError> {
        let parsed = self.validate(package, leader)?;
        let provenance = Provenance {
            layer,
            owner: package.owner.clone(),
            source: "kage.plugin.stav",
        };
        let restated_commands: BTreeSet<String> = package
            .commands
            .iter()
            .map(|decl| format!("{}.{}", package.owner, decl.name))
            .collect();
        let restated_observers: BTreeSet<String> = package
            .observers
            .iter()
            .filter(|decl| !decl.remove)
            .map(|decl| format!("{}.{}", package.owner, decl.name))
            .collect();
        let restated_keys: BTreeSet<BindingKey> =
            parsed.iter().map(|(_, key)| key.clone()).collect();
        self.sweep_earlier_layers(
            package,
            layer,
            &restated_commands,
            &restated_observers,
            &restated_keys,
        );
        for decl in &package.commands {
            let entry = CommandEntry {
                id: format!("{}.{}", package.owner, decl.name),
                description: decl.description.clone(),
                aliases: decl.aliases.clone(),
                args: decl.args.clone(),
                availability: decl.availability.clone(),
                provenance: provenance.clone(),
            };
            self.commands.insert(entry.id.clone(), entry);
        }
        for (decl, key) in parsed {
            match &decl.rhs {
                RhsDecl::Remove => {
                    self.bindings.remove(&key);
                }
                rhs => {
                    let rhs = match rhs {
                        RhsDecl::Command(id) => RhsTarget::Command {
                            id: qualify(package, id),
                        },
                        RhsDecl::Action { name, count } => {
                            // `validate` has just resolved every action
                            // name through `find_action`.
                            let def = find_action(name)
                                .expect("validated action name resolves in ACTIONS");
                            RhsTarget::Action {
                                name: def.name,
                                count: *count,
                            }
                        }
                        RhsDecl::Nop => RhsTarget::Nop,
                        RhsDecl::Remove => unreachable!("handled by the outer arm"),
                    };
                    self.bindings.insert(
                        key.clone(),
                        Binding {
                            key,
                            lhs: decl.lhs.clone(),
                            rhs,
                            availability: decl.availability.clone(),
                            provenance: provenance.clone(),
                        },
                    );
                }
            }
        }
        for decl in &package.observers {
            let id = if decl.remove {
                decl.name.clone()
            } else {
                format!("{}.{}", package.owner, decl.name)
            };
            if decl.remove {
                self.observers.remove(&id);
                continue;
            }
            let order = self.observer_order;
            self.observer_order += 1;
            self.observers.insert(
                id.clone(),
                ObserverEntry {
                    id,
                    handler: decl.handler.clone().unwrap_or_default(),
                    condition: decl.condition.clone(),
                    provenance: provenance.clone(),
                    order,
                },
            );
        }
        Ok(())
    }

    /// Drop the owner's earlier-layer commands, observers and bindings
    /// that the new declarations do not restate, so a reload replaces
    /// the package's whole contribution instead of accumulating across
    /// layers. Other owners' layers stay untouched.
    fn sweep_earlier_layers(
        &mut self,
        package: &PackageDeclarations,
        layer: u64,
        restated_commands: &BTreeSet<String>,
        restated_observers: &BTreeSet<String>,
        restated_keys: &BTreeSet<BindingKey>,
    ) {
        let stale_commands: Vec<String> = self
            .commands
            .iter()
            .filter(|(id, entry)| {
                entry.provenance.owner == package.owner
                    && entry.provenance.layer < layer
                    && !restated_commands.contains(*id)
            })
            .map(|(id, _)| id.clone())
            .collect();
        for id in stale_commands {
            self.commands.remove(&id);
        }
        let stale_observers: Vec<String> = self
            .observers
            .iter()
            .filter(|(id, entry)| {
                entry.provenance.owner == package.owner
                    && entry.provenance.layer < layer
                    && !restated_observers.contains(*id)
            })
            .map(|(id, _)| id.clone())
            .collect();
        for id in stale_observers {
            self.observers.remove(&id);
        }
        let stale_bindings: Vec<BindingKey> = self
            .bindings
            .iter()
            .filter(|(_, binding)| {
                binding.provenance.owner == package.owner
                    && binding.provenance.layer < layer
                    && !restated_keys.contains(&binding.key)
            })
            .map(|(key, _)| key.clone())
            .collect();
        for key in stale_bindings {
            self.bindings.remove(&key);
        }
    }

    /// Check every declaration of `package` and return its bindings
    /// with their expanded keys, in declaration order.
    fn validate<'a>(
        &self,
        package: &'a PackageDeclarations,
        leader: &str,
    ) -> Result<Vec<ParsedBinding<'a>>, CheckError> {
        let mut aliases: BTreeMap<&str, String> = BTreeMap::new();
        for decl in &package.commands {
            for arg in &decl.args {
                if arg.kind == ArgKind::Choice {
                    if arg.values.is_empty() {
                        return Err(CheckError::ChoiceWithoutValues {
                            arg: arg.name.clone(),
                        });
                    }
                } else if !arg.values.is_empty() {
                    return Err(CheckError::ValuesOutsideChoice {
                        arg: arg.name.clone(),
                    });
                }
            }
            for alias in &decl.aliases {
                if let Some(earlier) = aliases.get(alias.as_str()) {
                    return Err(CheckError::DuplicateAlias {
                        alias: alias.clone(),
                        owner: package.owner.clone(),
                        command: earlier.clone(),
                    });
                }
                aliases.insert(alias.as_str(), format!("{}.{}", package.owner, decl.name));
            }
        }
        let parsed = package_bindings(package, leader)?;
        self.check_bindings(package, &parsed)?;
        self.check_observers(package)?;
        Ok(parsed)
    }

    /// Check the parsed bindings: one declaration per key and per
    /// removal inside the layer, every removal aimed at a binding that
    /// exists, every command and action rhs resolved.
    fn check_bindings<'a>(
        &self,
        package: &'a PackageDeclarations,
        parsed: &[ParsedBinding<'a>],
    ) -> Result<(), CheckError> {
        let mut seen: BTreeMap<BindingKey, &str> = BTreeMap::new();
        let mut added: BTreeMap<BindingKey, &str> = BTreeMap::new();
        let mut removed: BTreeMap<BindingKey, &str> = BTreeMap::new();
        for (decl, key) in parsed {
            match &decl.rhs {
                RhsDecl::Remove => {
                    if let Some(earlier) = removed.get(key) {
                        return Err(CheckError::DuplicateRemoval {
                            lhs: decl.lhs.clone(),
                            owner: package.owner.clone(),
                            earlier: (*earlier).to_owned(),
                        });
                    }
                    if !self.bindings.contains_key(key) && !added.contains_key(key) {
                        return Err(CheckError::RemoveMissing {
                            lhs: decl.lhs.clone(),
                            owner: package.owner.clone(),
                        });
                    }
                    removed.insert(key.clone(), decl.lhs.as_str());
                }
                rhs => {
                    if let Some(earlier) = seen.get(key) {
                        return Err(CheckError::DuplicateKey {
                            lhs: decl.lhs.clone(),
                            owner: package.owner.clone(),
                            earlier: (*earlier).to_owned(),
                        });
                    }
                    seen.insert(key.clone(), decl.lhs.as_str());
                    match rhs {
                        RhsDecl::Command(id) => {
                            let qualified = qualify(package, id);
                            let own = package
                                .commands
                                .iter()
                                .any(|c| format!("{}.{}", package.owner, c.name) == qualified);
                            if !own && !self.commands.contains_key(&qualified) {
                                return Err(CheckError::UnknownCommand { id: id.clone() });
                            }
                        }
                        RhsDecl::Action { name, count } => {
                            let Some(def) = find_action(name) else {
                                return Err(CheckError::UnknownAction { name: name.clone() });
                            };
                            match (def.arg, count) {
                                (true, None) | (false, Some(_)) => {
                                    return Err(CheckError::ActionCount { name: def.name });
                                }
                                _ => {}
                            }
                        }
                        RhsDecl::Nop | RhsDecl::Remove => {}
                    }
                    added.insert(key.clone(), decl.lhs.as_str());
                }
            }
        }
        Ok(())
    }

    /// Check the observer declarations: an addition carries a handler,
    /// a removal names an existing observer once.
    fn check_observers(&self, package: &PackageDeclarations) -> Result<(), CheckError> {
        let mut removed_observers: BTreeSet<String> = BTreeSet::new();
        for decl in &package.observers {
            let id = if decl.remove {
                decl.name.clone()
            } else {
                format!("{}.{}", package.owner, decl.name)
            };
            if decl.remove {
                if !removed_observers.insert(id.clone()) {
                    return Err(CheckError::DuplicateObserverRemoval {
                        id,
                        owner: package.owner.clone(),
                    });
                }
                if !self.observers.contains_key(&id) {
                    return Err(CheckError::RemoveObserverMissing { id });
                }
            } else if decl.handler.is_none() {
                return Err(CheckError::ObserverWithoutHandler {
                    name: decl.name.clone(),
                    owner: package.owner.clone(),
                });
            }
        }
        Ok(())
    }

    /// The command with this id or alias. An alias resolves to the
    /// highest layer that declares it, so a later package takes an
    /// alias an earlier one holds; the id order breaks a tie that a
    /// check error already refuses within one layer.
    #[must_use]
    pub fn command(&self, id_or_alias: &str) -> Option<&CommandEntry> {
        if let Some(entry) = self.commands.get(id_or_alias) {
            return Some(entry);
        }
        self.commands
            .values()
            .filter(|entry| entry.aliases.iter().any(|alias| alias == id_or_alias))
            .max_by_key(|entry| entry.provenance.layer)
    }

    /// Every command, in id order.
    pub fn commands(&self) -> impl Iterator<Item = &CommandEntry> {
        self.commands.values()
    }

    /// Every action, in name order.
    pub fn actions(&self) -> impl Iterator<Item = &ActionEntry> {
        self.actions.values()
    }

    /// The action named `name`.
    #[must_use]
    pub fn action(&self, name: &str) -> Option<&ActionEntry> {
        self.actions.get(name)
    }

    /// Every binding whose scope covers `client`, in key order.
    #[must_use]
    pub fn bindings_for(&self, client: Client) -> Vec<&Binding> {
        self.bindings
            .values()
            .filter(|binding| binding.key.client.covers(client))
            .collect()
    }

    /// The binding that applies to `keys` in `mode` for `client`. A
    /// binding declared for the exact client wins over one declared for
    /// both.
    #[must_use]
    pub fn binding(&self, mode: Mode, client: Client, keys: &[Key]) -> Option<&Binding> {
        self.bindings
            .values()
            .filter(|binding| {
                binding.key.mode == mode
                    && binding.key.keys == keys
                    && binding.key.client.covers(client)
            })
            .max_by_key(|binding| u8::from(binding.key.client != ClientScope::Both))
    }

    /// Every observer, in id order.
    pub fn observers(&self) -> impl Iterator<Item = &ObserverEntry> {
        self.observers.values()
    }

    /// Every observer, in load order: the order the merges assigned
    /// the entries in, so package load order first and declaration
    /// order within each package.
    #[must_use]
    pub fn observers_in_load_order(&self) -> Vec<&ObserverEntry> {
        let mut out: Vec<&ObserverEntry> = self.observers.values().collect();
        out.sort_unstable_by_key(|entry| entry.order);
        out
    }
}

/// Parse `given` named arguments against `specs`, the argument schema of
/// `command`. Arguments are parsed by name, so order does not matter. A
/// choice argument outside its declared values is refused here, before
/// any handler runs. A flag the caller leaves out parses as false,
/// whatever its `optional` field says.
///
/// # Errors
///
/// Returns [`ArgsError`] for an unknown name, a missing required
/// argument, a choice outside its values, or a flag that is not a
/// boolean word.
pub fn parse_args(
    specs: &[ArgSpec],
    command: &str,
    given: &[(&str, &str)],
) -> Result<BTreeMap<String, ArgValue>, ArgsError> {
    let mut out = BTreeMap::new();
    for (name, value) in given {
        let Some(spec) = specs.iter().find(|spec| spec.name == *name) else {
            return Err(ArgsError::UnknownArg {
                given: (*name).to_owned(),
                command: command.to_owned(),
            });
        };
        let parsed = match spec.kind {
            ArgKind::Text => ArgValue::Text((*value).to_owned()),
            ArgKind::Choice => {
                if spec.values.iter().any(|v| v == value) {
                    ArgValue::Choice((*value).to_owned())
                } else {
                    return Err(ArgsError::NotInChoices {
                        name: (*name).to_owned(),
                        given: (*value).to_owned(),
                        values: spec.values.clone(),
                    });
                }
            }
            ArgKind::Path => ArgValue::Path((*value).to_owned()),
            ArgKind::Session => ArgValue::Session((*value).to_owned()),
            ArgKind::Flag => match value.to_ascii_lowercase().as_str() {
                "yes" | "true" => ArgValue::Flag(true),
                "no" | "false" => ArgValue::Flag(false),
                _ => {
                    return Err(ArgsError::BadFlag {
                        name: (*name).to_owned(),
                        given: (*value).to_owned(),
                    });
                }
            },
        };
        out.insert((*name).to_owned(), parsed);
    }
    for spec in specs {
        if out.contains_key(&spec.name) {
            continue;
        }
        // A flag the caller leaves out parses as false, whatever the
        // optional field says: the TUI treats flags as always optional.
        if spec.kind == ArgKind::Flag {
            out.insert(spec.name.clone(), ArgValue::Flag(false));
            continue;
        }
        if !spec.optional {
            return Err(ArgsError::MissingArg {
                name: spec.name.clone(),
                command: command.to_owned(),
            });
        }
    }
    Ok(out)
}

/// Render parsed arguments as the input string a handler reads:
/// `name=value` pairs in declaration order, joined by spaces, with a
/// flag rendered as `yes` or `no`. An argument left out occupies
/// nothing.
#[must_use]
pub fn serialize_args(specs: &[ArgSpec], parsed: &BTreeMap<String, ArgValue>) -> String {
    let mut parts = Vec::new();
    for spec in specs {
        let Some(value) = parsed.get(&spec.name) else {
            continue;
        };
        let rendered = match value {
            ArgValue::Text(text)
            | ArgValue::Choice(text)
            | ArgValue::Path(text)
            | ArgValue::Session(text) => text.clone(),
            ArgValue::Flag(true) => "yes".to_owned(),
            ArgValue::Flag(false) => "no".to_owned(),
        };
        parts.push(format!("{}={rendered}", spec.name));
    }
    parts.join(" ")
}

/// Shared handle to the registry a runtime and its loader hold. The
/// host reads a snapshot and the loader swaps whole states back on a
/// failed reload.
pub type SharedRegistry = std::sync::Arc<std::sync::Mutex<Registry>>;

/// Construct an empty shared registry.
#[must_use]
pub fn shared_registry() -> SharedRegistry {
    std::sync::Arc::default()
}

pub mod defaults;

#[cfg(test)]
mod tests;
