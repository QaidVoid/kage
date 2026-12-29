//! Versioned, offline Stav interfaces. All profiles use the Stav config
//! language. A successful editor check is not an approval or a registration.

use std::collections::BTreeSet;
use std::path::Path;

use stav::{Host, ImportRoot, MemoryLoader, RootSpec, Source};

use super::{InputError, Role, settings};

pub(super) const DESCRIPTOR: &str = r#"# The package name and version belong to stav.pkg.stav.
## Capabilities are requests, never grants.
## A hook on a point whose payload carries conversation text must
## also request `context`.
## `session_write` covers the session writes and `read_entries`: it
## does not widen any hook point.
type Capability = draft_insert | session_status | observe_keys | hook_events | context | session_write
# One typed argument of a declared command. The kind names the same
# kinds the host accepts: text, choice, path, session and flag. A
# choice declares its accepted values.
struct Arg {
    name: Str
    kind: Str
    values: List<Str> = []
    optional: Bool = false
}
# Availability is data over the host fact set: run_idle, run_busy,
# plan_mode and plan_off. Every listed fact must hold.
struct CommandMeta {
    description: Str = ""
    aliases: List<Str> = []
    args: List<Arg> = []
    when: List<Str> = []
}
# One key binding. Exactly one of command, action, nop and remove is
# set. The notation is the host key notation, and <leader> expands at
# composition. A remove names an existing binding to drop.
struct KeyBinding {
    lhs: Str
    mode: Str = "global"
    client: Str = "both"
    when: List<Str> = []
    command: Str = ""
    action: Str = ""
    count: Int = 0
    nop: Bool = false
    remove: Bool = false
}
# One key observer. The name keys the handler the entry declares; a
# remove names the qualified observer id to drop and carries no
# handler here.
struct ObserverMeta {
    when: List<Str> = []
    remove: Bool = false
}
# One hook point subscription. The event names a host hook point or a
# custom event declared in this map or by another package of the
# composition; the pattern matches the event's match value, where *
# matches everything; the priority orders the handlers of one point,
# a larger priority first. A once handler is removed before its first
# call. A remove names the qualified handler id to drop and carries
# no event here. Subscribing to a custom event needs the `context`
# capability.
struct HookMeta {
    event: Str = ""
    priority: Int = 0
    pattern: Str = "*"
    once: Bool = false
    group: Str = ""
    remove: Bool = false
}
# One declared custom event of the package. The key is the
# package-scoped name: this package's manifest name, a colon and the
# event's local name, for example `probe:deploy-done`, so two
# packages of one composition cannot claim one name. An emit effect
# of this package dispatches it, and the delivery carries the
# emitter's payload as plain data to the handlers of every package
# that subscribes to it.
struct EventMeta {
    summary: Str
}
# One named hook group. A group declared again clears its handlers by
# default; clear = false keeps them.
struct HookGroupMeta {
    clear: Bool = true
}
# Declared resource directories per class. Declaring one rides the
# `resources_discover` point, whose result can shadow the host's own
# directories, so a declaration also needs the `context` capability.
struct ResourceDirs {
    skills: List<Str> = []
    templates: List<Str> = []
    themes: List<Str> = []
}
# One declared settings field of the package. The kind names the value
# kinds the field accepts: bool, int, float, string and choice. A
# choice declares its accepted values.
struct SettingField {
    kind: Str
    values: List<Str> = []
}
# One declared projection. The key names the block kind the projection
# paints. A projection reads block text, so declaring one needs the
# `context` capability. `exact_width` keys every evaluation to the
# exact terminal width instead of the widest fitting variant. `remove`
# drops the package's own projection of this kind.
struct ProjectionMeta {
    exact_width: Bool = false
    remove: Bool = false
}
struct Root {
    descriptor_version: Int
    api: Int
    capabilities: List<Capability>
    description: Str = ""
    authors: List<Str> = []
    license: Option<Str>
    homepage: Option<Str>
    repository: Option<Str>
    tags: List<Str> = []
    commands: Map<Str, CommandMeta> = {}
    keybindings: List<KeyBinding> = []
    observers: Map<Str, ObserverMeta> = {}
    hooks: Map<Str, HookMeta> = {}
    hook_groups: Map<Str, HookGroupMeta> = {}
    events: Map<Str, EventMeta> = {}
    resources: Option<ResourceDirs>
    settings: Map<Str, SettingField> = {}
    projections: Map<Str, ProjectionMeta> = {}
}
"#;

pub(super) const EXTENSION: &str = r#"# Handler addresses name module functions directly.
# Their input is unrefined Str or Int, possibly through a plain alias;
# a hook handler may instead take the tagged `HookInput`.
## Explicit commands may propose a draft insertion. `emit(event,
## pattern, payload)` dispatches a named event: a known host event or
## a custom event this package declares, filtered by `pattern`, the
## JSON text of `payload` delivered unchanged to every matching
## handler. `event` must be a literal string the activation check
## can validate.
type CommandEffect = insert(text: Str) | emit(event: Str, pattern: Str = "", payload: Str = "{}") | fork(at: Str = "") | fork_to(at: Str = "") | switch(target: Str) | label(anchor: Str, text: Str = "") | append(kind: Str, data: Str = "{}") | send(text: Str, trigger_turn: Bool = true) | compact(prompt: Str = "") | read_sessions(key: Str) | read_entries(key: Str) | read_usage(key: Str)
## Automatic handlers may propose quiet status only.
type StatusEffect = badge(text: Str)
## A key observer may consume the key it saw.
type KeyEffect = consume
## Observe handlers return notes the host may log, never data changes.
## `emit` dispatches a named event, with the same rules as in the
## command union above. A handler may ask for one `delay` of at most
## 500 ms per call. A delay of zero is a no-op in every handler kind.
## A negative delay, a delay above the cap, and a positive delay from
## a handler kind that does not run in steps on a worker are refused
## by the host.
type ObserveEffect = note(text: Str) | emit(event: Str, pattern: Str = "", payload: Str = "{}") | delay(ms: Int) | fork(at: Str = "") | fork_to(at: Str = "") | switch(target: Str) | label(anchor: Str, text: Str = "") | append(kind: Str, data: Str = "{}") | send(text: Str, trigger_turn: Bool = true) | compact(prompt: Str = "") | read_sessions(key: Str) | read_entries(key: Str) | read_usage(key: Str)
## A timer entry handler receives the scheduled event's payload JSON.
## Every request names the timers entry key it belongs to, which
## doubles as its handle, because handlers return pure data. `schedule`
## fires once at delay zero with no handle. `defer` fires once after
## `delay_ms`; a negative delay runs at once and a delay beyond the
## representable maximum is refused. `repeat` fires every `every_ms`,
## and an interval below the 50 ms floor is raised to the floor.
## `cancel` cancels a pending delivery or stops the repeating timer
## registered under that key within the declaring package's own
## timers, and is a no-op on stale keys. Two pending requests with
## the same key follow one rule whatever their kinds: the later
## request replaces the earlier pending one.
type TimerEffect = note(text: Str) | emit(event: Str, pattern: Str = "", payload: Str = "{}") | schedule(key: Str, payload: Str) | defer(key: Str, payload: Str, delay_ms: Int) | repeat(key: Str, payload: Str, every_ms: Int) | cancel(key: Str) | fork(at: Str = "") | fork_to(at: Str = "") | switch(target: Str) | label(anchor: Str, text: Str = "") | append(kind: Str, data: Str = "{}") | send(text: Str, trigger_turn: Bool = true) | compact(prompt: Str = "") | read_sessions(key: Str) | read_entries(key: Str) | read_usage(key: Str)
## An emit dispatches through the same handler registry a host
## dispatch uses: emissions nest at most 16 deep, a faulting handler
## is logged and skipped while the chain continues, and an event
## whose payload carries conversation text needs the emitter to hold
## `context`, warned once per package and event. Every `emit` text
## stays control-free, `event` and `pattern` under the effect text
## window and `payload` under the payload window.
## The ten session effects, shared verbatim by the command, hook and
## timer unions above. The host performs each decoded effect after
## the handler returns, against the live session.
## `fork(at)` forks the session at the entry whose id `at` prefixes,
## or at the latest entry when `at` is empty. `fork_to(at)` also
## reseats onto the forked child through the switch guards, as one
## effect. `switch(target)` moves the session onto an existing
## record; `target` is that record's path, and resolving a
## session-id prefix is the client's job. fork and fork_to and switch
## pass the same `session_before_fork`
## and `session_before_switch` guards an explicit command passes.
## `label(anchor, text)` labels the entry `anchor` names; an empty
## `text` clears the label. `append(kind, data)` appends a custom
## entry whose `data` is the JSON text of its payload. `send(text,
## trigger_turn)` queues a user steering message the next loop pass
## consumes; `trigger_turn` never wakes an idle host. `compact(prompt)`
## asks for a compaction; the prompt is advisory. A read names the
## timers entry `key` of the same package that receives the result
## JSON on a later zero-delay delivery, exactly like a scheduled
## payload: `read_sessions` the `{id,value}` list, `read_entries` the
## `{id,kind,role?,ts}` list, `read_usage` the usage object. A read
## result over the 4096-byte payload cap faults the delivery naming
## the cap. `read_entries` delivers `[]` when the session has no
## record; a record that cannot be read faults the read.
## `read_sessions` and `read_usage` answer the live state and fault
## naming the rule when the host has no live session.
## `switch`, `fork_to`, `append`, `send` and `read_entries` require
## the `session_write` capability at delivery; the delivery of an
## ungranted package refuses with the grant named. The other five
## effects are grant-free. Every text field stays control-free and
## under the effect text window, `data` and `send.text` under the
## payload window.
## A hook handler takes the event's plain payload text in `run`, or
## its tagged input in `run_event`; exactly one of the two is set.
## A real host dispatch carries the event's own payload under the
## `host` tag, or the spelled fields of `turn_end` and `agent_end`
## when the payload has them; an emit's delivery carries the
## emitter's payload under the `emitted` tag, so a handler never
## reads a host field an emission did not supply. `matched` is the
## match value and `payload` the whole payload JSON; an emitted
## delivery names the emitter and carries the payload text in `data`.
## A custom event delivers the plain payload text, like `run`.
type HookInput = host(event: Str, matched: Str, payload: Str) | turn_end(index: Int, had_tool_calls: Bool) | agent_end(ok: Bool) | emitted(origin: Str, emitter: Str, event: Str, matched: Str, data: Str)
struct Hook {
    run: Option<FnName<Fn(Str) -> List<ObserveEffect>>>
    run_event: Option<FnName<Fn(HookInput) -> List<ObserveEffect>>>
}
struct Timer {
    run: FnName<Fn(Str) -> List<TimerEffect>>
}
## A guard denies a host action or tightens its target. Returning
## none allows the point. The session guards are veto points whose
## decision is cancel or patch: `tighten` is the veto's patch half.
type GuardEffect = deny(reason: Str) | tighten(target: Str)
## A projection turns one block's payload JSON into a JSON wrapper of
## width-keyed display-body variants the host paints. Returning
## `remove = true` declines it the way an unregistered renderer does.
struct Projection {
    run: FnName<Fn(Str) -> Str>
}
struct Command {
    run: FnName<Fn(Str) -> List<CommandEffect>>
}
struct Observer {
    run: FnName<Fn(Str) -> List<KeyEffect>>
}
struct Transform {
    run: FnName<Fn(Str) -> Str>
}
struct Guard {
    run: FnName<Fn(Str) -> Option<GuardEffect>>
}
struct Root {
    commands: Map<Str, Command> = {} block command
    observers: Map<Str, Observer> = {} block observer
    hooks: Map<Str, Hook> = {} block hook
    transforms: Map<Str, Transform> = {} block transform
    guards: Map<Str, Guard> = {} block guard
    projections: Map<Str, Projection> = {} block projection
    timers: Map<Str, Timer> = {} block timer
    on_finish: Option<FnName<Fn(Int) -> List<StatusEffect>>>
}
"#;

/// Host-selected schema identity, independent of the Stav interface format.
/// Settings cannot choose their own role. The descriptor names the API for
/// the fixed extension entry, not a runtime or a source path.
#[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd)]
pub enum Profile {
    /// Authored settings with checked command references.
    UserV1,
    /// Data-only host-managed settings.
    ManagedV1,
    /// Data-only project settings with restricted native actions.
    ProjectV1,
    /// Data-only Kage metadata of a package, without its name and version.
    DescriptorV1,
    /// Command and finish event signatures for the fixed init.stav entry.
    ExtensionV1,
}

impl Profile {
    /// Render and read back the compiler interface from the host declarations.
    /// This does not check source boundaries, grants or native policy.
    /// Command and event signatures describe the contract only. Even a
    /// successful compiler check does not prove that addresses are direct
    /// or that handler inputs accept the full domain.
    ///
    /// # Errors
    ///
    /// Returns a source-safe failure if the declarations cannot be exported
    /// and read by the pinned compiler.
    pub fn interface(self) -> Result<String, InputError> {
        let (role, schema, label) = match self {
            Self::UserV1 => (Role::User, settings::USER, "# Kage user/v1\n"),
            Self::ManagedV1 => (Role::Managed, settings::MANAGED, "# Kage managed/v1\n"),
            Self::ProjectV1 => (Role::Project, settings::PROJECT, "# Kage project/v1\n"),
            Self::DescriptorV1 => (Role::Descriptor, DESCRIPTOR, "# Kage descriptor/v1\n"),
            Self::ExtensionV1 => (
                Role::Extension {
                    approved_revision: None,
                },
                EXTENSION,
                "# Kage extension/v1\n",
            ),
        };
        let (compiler, spec) = host(
            role,
            schema,
            MemoryLoader::new(),
            Path::new("input"),
            Path::new("entry.stav"),
        );
        let invalid = || InputError::new("invalid-interface", 0, 0, 0);
        let mut text = compiler.interface(&spec).map_err(|_| invalid())?;
        text.push_str(label);
        Host::from_interface("api.stav", &text, MemoryLoader::new()).map_err(|_| invalid())?;
        Ok(text)
    }

    /// Refuse any drift, including a valid but obsolete compiler interface.
    ///
    /// # Errors
    ///
    /// Returns an error for invalid host declarations or a byte mismatch.
    pub fn check_interface(self, text: &str) -> Result<(), InputError> {
        if self.interface()? == text {
            Ok(())
        } else {
            Err(InputError::new("stale-interface", 0, 0, 0))
        }
    }
}

/// Check generated Stav declarations with the pinned compiler, as the
/// prelude of an empty document whose root struct is `root`. `name` is what
/// the reported locations call the declarations. Nothing is evaluated and no
/// file is read. Only pass text the host generated, because the errors
/// describe it.
///
/// # Errors
///
/// Returns every error of the compiler with its line and column, such as a
/// missing or unknown type, a repeated name or a default of another type.
pub fn check_declarations(name: &str, declarations: &str, root: &str) -> Result<(), String> {
    let mut host = Host::new(MemoryLoader::new().with_file("input/entry.stav", ""));
    host.prelude.push(Source::new(name, declarations));
    let spec = RootSpec::new(
        root,
        vec!["input/entry.stav".into()],
        vec![ImportRoot::new("input")],
    );
    match stav::check(&host, &spec) {
        Ok(_) => Ok(()),
        Err(errors) => Err(errors.to_string().trim_end().to_owned()),
    }
}

pub(super) fn host(
    role: Role<'_>,
    schema: &str,
    loader: MemoryLoader,
    root: &Path,
    entry: &Path,
) -> (Host, RootSpec) {
    let mut host = Host::new(loader);
    host.prelude.push(Source::new("schema", schema));
    if matches!(role, Role::User | Role::Project) {
        host.symbols.push(stav::SymbolType {
            name: "CommandId".into(),
            words: false,
            strings: true,
            constructor: "command_id".into(),
            parse: |text| Ok(text.to_owned()),
            values: Vec::new(),
            complete: false,
            values_from: None,
        });
    }
    let mut spec = RootSpec::new("Root", vec![root.join(entry)], vec![ImportRoot::new(root)]);
    if matches!(role, Role::Managed | Role::Composition { .. }) {
        spec.editions = stav::Edition::FIRST..=stav::Edition::FIRST;
    }
    spec.unique_attributes = true;
    (host, spec)
}

/// Generate the local-review package sources for static compiler checks.
/// The negative example sends a command effect to an automatic event and
/// must fail checking. Neither package enables itself or installs anything.
#[must_use]
pub fn example(wrong_effect: bool) -> [(&'static str, String); 4] {
    let descriptor = r"descriptor_version = 1
api = 1
capabilities = [draft_insert, session_status]
";
    let manifest = r#"name = "local-review"
version = "0.1.0"
"#;
    let entry = r#"import "./modules/review.stav" as review
command summarize { run = review.summarize }
on_finish = review.finished
"#;
    let module = if wrong_effect {
        r#"fn summarize(scope: Str) -> List<CommandEffect> = [insert("Summarize #{scope}")]
fn finished(count: Int) -> List<CommandEffect> = [insert("unexpected")]
"#
    } else {
        r#"fn summarize(scope: Str) -> List<CommandEffect> = [insert("Summarize #{scope}")]
fn finished(count: Int) -> List<StatusEffect> = [badge("Finished #{count} runs")]
"#
    };
    [
        ("kage.plugin.stav", descriptor.to_owned()),
        ("init.stav", entry.to_owned()),
        ("modules/review.stav", module.to_owned()),
        (stav::manifest::FILE_NAME, manifest.to_owned()),
    ]
}

/// Requests supported by this API. Legacy package grants do not apply.
#[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd)]
pub enum Capability {
    /// An explicit command may propose a draft insertion.
    DraftInsert,
    /// A finish event may propose a quiet session badge.
    SessionStatus,
    /// A declared key observer may see keys and consume them.
    ObserveKeys,
    /// Declared hook handlers may be asked at the host hook points.
    HookEvents,
    /// Consent for the hook points whose payloads carry conversation
    /// text. Declared alongside `hook_events`; a hook on such a point
    /// is refused without it.
    Context,
    /// Session writes and reads: `switch`, `fork_to`, `append`, `send`
    /// and `read_entries`.
    SessionWrite,
}

impl Capability {
    /// Every capability, in declaration order.
    pub const ALL: [Self; 6] = [
        Self::DraftInsert,
        Self::SessionStatus,
        Self::ObserveKeys,
        Self::HookEvents,
        Self::Context,
        Self::SessionWrite,
    ];

    /// The name a descriptor and a grant spell.
    #[must_use]
    pub fn name(self) -> &'static str {
        match self {
            Self::DraftInsert => "draft_insert",
            Self::SessionStatus => "session_status",
            Self::ObserveKeys => "observe_keys",
            Self::HookEvents => "hook_events",
            Self::Context => "context",
            Self::SessionWrite => "session_write",
        }
    }

    /// The capability called `name`.
    #[must_use]
    pub fn parse(name: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|cap| cap.name() == name)
    }

    /// What it lets a package do, in a few words.
    #[must_use]
    pub fn summary(self) -> &'static str {
        match self {
            Self::DraftInsert => "insert text into the prompt draft",
            Self::SessionStatus => "show a badge on a session",
            Self::ObserveKeys => "see and consume keys it declares",
            Self::HookEvents => "run handlers when things happen in a session",
            Self::Context => "read and change conversation and prompt text",
            Self::SessionWrite => "read, switch, fork and write sessions",
        }
    }
}

/// Checked package metadata only. This is not an approval, a package
/// revision or evidence that the extension entry exists or type checks.
pub struct Descriptor {
    /// Manifest name matched to the expected owner and directory name.
    pub owner: String,
    /// Semantic package version from the manifest.
    pub version: semver::Version,
    /// Requested capabilities. The descriptor cannot grant them.
    pub requests: BTreeSet<Capability>,
}

impl Descriptor {
    /// Read only stav.pkg.stav and kage.plugin.stav under an absolute,
    /// host-selected directory. The caller supplies the expected owner
    /// independently of the documents. This never opens init.stav or
    /// resolves any handlers or dependencies.
    ///
    /// # Errors
    ///
    /// Refuses unavailable or invalid data, unknown versions, mismatched
    /// owners, reserved package names, declared dependencies and duplicate
    /// or unsupported requests.
    pub fn read(root: &Path, expected_owner: &str) -> Result<Self, InputError> {
        #[cfg(target_os = "linux")]
        {
            super::snapshot::extension::read_metadata(root, expected_owner)
        }
        #[cfg(not(target_os = "linux"))]
        {
            let _ = (root, expected_owner);
            Err(InputError::new("unsupported-platform", 0, 0, 0))
        }
    }
}

#[cfg(test)]
mod tests;
